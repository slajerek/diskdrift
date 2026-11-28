//! Full-screen terminal UI: a thin layer over `diskdrift-app` services.

pub mod app;
pub mod browse_cache;
pub mod ui;

use app::{ActionEpoch, App, ChannelPrompter, Command, Msg, PathAction, Screen};
use crossbeam_channel::{Receiver, Sender, unbounded};
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use diskdrift_app::config::Effective;
use diskdrift_app::config::PrivilegePolicy;
use diskdrift_app::diagnostics::doctor::{self, DoctorOptions};
use diskdrift_app::path_actions::{
    self, ActionContext, EntryLocator, Mounts, Refusal, SystemMounts,
};
use diskdrift_app::platform::desktop::{Desktop, SystemDesktop};
use diskdrift_app::platform::elevation::{
    ElevationAvailability, ElevationConsent, ElevationError, ElevationLaunch, ElevationLauncher,
    ElevationRequest,
};
use diskdrift_app::platform::{self, ListerKind};
use diskdrift_app::privilege_flow::{ElevationEnv, FlowError, ScanJob, run_user_scan};
use diskdrift_app::search::{self, Query};
use diskdrift_app::snapshots;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Restores the terminal when dropped (normal exit, error or unwinding panic).
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<TerminalGuard> {
        enable_raw_mode()?;
        if let Err(e) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
}

/// Runs the TUI until the user quits.
pub fn run(settings: Effective) -> anyhow::Result<()> {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous_hook(info);
    }));

    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.hide_cursor()?;
    let result = event_loop(&mut terminal, settings);
    drop(terminal);
    drop(guard);
    let _ = std::panic::take_hook();
    result
}

/// The thread of the scan started last, with what stops it and answers it.
struct ScanWorker {
    job: Arc<ScanJob>,
    prompter: Arc<ChannelPrompter>,
    handle: JoinHandle<()>,
}

struct DesktopRequest {
    request: u64,
    screen: Screen,
    screen_instance: u64,
    action_epoch: u64,
    epoch: ActionEpoch,
    action: PathAction,
    locator: EntryLocator,
    connected: bool,
    context: ActionContext,
    settings: Effective,
}

/// A detached receiver serializes desktop actions and never delays shutdown.
struct DesktopWorker {
    requests: Sender<DesktopRequest>,
}

impl DesktopWorker {
    fn start(tx: Sender<Msg>, desktop: Arc<dyn Desktop>, mounts: Arc<dyn Mounts>) -> Self {
        let (requests, rx) = unbounded();
        spawn(move || {
            while let Ok(request) = rx.recv() {
                let Some(result) = run_desktop_request(&request, desktop.as_ref(), mounts.as_ref())
                else {
                    continue;
                };
                let _ = tx.send(Msg::PathAction {
                    request: request.request,
                    screen: request.screen,
                    screen_instance: request.screen_instance,
                    action_epoch: request.action_epoch,
                    result,
                });
            }
        });
        Self { requests }
    }

    fn submit(&self, request: DesktopRequest) {
        let _ = self.requests.send(request);
    }
}

fn run_desktop_request(
    request: &DesktopRequest,
    desktop: &dyn Desktop,
    mounts: &dyn Mounts,
) -> Option<Result<diskdrift_app::path_actions::Outcome, Refusal>> {
    match request.action {
        PathAction::Copy => Some(path_actions::copy(
            &request.locator,
            request.connected,
            &request.context,
            desktop,
        )),
        PathAction::Reveal => {
            if !request.epoch.is_current(request.action_epoch) {
                return None;
            }
            let result = (|| -> Result<
                Option<Result<diskdrift_app::path_actions::Outcome, Refusal>>,
                Refusal,
            > {
                let store = diskdrift_app::snapshots::open_store(&request.settings)
                    .map_err(|error| Refusal::Store(error.to_string()))?
                    .ok_or_else(|| Refusal::Store("no snapshots yet".into()))?;
                let located = path_actions::lookup(&store, &request.locator)?;
                let checked = path_actions::check(&store, located, &request.context, mounts)?;
                Ok(request
                    .epoch
                    .if_current(request.action_epoch, || path_actions::launch(&checked, desktop)))
            })();
            match result {
                Ok(Some(result)) => Some(result),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            }
        }
    }
}

struct Workers {
    tx: Sender<Msg>,
    /// Cancels the doctor run.
    cancel: Arc<AtomicBool>,
    /// The running (or last) scan.
    scan: Option<ScanWorker>,
    /// How elevated helpers are launched; `Err` when that could not be set
    /// up, which only scans that may elevate report.
    elevation: Result<ElevationEnv, String>,
    /// Cancels the running folder analysis.
    analyze_cancel: Arc<AtomicBool>,
    /// Skip the location the shared doctor/recover measurement is at.
    doctor_skip: Arc<AtomicBool>,
    /// Cancels the running search (newest scans or history).
    find_cancel: Arc<AtomicBool>,
    /// Careful mode: while it is held, external disks are not mounted.
    guard: Option<Arc<diskdrift_app::platform::MountGuard>>,
    careful_cancel: Arc<AtomicBool>,
    /// Stops a removal or compaction.
    store_cancel: Arc<AtomicBool>,
    desktop: DesktopWorker,
    duplicates: Option<Sender<diskdrift_app::duplicates::worker::Request>>,
    scan_active: Arc<AtomicBool>,
}

fn spawn<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::spawn(f);
}

/// Stands in for the elevation environment when it could not be set up, for
/// scans that never elevate (`run_user_scan` needs one, a normal scan never uses it).
struct NoLauncher(String);

impl ElevationLauncher for NoLauncher {
    fn availability(&self) -> ElevationAvailability {
        ElevationAvailability::Unavailable {
            reason: self.0.clone(),
        }
    }

    fn launch(
        &self,
        _request: &ElevationRequest,
        _consent: ElevationConsent,
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError> {
        Err(ElevationError::Unavailable {
            reason: self.0.clone(),
        })
    }
}

fn inert_env(reason: &str) -> ElevationEnv {
    ElevationEnv {
        launcher: Arc::new(NoLauncher(reason.to_string())),
        executable: std::path::PathBuf::new(),
        poll_timeout: Duration::ZERO,
        poll_interval: Duration::from_millis(250),
        free_space: Arc::new(|_| Ok(None)),
        used_inodes: Arc::new(|_| Ok(None)),
    }
}

impl Workers {
    fn new(tx: Sender<Msg>, elevation: Result<ElevationEnv, String>) -> Workers {
        let desktop =
            DesktopWorker::start(tx.clone(), Arc::new(SystemDesktop), Arc::new(SystemMounts));
        Workers {
            tx,
            cancel: Arc::new(AtomicBool::new(false)),
            scan: None,
            elevation,
            analyze_cancel: Arc::new(AtomicBool::new(false)),
            doctor_skip: Arc::new(AtomicBool::new(false)),
            find_cancel: Arc::new(AtomicBool::new(false)),
            guard: None,
            careful_cancel: Arc::new(AtomicBool::new(false)),
            store_cancel: Arc::new(AtomicBool::new(false)),
            desktop,
            duplicates: None,
            scan_active: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Stops the scan worker (an open question is answered Cancel) and waits
    /// up to `deadline` for its thread. `false`: it is still running and is
    /// left to the process exit.
    fn shutdown_scan(&mut self, deadline: Duration) -> bool {
        let Some(worker) = self.scan.take() else {
            return true;
        };
        worker.job.interrupt();
        worker.job.control.cancel();
        worker.prompter.close();
        let until = Instant::now() + deadline;
        while !worker.handle.is_finished() {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = worker.handle.join();
        true
    }

    /// The scan thread: runs the privilege flow and reports how it ended.
    fn start_scan(
        &mut self,
        s: Effective,
        req: snapshots::ScanRequest,
        progress: Arc<diskdrift_app::core::walk::Progress>,
    ) {
        if let Some(old) = self.scan.take()
            && old.handle.is_finished()
        {
            let _ = old.handle.join();
        }
        let tx = self.tx.clone();
        let job = ScanJob::new();
        let prompter = Arc::new(ChannelPrompter::new(tx.clone()));
        let policy = s.privilege.value;
        let user_started = req.user_started();
        let env = match (&self.elevation, policy.for_scan(req.user_started())) {
            (Ok(env), _) => Ok(env.clone()),
            (Err(e), PrivilegePolicy::Normal) => Ok(inert_env(e)),
            (Err(e), _) => Err(format!(
                "elevated scans cannot be set up here ({e}); nothing was changed. \
                 Set scan.privilege to normal (Settings) to scan without them."
            )),
        };
        let handle = {
            let (job, prompter) = (job.clone(), prompter.clone());
            std::thread::spawn(move || {
                let env = match env {
                    Ok(env) => env,
                    Err(e) => {
                        let _ = tx.send(Msg::ScanDone(Box::new(Err(e))));
                        return;
                    }
                };
                // The configured policy goes in unchanged: the flow makes
                // background, connect and doubtful-disk scans normal itself.
                let r = run_user_scan(
                    &s,
                    &req,
                    policy,
                    true,
                    &job,
                    Some(progress.as_ref()),
                    prompter.as_ref(),
                    &env,
                );
                let msg = match r {
                    Ok(outcome) => Msg::ScanDone(Box::new(Ok(outcome))),
                    Err(FlowError::App(snapshots::AppError::DiskDoubt(m))) if user_started => {
                        Msg::ScanDoubt(m)
                    }
                    Err(FlowError::App(snapshots::AppError::DiskDoubt(m))) => {
                        Msg::ScanStopped(Some(format!(
                            "Automatic scan skipped because the disk identity needs confirmation: {m}"
                        )))
                    }
                    Err(FlowError::Declined) => Msg::ScanStopped(None),
                    Err(FlowError::Cancelled) => {
                        Msg::ScanStopped(Some("Elevated scan cancelled; nothing was saved.".into()))
                    }
                    Err(e) => Msg::ScanDone(Box::new(Err(e.to_string()))),
                };
                let _ = tx.send(msg);
            })
        };
        self.scan = Some(ScanWorker {
            job,
            prompter,
            handle,
        });
    }

    fn start(&mut self, cmd: Command, app: &App) {
        let tx = self.tx.clone();
        // The settings can change at run time (Settings screen).
        let s = app.settings.clone();
        match cmd {
            Command::LoadUsage => spawn(move || {
                let _ = tx.send(Msg::Usage(Box::new(diskdrift_app::usage(false))));
            }),
            Command::LoadSnapshots => spawn(move || {
                let r = snapshots::list(&s).map_err(|e| e.to_string());
                let _ = tx.send(Msg::Snapshots(Box::new(r)));
            }),
            Command::RunDoctor { live } => {
                self.cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.cancel.clone();
                self.doctor_skip = Arc::new(AtomicBool::new(false));
                let skip = self.doctor_skip.clone();
                spawn(move || {
                    let opts = DoctorOptions {
                        home: s.home.clone(),
                        reference_free: None,
                        budget: Duration::from_secs(120),
                        threads: s.threads.value,
                        skip: Some(skip),
                        // A recent scan already has the sizes (at least an hour's worth).
                        known: if live {
                            None
                        } else {
                            let max_age = s.auto_max_age_hours.value.max(1) as i64 * 3600;
                            diskdrift_app::investigate::known_sizes(
                                &s,
                                max_age,
                                chrono::Local::now().timestamp(),
                            )
                            .ok()
                            .flatten()
                            .map(Arc::new)
                        },
                        baseline: diskdrift_app::investigate::latest_baseline(&s),
                    };
                    let lister = platform::lister(ListerKind::Auto);
                    let progress_tx = tx.clone();
                    let report = doctor::run(&opts, lister.as_ref(), &cancel, &move |step| {
                        let _ = progress_tx.send(Msg::DoctorStep(step));
                    });
                    // Recovery suggestions come from the same measurement.
                    let _ = tx.send(Msg::Doctor(Box::new(report.clone())));
                    let r = diskdrift_app::investigate::recover_from(&s, &report)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::Recover(Box::new(r)));
                });
            }
            Command::LoadDisks => {
                let mounted = app.volumes.clone();
                let mount_errors = app.mount_errors.clone();
                spawn(move || {
                    let r = match mounted {
                        Some(v) => {
                            diskdrift_app::disks::list_with_mount_errors(&s, &v, mount_errors)
                        }
                        None => diskdrift_app::disks::list(&s),
                    };
                    let _ = tx.send(Msg::Disks(Box::new(r.map_err(|e| e.to_string()))));
                })
            }
            Command::DiskConnected(volume) => spawn(move || {
                let now = chrono::Local::now().timestamp();
                let action =
                    diskdrift_app::disks::on_connect(&s, &volume, now).map_err(|e| e.to_string());
                let _ = tx.send(Msg::Connected {
                    volume,
                    action: Box::new(action),
                });
            }),
            Command::StartScan {
                root,
                name,
                background,
                disk,
            } => {
                self.scan_active.store(true, Ordering::SeqCst);
                let progress = app.scan_progress().unwrap_or_default();
                let mut req =
                    snapshots::ScanRequest::from_settings(&s, Some(root.into()), name, &[]);
                req.background = background;
                req.disk_choice = disk;
                req.doubt_rescan = req.disk_choice.is_some();
                self.start_scan(s, req, progress);
            }
            Command::CancelScan => {
                if let Some(w) = &self.scan {
                    w.job.interrupt();
                }
            }
            Command::AnswerPrivilege { request, decision } => {
                if let Some(w) = &self.scan {
                    w.prompter.answer(request, decision);
                }
            }
            Command::RunDiff {
                old,
                new,
                sort,
                min_size,
            } => spawn(move || {
                let opts = diskdrift_app::core::diff::DiffOptions {
                    sort,
                    min_size,
                    limit: crate::app::DIFF_LIMIT,
                    ..Default::default()
                };
                let r = snapshots::diff(&s, &old.to_string(), &new.to_string(), None, false, opts)
                    .map_err(|e| e.to_string());
                let _ = tx.send(Msg::Diff(Box::new(r)));
            }),
            Command::RunTop { snapshot, metric } => spawn(move || {
                let opts = diskdrift_app::core::top::TopOptions {
                    limit: 200,
                    metric,
                    deepest: true,
                    ..Default::default()
                };
                let r = snapshots::top(&s, &snapshot.to_string(), None, opts)
                    .map_err(|e| e.to_string());
                let _ = tx.send(Msg::Top(Box::new(r)));
            }),
            Command::RunDuplicates {
                generation,
                snapshot,
            } => {
                use diskdrift_app::duplicates::worker::{
                    LeaseMode, Policy, PublicationMode, Session, SessionHandle, run_worker,
                };
                let careful = app.careful.is_on();
                if let Some(worker) = self.duplicates.clone() {
                    spawn(move || {
                        let cancel = AtomicBool::new(false);
                        let found = diskdrift_app::duplicates::discover::discover(
                            &s,
                            &diskdrift_app::duplicates::discover::DiscoveryRequest {
                                snapshot,
                                path: None,
                                min_size: 0,
                            },
                            &cancel,
                            &|_, _, _| {},
                        )
                        .map_err(|error| error.to_string());
                        let session = match found {
                            Ok(found) => SessionHandle::new(Session::new(found)),
                            Err(error) => {
                                let _ = tx.send(Msg::DuplicatesReady {
                                    generation,
                                    result: Err(error),
                                });
                                return;
                            }
                        };
                        let fs = diskdrift_app::platform::live::system_live_fs();
                        let mount = session.read_state(|state| {
                            std::path::PathBuf::from(&state.discovered.meta.volume.mount_point)
                        });
                        let policy = Policy {
                            cloud: s.cloud_files.value,
                            careful,
                            internal: fs.is_internal(&mount),
                            auto_on_open: true,
                            interactive_cloud: true,
                            lease: LeaseMode::WaitAndRefresh,
                            publication: PublicationMode::InteractiveRetry,
                        };
                        let _ = tx.send(Msg::DuplicatesReady {
                            generation,
                            result: Ok(session.clone()),
                        });
                        let _ = worker.send(diskdrift_app::duplicates::worker::Request::Switch {
                            generation,
                            session,
                            policy,
                        });
                    });
                    return;
                }
                let (request_tx, request_rx) = unbounded();
                self.duplicates = Some(request_tx);
                let scan_active = self.scan_active.clone();
                spawn(move || {
                    let cancel = AtomicBool::new(false);
                    let found = diskdrift_app::duplicates::discover::discover(
                        &s,
                        &diskdrift_app::duplicates::discover::DiscoveryRequest {
                            snapshot,
                            path: None,
                            min_size: 0,
                        },
                        &cancel,
                        &|_, _, _| {},
                    )
                    .map_err(|error| error.to_string());
                    let session = match found {
                        Ok(found) => SessionHandle::new(Session::new(found)),
                        Err(error) => {
                            let _ = tx.send(Msg::DuplicatesReady {
                                generation,
                                result: Err(error),
                            });
                            return;
                        }
                    };
                    let _ = tx.send(Msg::DuplicatesReady {
                        generation,
                        result: Ok(session.clone()),
                    });
                    let store = match snapshots::open_store(&s) {
                        Ok(Some(store)) => store,
                        Ok(None) => return,
                        Err(error) => {
                            let _ = tx.send(Msg::DuplicatesReady {
                                generation,
                                result: Err(error.to_string()),
                            });
                            return;
                        }
                    };
                    let (event_tx, event_rx) = unbounded();
                    let forward = tx.clone();
                    spawn(move || {
                        while let Ok(event) = event_rx.recv() {
                            let event_generation = match &event {
                                diskdrift_app::duplicates::worker::Event::Published {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::Progress {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::State {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::AskCloud {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::Downloaded {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::AutoWaiting {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::LeaseBusy {
                                    generation,
                                    ..
                                }
                                | diskdrift_app::duplicates::worker::Event::Finished {
                                    generation,
                                } => *generation,
                            };
                            let _ = forward.send(Msg::Duplicates {
                                generation: event_generation,
                                event,
                            });
                        }
                    });
                    let fs = diskdrift_app::platform::live::system_live_fs();
                    let mount = session.read_state(|state| {
                        std::path::PathBuf::from(&state.discovered.meta.volume.mount_point)
                    });
                    let internal = fs.is_internal(&mount);
                    let _ = run_worker(
                        generation,
                        session,
                        fs,
                        Arc::new(SystemMounts),
                        store,
                        Policy {
                            cloud: s.cloud_files.value,
                            careful,
                            internal,
                            auto_on_open: true,
                            interactive_cloud: true,
                            lease: LeaseMode::WaitAndRefresh,
                            publication: PublicationMode::InteractiveRetry,
                        },
                        request_rx,
                        event_tx,
                        &|| scan_active.load(Ordering::SeqCst),
                    );
                });
            }
            Command::DuplicatesRequest { request } => {
                if request == diskdrift_app::duplicates::worker::Request::Stop {
                    if let Some(worker) = self.duplicates.take() {
                        let _ = worker.send(request);
                    }
                } else if let Some(worker) = &self.duplicates {
                    let _ = worker.send(request);
                }
            }
            Command::PathAction {
                request,
                screen,
                screen_instance,
                action_epoch,
                epoch,
                action,
                locator,
                connected,
                context,
            } => self.desktop.submit(DesktopRequest {
                request,
                screen,
                screen_instance,
                action_epoch,
                epoch,
                action,
                locator,
                connected,
                context,
                settings: s,
            }),
            Command::RunAnalyze { id, path, live } => {
                self.analyze_cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.analyze_cancel.clone();
                let progress = app.analysis_progress().unwrap_or_default();
                spawn(move || {
                    let step_tx = tx.clone();
                    let step = move |step| {
                        let _ = step_tx.send(Msg::AnalyzeStep { id, step });
                    };
                    // A recent scan has the sizes already; F5 (live) measures now.
                    let max_age = s.auto_max_age_hours.value.max(1) as i64 * 3600;
                    let from_scan = if live {
                        None
                    } else {
                        diskdrift_app::analyze::analyze_from_scan(
                            &s,
                            &path,
                            500,
                            max_age,
                            chrono::Local::now().timestamp(),
                        )
                        .ok()
                        .flatten()
                    };
                    let r = match from_scan {
                        Some(r) => Ok(r),
                        None => diskdrift_app::analyze::analyze(
                            &s,
                            &path,
                            500,
                            Duration::from_secs(120),
                            &cancel,
                            Some(progress.as_ref()),
                            &step,
                        )
                        .map_err(|e| e.to_string()),
                    };
                    let _ = tx.send(Msg::Analyze {
                        id,
                        result: Box::new(r),
                    });
                });
            }
            Command::RunBrowse { id, source, path } => spawn(move || {
                const LIMIT: usize = 1000;
                let r = match source {
                    app::BrowseSource::Snapshot(snap) => {
                        snapshots::browse(&s, &snap.to_string(), path.as_deref(), LIMIT)
                            .map(|r| app::BrowseData::Snapshot(Box::new(r)))
                    }
                    app::BrowseSource::Diff { old, new } => snapshots::diff_browse(
                        &s,
                        &old.to_string(),
                        &new.to_string(),
                        path.as_deref(),
                        LIMIT,
                    )
                    .map(|r| app::BrowseData::Diff(Box::new(r))),
                };
                let _ = tx.send(Msg::Browse {
                    id,
                    result: Box::new(r.map_err(|e| e.to_string())),
                });
            }),
            Command::RunFind {
                id,
                pattern,
                disk,
                set,
            } => {
                self.find_cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.find_cancel.clone();
                let mounted = app.volumes.clone();
                spawn(move || {
                    let q = Query {
                        disk,
                        set,
                        limit: app::FIND_LIMIT,
                        ..Query::new(&pattern)
                    };
                    let r = search::current_cancellable(&s, &q, mounted.as_deref(), &cancel)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::FindCurrent {
                        id,
                        result: Box::new(r),
                    });
                });
            }
            Command::RunFindHistory { id, always } => {
                let (Some(q), Some(cur)) =
                    (app.find.query.clone(), app.find.current.done().cloned())
                else {
                    return;
                };
                self.find_cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.find_cancel.clone();
                spawn(move || {
                    let progress_tx = tx.clone();
                    let progress = move |done, total| {
                        let _ = progress_tx.send(Msg::FindProgress { id, done, total });
                    };
                    let r = search::history(&s, &q, &cur, always, &cancel, &progress)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::FindHistory {
                        id,
                        result: Box::new(r),
                    });
                });
            }
            Command::CancelFind => self.find_cancel.store(true, Ordering::SeqCst),
            Command::Careful(true) => {
                if let Some(worker) = &self.duplicates {
                    let _ = worker.send(
                        diskdrift_app::duplicates::worker::Request::CarefulChanged(true),
                    );
                }
                let events_tx = tx.clone();
                let settings = s.clone();
                let started =
                    diskdrift_app::platform::MountGuard::start(Box::new(move |e| match e {
                        diskdrift_app::platform::GuardEvent::Held(v) => {
                            // Off the guard thread: reading the store must not hold up Disk Arbitration.
                            let (tx, settings) = (events_tx.clone(), settings.clone());
                            spawn(move || {
                                let r = diskdrift_app::careful::describe(&settings, *v)
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(Msg::CarefulHeld(Box::new(r)));
                            });
                        }
                        diskdrift_app::platform::GuardEvent::Gone(bsd) => {
                            let _ = events_tx.send(Msg::CarefulGone(bsd));
                        }
                    }));
                let r = started
                    .map(|g| self.guard = Some(Arc::new(g)))
                    .map_err(|e| e.to_string());
                let _ = tx.send(Msg::CarefulStarted(r));
            }
            // Dropping the guard ends the policy; a running careful scan keeps its own handle until it has ejected.
            Command::Careful(false) => {
                self.guard = None;
                if let Some(worker) = &self.duplicates {
                    let _ = worker.send(
                        diskdrift_app::duplicates::worker::Request::CarefulChanged(false),
                    );
                }
            }
            Command::CarefulScan { bsd, choice } => {
                let (Some(guard), Some(held)) = (
                    self.guard.clone(),
                    app.careful.held.iter().find(|h| h.bsd() == bsd).cloned(),
                ) else {
                    return;
                };
                self.careful_cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.careful_cancel.clone();
                let progress = app.careful_progress().unwrap_or_default();
                spawn(move || {
                    let r = diskdrift_app::careful::careful_scan(
                        &s,
                        &guard,
                        &held,
                        choice,
                        &cancel,
                        Some(progress.as_ref()),
                    )
                    .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::CarefulDone {
                        bsd,
                        result: Box::new(r),
                    });
                });
            }
            Command::CarefulMount { bsd } | Command::CarefulEject { bsd }
                if self.guard.is_none() =>
            {
                let _ = tx.send(Msg::CarefulAction {
                    bsd,
                    result: Err("careful mode is off".into()),
                });
            }
            Command::CarefulMount { bsd } => {
                let (Some(guard), Some(held)) = (
                    self.guard.clone(),
                    app.careful.held.iter().find(|h| h.bsd() == bsd).cloned(),
                ) else {
                    return;
                };
                spawn(move || {
                    let r = diskdrift_app::careful::mount_for_finder(&guard, &held)
                        .map(Some)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::CarefulAction { bsd, result: r });
                });
            }
            Command::CarefulEject { bsd } => {
                let (Some(guard), Some(held)) = (
                    self.guard.clone(),
                    app.careful.held.iter().find(|h| h.bsd() == bsd).cloned(),
                ) else {
                    return;
                };
                spawn(move || {
                    let r = diskdrift_app::careful::eject(&guard, &held)
                        .map(|()| None)
                        .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::CarefulAction { bsd, result: r });
                });
            }
            Command::CancelCareful => self.careful_cancel.store(true, Ordering::SeqCst),
            Command::RemoveSnapshots { ids } => {
                self.store_cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.store_cancel.clone();
                spawn(move || {
                    let r =
                        diskdrift_app::prune::remove(&s, &ids, &cancel).map_err(|e| e.to_string());
                    let _ = tx.send(Msg::Removed(Box::new(r)));
                });
            }
            Command::Compact => {
                self.store_cancel = Arc::new(AtomicBool::new(false));
                let cancel = self.store_cancel.clone();
                spawn(move || {
                    let progress_tx = tx.clone();
                    let r = diskdrift_app::prune::compact(&s, &cancel, &mut |step| {
                        let _ = progress_tx.send(Msg::StoreProgress(
                            diskdrift_app::text::prune::compact_step(&step),
                        ));
                    })
                    .map_err(|e| e.to_string());
                    let _ = tx.send(Msg::Compacted(Box::new(r)));
                });
            }
            Command::CancelStoreJob => self.store_cancel.store(true, Ordering::SeqCst),
            Command::CancelAnalyze => self.analyze_cancel.store(true, Ordering::SeqCst),
            Command::SkipDoctorStep => self.doctor_skip.store(true, Ordering::SeqCst),
            Command::CancelJobs => {
                self.cancel.store(true, Ordering::SeqCst);
                if let Some(w) = &self.scan {
                    w.job.interrupt();
                    w.job.control.cancel();
                }
                self.analyze_cancel.store(true, Ordering::SeqCst);
                self.find_cancel.store(true, Ordering::SeqCst);
                self.careful_cancel.store(true, Ordering::SeqCst);
                self.store_cancel.store(true, Ordering::SeqCst);
                if let Some(worker) = &self.duplicates {
                    let _ = worker.send(diskdrift_app::duplicates::worker::Request::Stop);
                }
            }
            Command::Quit => {}
        }
    }
}

/// Reads the mount table every 2 seconds (cheap) and describes the volumes
/// (Disk Arbitration) only when the set of mounts changed, starting with the
/// volumes mounted now (the baseline). Stops with the app.
fn watch_mounts(tx: Sender<Msg>, stop: Arc<AtomicBool>) {
    spawn(move || {
        let mut last: Option<Vec<std::path::PathBuf>> = None;
        let mut last_errors: Option<Vec<String>> = None;
        let mut last_volumes: Vec<diskdrift_app::disks::Volume> = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            let now_inventory = match diskdrift_app::disks::disk_mount_points() {
                Ok(now) => now,
                Err(error) => {
                    let errors = vec![error.to_string()];
                    if last_errors.as_ref() != Some(&errors) {
                        if tx
                            .send(Msg::Volumes(diskdrift_app::disks::VolumeInventory {
                                volumes: last_volumes.clone(),
                                errors: errors.clone(),
                            }))
                            .is_err()
                        {
                            return;
                        }
                        last_errors = Some(errors);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };
            let inventory = match diskdrift_app::disks::volumes_from_mounts(&now_inventory) {
                Ok(inventory) => inventory,
                Err(error) => diskdrift_app::disks::VolumeInventory {
                    volumes: last_volumes.clone(),
                    errors: vec![error.to_string()],
                },
            };
            let now: Vec<_> = inventory
                .volumes
                .iter()
                .map(|v| v.mount_point.clone())
                .collect();
            if last.as_ref() != Some(&now) || last_errors.as_ref() != Some(&inventory.errors) {
                if tx.send(Msg::Volumes(inventory.clone())).is_err() {
                    return;
                }
                last = Some(now);
                last_errors = Some(inventory.errors);
                last_volumes = inventory.volumes;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn event_loop<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    settings: Effective,
) -> anyhow::Result<()> {
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = unbounded();
    // A failure here only matters to scans that may elevate.
    let elevation = ElevationEnv::production().map_err(|e| e.to_string());
    let mut workers = Workers::new(tx, elevation);
    // Store maintenance (the one-time metadata repair) runs in whichever
    // thread takes the writer lock: its notices go through the event loop.
    let notice_tx = workers.tx.clone();
    let _notices = diskdrift_app::maintenance::notices(move |text| {
        let _ = notice_tx.send(Msg::StoreNotice(text));
    });
    let mut app = App::new(settings);
    for c in app.startup() {
        workers.start(c, &app);
    }
    watch_mounts(workers.tx.clone(), workers.cancel.clone());
    let mut dirty = true;
    let mut last_draw = std::time::Instant::now();
    while !app.should_quit {
        while let Ok(msg) = rx.try_recv() {
            if matches!(
                &msg,
                Msg::ScanDone(_) | Msg::ScanStopped(_) | Msg::ScanDoubt(_)
            ) {
                workers.scan_active.store(false, Ordering::SeqCst);
            }
            if let Some(sequence) = msg.osc52_sequence() {
                let mut stdout = io::stdout();
                let _ = stdout.write_all(sequence.as_bytes());
                let _ = stdout.flush();
            }
            for c in app.handle_msg(msg) {
                workers.start(c, &app);
            }
            dirty = true;
        }
        for c in app.idle() {
            workers.start(c, &app);
            dirty = true;
        }
        // Live progress needs periodic redraws while a scan runs.
        if app.needs_ticks() && last_draw.elapsed() >= Duration::from_millis(250) {
            dirty = true;
        }
        if dirty {
            terminal.draw(|f| ui::draw(f, &app))?;
            dirty = false;
            last_draw = std::time::Instant::now();
        }
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    for c in app.handle_key(key) {
                        workers.start(c, &app);
                    }
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
    }
    workers.start(Command::CancelJobs, &app);
    // Give a cancelled scan a moment to record itself as CANCELLED; an open
    // privilege question is answered Cancel.
    workers.shutdown_scan(Duration::from_secs(5));
    // A stopped careful scan still unmounts and ejects its disk: wait for that.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while app.careful.running.is_some() && std::time::Instant::now() < deadline {
        if let Ok(Msg::CarefulDone { .. }) = rx.recv_timeout(Duration::from_millis(100)) {
            break;
        }
    }
    // Careful mode ends here (the guard is dropped with the workers).
    drop(workers);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use diskdrift_app::config::{Overrides, resolve_with};
    use diskdrift_app::core::testutil::TestDir;
    use diskdrift_app::core::{native::NativePath, record::Kind};
    use diskdrift_app::path_actions::{ActionContext, EntryLocator, Mounts};
    use diskdrift_app::platform::DiskInfo;
    use diskdrift_app::platform::desktop::{Desktop, DesktopError, RevealKind};
    use diskdrift_app::platform::elevation::{
        ElevationAvailability, ElevationConsent, ElevationError, ElevationLaunch,
        ElevationLauncher, ElevationRequest, manual_authorization_instructions,
    };
    use diskdrift_app::privilege_flow::{ElevationEnv, PrivilegeDecision, PrivilegePrompt};
    use diskdrift_app::storage::{Status, Store};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Instant;

    /// Asks for an external authorization every time; never runs a helper.
    struct ExternalLauncher;

    impl ElevationLauncher for ExternalLauncher {
        fn availability(&self) -> ElevationAvailability {
            ElevationAvailability::ExternalAuthorizationRequired
        }

        fn launch(
            &self,
            request: &ElevationRequest,
            consent: ElevationConsent,
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ElevationLaunch, ElevationError> {
            assert_eq!(consent, ElevationConsent::Accepted);
            Ok(ElevationLaunch::ExternalAuthorizationRequired {
                instructions: manual_authorization_instructions(request),
            })
        }
    }

    fn mock_env() -> ElevationEnv {
        ElevationEnv {
            launcher: Arc::new(ExternalLauncher),
            executable: PathBuf::from("diskdrift"),
            poll_timeout: Duration::from_secs(60),
            poll_interval: Duration::from_millis(5),
            free_space: Arc::new(|_| Ok(Some(1 << 50))),
            used_inodes: Arc::new(|_| Ok(Some(1000))),
        }
    }

    struct Fixture {
        dir: TestDir,
        settings: Effective,
        tree: PathBuf,
        store: PathBuf,
    }

    fn fixture(name: &str, privilege: &str) -> Fixture {
        let dir = TestDir::new(name);
        let tree = dir.path().join("tree");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("a/b/h"), b"333").unwrap();
        std::fs::write(tree.join("f"), b"1").unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            format!(r#"{{"schemaVersion":1,"scan":{{"privilege":"{privilege}"}}}}"#),
        )
        .unwrap();
        let store = dir.path().join("store");
        let overrides = Overrides {
            config: Some(dir.path().join("config.json")),
            db: Some(store.clone()),
            ..Default::default()
        };
        let settings = resolve_with(&overrides, dir.path(), Path::new("/")).unwrap();
        Fixture {
            dir,
            settings,
            tree,
            store,
        }
    }

    /// Restores a directory's mode when dropped.
    struct ModeGuard(PathBuf);

    impl ModeGuard {
        fn deny(path: PathBuf) -> Self {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            ModeGuard(path)
        }
    }

    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    /// Files this process creates belong to its effective user.
    fn running_as_root(f: &Fixture) -> bool {
        std::fs::metadata(f.dir.path().join("config.json"))
            .unwrap()
            .uid()
            == 0
    }

    /// The first volume lookup of a process can take a long time: pay it
    /// before any deadline starts.
    fn warm_up() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let f = fixture("tui-flow-warm-up", "normal");
            let req = snapshots::ScanRequest::from_settings(
                &f.settings,
                Some(f.tree.clone()),
                Some("warm".into()),
                &[],
            );
            drop(snapshots::prepare_scan(&f.settings, &req).unwrap());
        });
    }

    fn start_scan(workers: &mut Workers, f: &Fixture, background: bool) {
        let app = App::new(f.settings.clone());
        workers.start(
            Command::StartScan {
                root: f.tree.display().to_string(),
                name: Some("t".into()),
                background,
                disk: None,
            },
            &app,
        );
    }

    /// Receives until `want` matches a message; panics after 30 s.
    fn receive_until(rx: &Receiver<Msg>, want: impl Fn(&Msg) -> bool) -> Msg {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(msg) if want(&msg) => return msg,
                Ok(Msg::ScanDone(r)) => panic!("the scan ended early: {:?}", r.err()),
                Ok(_) => {}
                Err(e) => panic!("no message in time: {e}"),
            }
        }
    }

    fn helper_files(store: &Path) -> usize {
        std::fs::read_dir(store.join("helper"))
            .map(|d| d.count())
            .unwrap_or(0)
    }

    fn assert_cancelled_and_clean(f: &Fixture) {
        let list = Store::open(&f.store).unwrap().list().unwrap();
        assert_eq!(
            list.last().map(|m| m.status),
            Some(Status::Cancelled),
            "the newest snapshot is CANCELLED"
        );
        assert!(
            list.iter().all(|m| m.status != Status::InProgress),
            "no IN_PROGRESS metadata remains"
        );
        assert_eq!(helper_files(&f.store), 0, "helper files left behind");
    }

    #[test]
    fn shutdown_while_paused_joins_the_worker() {
        warm_up();
        let f = fixture("tui-shutdown-paused", "askOnAccessDenied");
        if running_as_root(&f) {
            return;
        }
        let _guard = ModeGuard::deny(f.tree.join("a/b"));
        let (tx, rx) = unbounded();
        let mut workers = Workers::new(tx, Ok(mock_env()));
        start_scan(&mut workers, &f, false);
        receive_until(&rx, |m| {
            matches!(
                m,
                Msg::PrivilegePrompt {
                    prompt: PrivilegePrompt::AccessDenied { .. },
                    ..
                }
            )
        });
        let started = Instant::now();
        assert!(workers.shutdown_scan(Duration::from_secs(5)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(workers.scan.is_none());
        assert_cancelled_and_clean(&f);
    }

    #[test]
    fn shutdown_while_awaiting_authorization_joins_the_worker() {
        warm_up();
        let f = fixture("tui-shutdown-awaiting", "askOnAccessDenied");
        if running_as_root(&f) {
            return;
        }
        let _guard = ModeGuard::deny(f.tree.join("a/b"));
        let (tx, rx) = unbounded();
        let mut workers = Workers::new(tx, Ok(mock_env()));
        start_scan(&mut workers, &f, false);
        let Msg::PrivilegePrompt { request, .. } = receive_until(&rx, |m| {
            matches!(
                m,
                Msg::PrivilegePrompt {
                    prompt: PrivilegePrompt::AccessDenied { .. },
                    ..
                }
            )
        }) else {
            unreachable!()
        };
        let app = App::new(f.settings.clone());
        workers.start(
            Command::AnswerPrivilege {
                request,
                decision: PrivilegeDecision::Authorize,
            },
            &app,
        );
        receive_until(&rx, |m| {
            matches!(
                m,
                Msg::PrivilegePrompt {
                    prompt: PrivilegePrompt::AwaitingExternalAuthorization { .. },
                    ..
                }
            )
        });
        assert_eq!(
            helper_files(&f.store),
            2,
            "the session waits for its helper"
        );
        let started = Instant::now();
        assert!(workers.shutdown_scan(Duration::from_secs(5)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_cancelled_and_clean(&f);
    }

    /// Runs `cmd` to its end; panics if it prompts.
    fn run_without_prompt(workers: &mut Workers, rx: &Receiver<Msg>, cmd: Command, app: &App) {
        workers.start(cmd, app);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Msg::ScanDone(r)) => {
                    let o = r.expect("the background scan runs");
                    assert_eq!(o.snapshot.status, Status::Partial);
                    if let Some(worker) = workers.scan.take() {
                        worker.handle.join().expect("scan worker joins");
                    }
                    return;
                }
                Ok(Msg::PrivilegePrompt { prompt, .. }) => {
                    panic!("a background scan prompted: {prompt:?}")
                }
                Ok(Msg::ScanStopped(_)) => return,
                Ok(_) => {}
                Err(e) => panic!("no result in time: {e}"),
            }
        }
    }

    #[test]
    fn background_and_connect_scans_never_prompt() {
        use crate::app::tests::{known_disk, vol};
        warm_up();
        let f = fixture("tui-background-always", "always");
        if running_as_root(&f) {
            return;
        }
        let _guard = ModeGuard::deny(f.tree.join("a/b"));
        let (tx, rx) = unbounded();
        let mut workers = Workers::new(tx, Ok(mock_env()));
        let root = f.tree.display().to_string();

        // A known disk connects: its rescan is a background scan.
        let mut app = App::new(f.settings.clone());
        app.handle_msg(Msg::Volumes(diskdrift_app::disks::VolumeInventory {
            volumes: Vec::new(),
            errors: Vec::new(),
        }));
        let cmds = app.handle_msg(Msg::Connected {
            volume: vol("B", &root),
            action: Box::new(Ok(diskdrift_app::disks::ConnectAction::Rescan {
                disk: known_disk("stick"),
                root: f.tree.clone(),
                last_scan: "2026-01-01T10:00:00+01:00".into(),
            })),
        });
        let [
            cmd @ Command::StartScan {
                background: true, ..
            },
        ] = &cmds[..]
        else {
            panic!("{cmds:?}")
        };
        run_without_prompt(&mut workers, &rx, cmd.clone(), &app);

        // The automatic scan at start, once that scan is old.
        std::thread::sleep(Duration::from_millis(1100));
        let mut s = f.settings.clone();
        s.default_root.value = f.tree.clone();
        let mut list = snapshots::list(&s).unwrap();
        for row in &mut list.snapshots {
            row.meta.started_at = "2020-01-01T00:00:00+00:00".into();
        }
        let mut app = App::new(s);
        let cmds = app.handle_msg(Msg::Snapshots(Box::new(Ok(list))));
        let [
            cmd @ Command::StartScan {
                background: true, ..
            },
        ] = &cmds[..]
        else {
            panic!("{cmds:?}")
        };
        run_without_prompt(&mut workers, &rx, cmd.clone(), &app);
        assert!(workers.shutdown_scan(Duration::from_secs(5)));
        assert_eq!(helper_files(&f.store), 0);
    }

    #[test]
    fn elevated_policy_without_an_environment_reports_the_error() {
        warm_up();
        let f = fixture("tui-no-env", "always");
        let (tx, rx) = unbounded();
        let mut workers = Workers::new(tx, Err("no executable path".into()));
        start_scan(&mut workers, &f, false);
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Msg::ScanDone(r)) => {
                let e = r.err().expect("the scan does not start");
                assert!(e.contains("no executable path"), "{e}");
            }
            _ => panic!("expected ScanDone"),
        }
        assert_eq!(helper_files(&f.store), 0);
        // A normal-policy (background) scan does not need it.
        start_scan(&mut workers, &f, true);
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Msg::ScanDone(r)) => assert!(r.is_ok(), "{:?}", r.err()),
            _ => panic!("expected ScanDone"),
        }
        assert!(workers.shutdown_scan(Duration::from_secs(5)));
    }

    #[derive(Default)]
    struct RecordingDesktop {
        copies: Mutex<Vec<String>>,
        reveals: Mutex<Vec<PathBuf>>,
    }

    impl Desktop for RecordingDesktop {
        fn copy_text(&self, text: &str) -> Result<(), DesktopError> {
            self.copies.lock().unwrap().push(text.into());
            Ok(())
        }

        fn reveal(&self, path: &Path, _kind: RevealKind) -> Result<(), DesktopError> {
            self.reveals.lock().unwrap().push(path.into());
            Ok(())
        }
    }

    #[derive(Default)]
    struct EmptyMounts;

    impl Mounts for EmptyMounts {
        fn mounted(&self) -> std::io::Result<Vec<DiskInfo>> {
            Ok(Vec::new())
        }
    }

    fn desktop_request(
        action: PathAction,
        epoch: ActionEpoch,
        action_epoch: u64,
    ) -> DesktopRequest {
        DesktopRequest {
            request: 1,
            screen: app::Screen::Top,
            screen_instance: 1,
            action_epoch,
            epoch,
            action,
            locator: EntryLocator {
                snapshot: 1,
                path: NativePath::unix(b"/tmp/recorded-path".to_vec()),
                kind: Kind::File,
            },
            connected: true,
            context: ActionContext::default(),
            settings: fixture("desktop-worker-settings", "normal").settings,
        }
    }

    #[test]
    fn desktop_worker_copies_in_submission_order() {
        let (tx, rx) = unbounded();
        let desktop = Arc::new(RecordingDesktop::default());
        let worker = DesktopWorker::start(tx, desktop.clone(), Arc::new(EmptyMounts));
        let epoch = ActionEpoch::default();
        let mut first = desktop_request(PathAction::Copy, epoch.clone(), epoch.current());
        first.locator.path = NativePath::unix(b"/tmp/first".to_vec());
        let mut second = desktop_request(PathAction::Copy, epoch.clone(), epoch.current());
        second.request = 2;
        second.locator.path = NativePath::unix(b"/tmp/second".to_vec());

        worker.submit(first);
        worker.submit(second);

        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Msg::PathAction { request: 1, .. })
        ));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Msg::PathAction { request: 2, .. })
        ));
        assert_eq!(
            *desktop.copies.lock().unwrap(),
            ["/tmp/first", "/tmp/second"]
        );
    }

    #[test]
    fn desktop_worker_drops_a_stale_reveal_without_a_result_or_finder_launch() {
        let (tx, rx) = unbounded();
        let desktop = Arc::new(RecordingDesktop::default());
        let worker = DesktopWorker::start(tx, desktop.clone(), Arc::new(EmptyMounts));
        let epoch = ActionEpoch::default();
        let request = desktop_request(PathAction::Reveal, epoch.clone(), epoch.current());
        epoch.increment();

        worker.submit(request);

        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(desktop.reveals.lock().unwrap().is_empty());
    }

    #[test]
    fn desktop_worker_keeps_a_stale_copy() {
        let (tx, rx) = unbounded();
        let desktop = Arc::new(RecordingDesktop::default());
        let worker = DesktopWorker::start(tx, desktop.clone(), Arc::new(EmptyMounts));
        let epoch = ActionEpoch::default();
        let request = desktop_request(PathAction::Copy, epoch.clone(), epoch.current());
        epoch.increment();

        worker.submit(request);

        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Ok(Msg::PathAction {
                action_epoch: 0,
                ..
            })
        ));
        assert_eq!(*desktop.copies.lock().unwrap(), ["/tmp/recorded-path"]);
    }
}
