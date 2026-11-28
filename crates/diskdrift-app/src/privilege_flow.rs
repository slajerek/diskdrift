//! The privilege flow of a user-started scan (spec 3D): the one place that
//! applies `scan.privilege`, asks for consent, runs an elevated `full_scan`
//! helper and publishes its validated result. The CLI and the TUI only
//! implement [`PrivilegePrompter`] and call [`run_user_scan`].

use crate::config::{Effective, PrivilegePolicy};
use crate::elevated::{
    self, ExpectedVolume, HelperOperation, HelperSession, ProtocolError, SessionFiles, Validated,
    publish_pass, validate_pass,
};
use crate::snapshots::{
    self, AppError, PreparedScan, PreparedScanParts, ScanOutcome, ScanRequest, WalkEnd,
};
use diskdrift_core::control::{ControlEvent, ControlState, ScanControl, WalkControl};
use diskdrift_core::native::NativeRoot;
use diskdrift_core::walk::{Progress, WalkIssue};
use diskdrift_platform::elevation::{
    ElevationAvailability, ElevationConsent, ElevationLaunch, ElevationLauncher, ElevationPoll,
    ElevationRequest, default_elevation_launcher, manual_authorization_instructions, poll_result,
};
use diskdrift_storage::{ScanOptions, WriteLock};
use serde::Serialize;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// What the flow asks the user (or tells them, for
/// `AwaitingExternalAuthorization`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivilegePrompt {
    BeforeFullScan {
        scan: u64,
        root: String,
    },
    /// `elevation_unavailable` is the preflight refusal text; when it is `Some`,
    /// only Continue and Cancel are offered and an `Authorize` answer re-asks.
    AccessDenied {
        scan: u64,
        root: String,
        first_denied: String,
        elevation_unavailable: Option<String>,
    },
    AwaitingExternalAuthorization {
        scan: u64,
        root: String,
        command: String,
        timeout: Duration,
    },
    AuthorizationFailed {
        scan: u64,
        root: String,
        reason: String,
        continue_allowed: bool,
    },
    /// Notice: the helper result is ready and is being validated and
    /// published; the helper command no longer works.
    ReadingElevatedResult {
        scan: u64,
        root: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PrivilegeDecision {
    Authorize,
    Retry,
    ContinueWithoutElevation,
    Cancel,
}

pub trait PrivilegePrompter: Send + Sync {
    /// Blocks for an answer; `None` means the prompt failed (channel closed, EOF).
    fn ask(&self, prompt: &PrivilegePrompt) -> Option<PrivilegeDecision>;
    /// Non-blocking notice for `AwaitingExternalAuthorization` and
    /// `ReadingElevatedResult`.
    fn notify(&self, prompt: &PrivilegePrompt);
}

/// One user-started scan as the UI sees it: the walk control plus the
/// "stop waiting" signal for an elevation wait.
#[derive(Debug)]
pub struct ScanJob {
    pub control: Arc<ScanControl>,
    stop_wait: AtomicBool,
    waiting: AtomicBool,
    /// Set by an interrupt outside a wait. Unlike `control.cancel()` it also
    /// counts after an abandon, so it can stop the validation and the
    /// publication of an elevated result.
    interrupted: AtomicBool,
}

impl ScanJob {
    /// The control starts unarmed; only the interactive askOnAccessDenied
    /// branch of `run_user_scan` arms it (Task 6).
    pub fn new() -> Arc<Self> {
        Arc::new(ScanJob {
            control: Arc::new(ScanControl::new()),
            stop_wait: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            interrupted: AtomicBool::new(false),
        })
    }

    /// Esc/x in the TUI, Ctrl-C in the CLI: stops a wait if one is
    /// active, otherwise interrupts the scan: it sets the interrupt flag and
    /// cancels the walk (`control.cancel()`).
    pub fn interrupt(&self) {
        // `stop_wait` first, `waiting` second: a wait that ends at this
        // moment still sees the request in `WaitGuard::end`.
        self.stop_wait.store(true, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) {
            return;
        }
        self.interrupted.store(true, Ordering::SeqCst);
        self.control.cancel();
    }

    /// Whether an interrupt arrived outside an elevation wait.
    pub fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    /// Whether the current elevation wait should end.
    fn wait_stopped(&self) -> bool {
        self.stop_wait.load(Ordering::SeqCst) || self.control.is_stopped()
    }

    fn begin_wait(&self) -> WaitGuard<'_> {
        self.stop_wait.store(false, Ordering::SeqCst);
        self.waiting.store(true, Ordering::SeqCst);
        WaitGuard { job: self }
    }
}

/// Marks an elevation wait (launch and poll) as active until ended or dropped.
struct WaitGuard<'a> {
    job: &'a ScanJob,
}

impl WaitGuard<'_> {
    /// Ends the wait; `true` when an interrupt asked to stop it, even one
    /// that came as the wait was ending.
    fn end(self) -> bool {
        self.job.waiting.store(false, Ordering::SeqCst);
        self.job.stop_wait.swap(false, Ordering::SeqCst)
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.job.waiting.store(false, Ordering::SeqCst);
        self.job.stop_wait.store(false, Ordering::SeqCst);
    }
}

/// Reads one count of the volume holding a path; `None` when the OS gives none.
pub type VolumeProbe = Arc<dyn Fn(&Path) -> io::Result<Option<u64>> + Send + Sync>;

#[cfg(test)]
pub type PathHook = Arc<dyn Fn(&Path) + Send + Sync>;

/// How an elevated helper is launched and waited for, and how the
/// free-space preflight measures the disk. Tests replace every part.
#[derive(Clone)]
pub struct ElevationEnv {
    /// `ElevationLauncher: Send + Sync`, so this is shareable as it stands.
    pub launcher: Arc<dyn ElevationLauncher>,
    pub executable: PathBuf,
    pub poll_timeout: Duration,
    pub poll_interval: Duration,
    pub free_space: VolumeProbe,
    pub used_inodes: VolumeProbe,
    /// Runs between the validation and the publication pass.
    #[cfg(test)]
    pub after_validate: Option<PathHook>,
    /// Runs once the publication pass has begun its writer, before the
    /// first record is pushed.
    #[cfg(test)]
    pub on_publish: Option<PathHook>,
}

impl ElevationEnv {
    /// The platform launcher, this executable, a one-hour wait polled every
    /// 250 ms, and the OS's free-space and inode counts.
    pub fn production() -> io::Result<Self> {
        Ok(ElevationEnv {
            launcher: Arc::from(default_elevation_launcher()),
            executable: std::env::current_exe()?,
            poll_timeout: Duration::from_secs(3600),
            poll_interval: Duration::from_millis(250),
            free_space: Arc::new(|path: &Path| {
                Ok(Some(diskdrift_platform::statfs_path(path)?.available_bytes))
            }),
            used_inodes: Arc::new(diskdrift_platform::used_inodes),
            #[cfg(test)]
            after_validate: None,
            #[cfg(test)]
            on_publish: None,
        })
    }
}

/// Which way a scan that went through the flow was run.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ElevationPath {
    Normal,
    ContinuedWithoutElevation,
    Elevated,
}

/// The privilege provenance of a scan, carried in [`ScanOutcome`] (never in
/// the snapshot metadata).
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ElevationSummary {
    pub path: ElevationPath,
    pub operation: Option<HelperOperation>,
    pub session_id: Option<String>,
    pub requested_roots: Vec<String>,
    pub successful_roots: Vec<String>,
    pub unresolved_roots: Vec<WalkIssue>,
}

#[derive(Debug, thiserror::Error)]
pub enum FlowError {
    #[error(transparent)]
    App(#[from] AppError),
    /// The `always` consent was declined. No snapshot, no helper files.
    #[error("the elevated scan was declined; no scan was started")]
    Declined,
    #[error("{0}")]
    NeedsInteractiveConsent(String),
    /// Cancelled before anything was published: `always` cancelled at
    /// AuthorizationFailed, or an interrupt before launch, during the
    /// validation of an `always` result, or during the publication of any
    /// elevated result (prior snapshots stay as they were). A cancelled
    /// *walk* is not this error; it returns `Ok(ScanOutcome { cancelled: true, .. })`
    /// with its CANCELLED metadata, exactly as `snapshots::scan` does today.
    #[error("the elevated scan was cancelled; no scan was started")]
    Cancelled,
}

/// The reason an attempt gives when the helper met a volume missing from the
/// session table.
const VOLUME_MOUNTED_REASON: &str = "a volume was mounted during the elevated scan; retry";

/// The reason when a session volume is missing or changed in the result.
const VOLUME_CHANGED_REASON: &str =
    "a volume of the scan was unmounted or changed during the elevated scan; retry";

/// Correlates the prompts of one scan.
static NEXT_SCAN: AtomicU64 = AtomicU64::new(1);

/// Applies `policy.for_scan(req.user_started())` itself, so no caller can
/// prompt for a background, connect, doubtful-disk or careful scan.
#[allow(clippy::too_many_arguments)]
pub fn run_user_scan(
    settings: &Effective,
    req: &ScanRequest,
    policy: PrivilegePolicy,
    interactive: bool,
    job: &ScanJob,
    progress: Option<&Progress>,
    prompter: &dyn PrivilegePrompter,
    env: &ElevationEnv,
) -> Result<ScanOutcome, FlowError> {
    match policy.for_scan(req.user_started()) {
        PrivilegePolicy::Always => always_scan(settings, req, interactive, job, prompter, env),
        PrivilegePolicy::AskOnAccessDenied if interactive => {
            ask_scan(settings, req, job, progress, prompter, env)
        }
        // Non-interactively, nobody could answer a pause: the control stays
        // unarmed and the walk can never park.
        PrivilegePolicy::Normal | PrivilegePolicy::AskOnAccessDenied => {
            normal_scan(settings, req, job, progress)
        }
    }
}

/// A normal walk with the job's (unarmed) control.
fn normal_scan(
    settings: &Effective,
    req: &ScanRequest,
    job: &ScanJob,
    progress: Option<&Progress>,
) -> Result<ScanOutcome, FlowError> {
    let prepared = snapshots::prepare_scan(settings, req)?;
    match snapshots::run_walk(prepared, &*job.control, &|| false, progress)? {
        WalkEnd::Finished(outcome) => Ok(outcome),
        WalkEnd::Abandoned { .. } => Err(FlowError::App(AppError::Runtime(
            "the scan was abandoned without a replacement".into(),
        ))),
    }
}

fn always_scan(
    settings: &Effective,
    req: &ScanRequest,
    interactive: bool,
    job: &ScanJob,
    prompter: &dyn PrivilegePrompter,
    env: &ElevationEnv,
) -> Result<ScanOutcome, FlowError> {
    let availability = env.launcher.availability();
    if !interactive && availability != ElevationAvailability::PromptPerScan {
        // Nothing is prepared: a session printed by a process that then
        // exits could never be used.
        return Err(FlowError::NeedsInteractiveConsent(non_interactive_refusal(
            settings,
            &availability,
        )));
    }
    let prepared = snapshots::prepare_scan(settings, req)?;
    preflight(&PreflightInputs::of(&prepared), env)
        .map_err(|text| FlowError::App(AppError::Usage(text)))?;
    let scan = NEXT_SCAN.fetch_add(1, Ordering::Relaxed);
    let root = prepared.root.display().to_string();
    if interactive && !ask_before_full_scan(prompter, scan, &root) {
        return Err(FlowError::Declined);
    }
    let original_root = prepared
        .template
        .root_native
        .clone()
        .ok_or_else(|| AppError::Runtime("the scan has no native root".into()))?;
    loop {
        let target = AttemptTarget {
            scan,
            root: &root,
            store_path: &prepared.store_path,
            original_root: &original_root,
            expected_volumes: prepared.expected_volumes(),
            options: &prepared.template.options,
        };
        match elevated_attempt(&target, job, prompter, env) {
            Ok(attempt) => {
                let (lock, parts) = prepared.into_parts();
                return publish_elevated(attempt, lock, parts, &root, job, env);
            }
            Err(AttemptError::Cancelled) => return Err(FlowError::Cancelled),
            Err(AttemptError::Failed(reason)) if !interactive => {
                return Err(FlowError::NeedsInteractiveConsent(format!(
                    "the elevated scan could not run: {reason}. Nothing was changed."
                )));
            }
            Err(AttemptError::Failed(reason)) => {
                match ask_authorization_failed(prompter, scan, &root, reason, false) {
                    PrivilegeDecision::Retry => continue,
                    _ => return Err(FlowError::Cancelled),
                }
            }
        }
    }
}

/// The interactive `askOnAccessDenied` scan: a normal walk that parks at its
/// first denial while the user decides. The walk runs on its own thread; this
/// one answers its pause and always joins it before returning.
fn ask_scan(
    settings: &Effective,
    req: &ScanRequest,
    job: &ScanJob,
    progress: Option<&Progress>,
    prompter: &dyn PrivilegePrompter,
    env: &ElevationEnv,
) -> Result<ScanOutcome, FlowError> {
    let prepared = snapshots::prepare_scan(settings, req)?;
    let scan = NEXT_SCAN.fetch_add(1, Ordering::Relaxed);
    let root = prepared.root.display().to_string();
    let original_root = prepared
        .template
        .root_native
        .clone()
        .ok_or_else(|| AppError::Runtime("the scan has no native root".into()))?;
    // `run_walk` consumes the prepared scan: keep what a pause needs.
    let inputs = PreflightInputs::of(&prepared);
    let options = prepared.template.options.clone();
    let target = AttemptTarget {
        scan,
        root: &root,
        store_path: &inputs.store_path,
        original_root: &original_root,
        expected_volumes: prepared.expected_volumes(),
        options: &options,
    };
    let control = &*job.control;
    control.arm_pause_on_first_denial();
    std::thread::scope(|scope| {
        let walk = scope.spawn(move || {
            let _finished = control.finish_guard();
            let abandoned = || control.state() == ControlState::Abandoned;
            snapshots::run_walk(prepared, control, &abandoned, progress)
        });
        let decided = {
            // A panic here must not leave the walk parked: the scope would
            // wait for it forever.
            let _unwind = CancelOnUnwind(control);
            watch_walk(&target, &inputs, job, prompter, env)
        };
        let ended = walk
            .join()
            .map_err(|_| AppError::Runtime("the scan thread panicked".into()))??;
        match (decided, ended) {
            (WatchEnd::Elevated(attempt), WalkEnd::Abandoned { lock, parts }) => {
                publish_elevated(*attempt, lock, parts, &root, job, env)
            }
            (WatchEnd::Walked { .. }, WalkEnd::Abandoned { .. }) => Err(FlowError::App(
                AppError::Runtime("the scan was abandoned without a replacement".into()),
            )),
            // An interrupt that won over the abandon: the walk ended as
            // CANCELLED, and the validated attempt is dropped with its files.
            (WatchEnd::Elevated(_), WalkEnd::Finished(outcome)) => Ok(outcome),
            (WatchEnd::Walked { continued }, WalkEnd::Finished(mut outcome)) => {
                if !outcome.cancelled {
                    outcome.elevation = Some(unelevated_summary(continued));
                }
                Ok(outcome)
            }
        }
    })
}

/// Cancels the walk if the orchestrator unwinds, so the scope can join it.
struct CancelOnUnwind<'a>(&'a ScanControl);

impl Drop for CancelOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
        }
    }
}

/// How the orchestrator left the walk.
enum WatchEnd {
    /// The walk ran (or was cancelled) to its own finish.
    Walked { continued: bool },
    /// A validated elevated result replaces the walk, which was abandoned.
    Elevated(Box<ValidatedAttempt>),
}

/// What the user settled at the pause.
enum PauseDecision {
    Continue,
    Cancel,
    /// The scan was cancelled meanwhile (an interrupt raced the prompt):
    /// nothing to do but wait for the walk to finish.
    Stopped,
    Elevated(Box<ValidatedAttempt>),
}

/// Waits for the walk to pause or finish and answers its one pause.
fn watch_walk(
    target: &AttemptTarget<'_>,
    inputs: &PreflightInputs,
    job: &ScanJob,
    prompter: &dyn PrivilegePrompter,
    env: &ElevationEnv,
) -> WatchEnd {
    let control = &*job.control;
    let mut continued = false;
    loop {
        if control.wait_for_pause_or_finish() == ControlEvent::Finished {
            return WatchEnd::Walked { continued };
        }
        match decide_at_pause(target, inputs, job, prompter, env) {
            PauseDecision::Continue => {
                // The control disarmed itself: later denials do not pause.
                continued = true;
                control.resume();
            }
            PauseDecision::Cancel => control.cancel(),
            PauseDecision::Stopped => {}
            PauseDecision::Elevated(attempt) => {
                control.abandon();
                return WatchEnd::Elevated(attempt);
            }
        }
    }
}

/// Asks `AccessDenied` and, on `Authorize`, runs elevated attempts while the
/// walk stays parked, until one validates or the user continues or cancels.
fn decide_at_pause(
    target: &AttemptTarget<'_>,
    inputs: &PreflightInputs,
    job: &ScanJob,
    prompter: &dyn PrivilegePrompter,
    env: &ElevationEnv,
) -> PauseDecision {
    let control = &*job.control;
    let cancelled = || control.state() == ControlState::UserCancelled;
    let elevation_unavailable = match env.launcher.availability() {
        ElevationAvailability::Unavailable { reason } => {
            Some(format!("elevated scans are not available here ({reason})"))
        }
        _ => preflight(inputs, env).err(),
    };
    let can_elevate = elevation_unavailable.is_none();
    let prompt = PrivilegePrompt::AccessDenied {
        scan: target.scan,
        root: target.root.to_string(),
        first_denied: control
            .first_denial()
            .map(|issue| issue.path)
            .unwrap_or_default(),
        elevation_unavailable,
    };
    loop {
        let answer = prompter.ask(&prompt);
        if cancelled() {
            return PauseDecision::Stopped;
        }
        match answer {
            Some(PrivilegeDecision::ContinueWithoutElevation) => return PauseDecision::Continue,
            Some(PrivilegeDecision::Cancel) | None => return PauseDecision::Cancel,
            Some(PrivilegeDecision::Authorize) if can_elevate => break,
            Some(_) => {}
        }
    }
    loop {
        let reason = match elevated_attempt(target, job, prompter, env) {
            Ok(attempt) => return PauseDecision::Elevated(Box::new(attempt)),
            Err(AttemptError::Cancelled) => return PauseDecision::Stopped,
            Err(AttemptError::Failed(reason)) => reason,
        };
        let decision = ask_authorization_failed(prompter, target.scan, target.root, reason, true);
        if cancelled() {
            return PauseDecision::Stopped;
        }
        match decision {
            PrivilegeDecision::Retry => {}
            PrivilegeDecision::ContinueWithoutElevation => return PauseDecision::Continue,
            _ => return PauseDecision::Cancel,
        }
    }
}

/// The provenance of an `askOnAccessDenied` scan that ran without a helper.
fn unelevated_summary(continued: bool) -> ElevationSummary {
    ElevationSummary {
        path: if continued {
            ElevationPath::ContinuedWithoutElevation
        } else {
            ElevationPath::Normal
        },
        operation: None,
        session_id: None,
        requested_roots: Vec::new(),
        successful_roots: Vec::new(),
        unresolved_roots: Vec::new(),
    }
}

/// `Authorize` starts the elevated scan; `Cancel` or a failed prompt
/// declines it. Any other answer is not offered here and asks again.
fn ask_before_full_scan(prompter: &dyn PrivilegePrompter, scan: u64, root: &str) -> bool {
    let prompt = PrivilegePrompt::BeforeFullScan {
        scan,
        root: root.to_string(),
    };
    loop {
        match prompter.ask(&prompt) {
            Some(PrivilegeDecision::Authorize) => return true,
            Some(PrivilegeDecision::Cancel) | None => return false,
            Some(_) => {}
        }
    }
}

/// Asks after a failed attempt. Returns `Retry`, `ContinueWithoutElevation`
/// (only when `continue_allowed`) or `Cancel`; a failed prompt is `Cancel`,
/// and an answer that is not offered asks again.
fn ask_authorization_failed(
    prompter: &dyn PrivilegePrompter,
    scan: u64,
    root: &str,
    reason: String,
    continue_allowed: bool,
) -> PrivilegeDecision {
    let prompt = PrivilegePrompt::AuthorizationFailed {
        scan,
        root: root.to_string(),
        reason,
        continue_allowed,
    };
    loop {
        match prompter.ask(&prompt) {
            Some(PrivilegeDecision::Retry) => return PrivilegeDecision::Retry,
            Some(PrivilegeDecision::ContinueWithoutElevation) if continue_allowed => {
                return PrivilegeDecision::ContinueWithoutElevation;
            }
            Some(PrivilegeDecision::Cancel) | None => return PrivilegeDecision::Cancel,
            Some(_) => {}
        }
    }
}

/// Why a non-interactive `always` scan stops before doing anything.
fn non_interactive_refusal(settings: &Effective, availability: &ElevationAvailability) -> String {
    match availability {
        ElevationAvailability::Unavailable { reason } => format!(
            "elevated scans are not available here ({reason}); nothing was changed. \
             Run the scan without --elevate, or with --privilege normal."
        ),
        _ => {
            let store = std::path::absolute(&settings.storage_path.value)
                .unwrap_or_else(|_| settings.storage_path.value.clone());
            format!(
                "an elevated scan needs authorization outside DiskDrift, and nothing was \
                 changed. Run `diskdrift scan --elevate` in an interactive terminal: it \
                 prepares a session and shows the read-only helper command to run with \
                 administrator rights in another terminal, \
                 `sudo diskdrift --db {} helper <session>`. That command only works while \
                 an interactive scan is waiting for it.",
                store.display()
            )
        }
    }
}

/// What the free-space preflight reads from a prepared scan, copied out so
/// it can still run once the walk owns the [`PreparedScan`].
struct PreflightInputs {
    store_path: PathBuf,
    previous_records: Option<u64>,
    traversable_mounts: Vec<PathBuf>,
}

impl PreflightInputs {
    fn of(prepared: &PreparedScan) -> Self {
        PreflightInputs {
            store_path: prepared.store_path.clone(),
            previous_records: prepared.previous_records,
            traversable_mounts: prepared.traversable_mounts.clone(),
        }
    }
}

/// Pure: previous usable snapshot's record count x 1.25 if known, else the
/// sum of `used_inodes` over `prepared.traversable_mounts`; `None` when neither is known.
fn preflight_estimate(prepared: &PreflightInputs, env: &ElevationEnv) -> io::Result<Option<u64>> {
    if let Some(records) = prepared.previous_records {
        return Ok(Some(records.saturating_add(records / 4)));
    }
    let mut total: Option<u64> = None;
    for mount in &prepared.traversable_mounts {
        if let Some(used) = (env.used_inodes)(mount)? {
            total = Some(total.unwrap_or(0).saturating_add(used));
        }
    }
    Ok(total)
}

/// `Err(text)` names the estimate in bytes and the store path.
fn preflight(prepared: &PreflightInputs, env: &ElevationEnv) -> Result<(), String> {
    let estimate = match preflight_estimate(prepared, env) {
        Ok(Some(estimate)) => estimate,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(%error, "no record estimate for the elevated scan; skipping the free-space check");
            return Ok(());
        }
    };
    let free = match (env.free_space)(&prepared.store_path) {
        Ok(Some(free)) => free,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(%error, "no free space for the store; skipping the free-space check");
            return Ok(());
        }
    };
    let per_record = elevated::HelperLimits::BYTES_PER_RECORD;
    let result_bytes = estimate.saturating_mul(per_record);
    let needed = result_bytes.saturating_add(1 << 30);
    if needed > free {
        return Err(format!(
            "an elevated full scan of about {estimate} entries needs about {result_bytes} bytes \
             for its result ({per_record} B per entry) plus a 1 GiB reserve, {needed} bytes in \
             all, in {}; only {free} bytes are free there",
            prepared.store_path.display(),
        ));
    }
    Ok(())
}

/// What one elevated `full_scan` attempt runs on: a prepared scan, or (for a
/// first-denial switch) the parked walk's own root, options and volume table.
struct AttemptTarget<'a> {
    scan: u64,
    root: &'a str,
    store_path: &'a Path,
    original_root: &'a NativeRoot,
    expected_volumes: Vec<ExpectedVolume>,
    options: &'a ScanOptions,
}

/// A helper result that passed the validation pass. Its session files stay
/// until it is dropped.
struct ValidatedAttempt {
    files: SessionFiles,
    session: HelperSession,
    file: File,
    validated: Validated,
}

enum AttemptError {
    /// The attempt failed; the reason is for `AuthorizationFailed`.
    Failed(String),
    /// The scan itself was cancelled.
    Cancelled,
}

/// One attempt: a fresh session, the launch, the wait for an external
/// authorization, and the validation pass. On every failure the session
/// files are removed before this returns.
fn elevated_attempt(
    target: &AttemptTarget<'_>,
    job: &ScanJob,
    prompter: &dyn PrivilegePrompter,
    env: &ElevationEnv,
) -> Result<ValidatedAttempt, AttemptError> {
    if job.control.is_stopped() {
        return Err(AttemptError::Cancelled);
    }
    let failed = |error: &ProtocolError| AttemptError::Failed(failure_reason(error));
    let (prepared, files) = elevated::prepare_session(
        target.store_path,
        HelperOperation::FullScan,
        elevated::current_uid(),
        target.original_root.clone(),
        vec![target.original_root.path.clone()],
        target.expected_volumes.clone(),
        target.options.clone(),
    )
    .map_err(|e| failed(&e))?;
    let request = ElevationRequest {
        executable: env.executable.clone(),
        store_path: prepared.session.store_path.clone(),
        session_id: prepared.session.session_id.clone(),
        session_path: prepared.session_path.clone(),
        result_path: prepared.result_path.clone(),
    };
    let stopped = |what: &str| {
        if job.control.is_stopped() {
            AttemptError::Cancelled
        } else {
            AttemptError::Failed(what.to_string())
        }
    };
    {
        let wait = job.begin_wait();
        let is_cancelled = || job.wait_stopped();
        match env
            .launcher
            .launch(&request, ElevationConsent::Accepted, &is_cancelled)
        {
            Err(error) => return Err(AttemptError::Failed(error.to_string())),
            Ok(ElevationLaunch::Accepted) => {}
            Ok(ElevationLaunch::Declined) => {
                return Err(AttemptError::Failed(
                    "the authorization was declined".into(),
                ));
            }
            Ok(ElevationLaunch::Cancelled) => {
                return Err(stopped("the authorization was cancelled"));
            }
            Ok(ElevationLaunch::ExternalAuthorizationRequired { .. }) => {
                prompter.notify(&PrivilegePrompt::AwaitingExternalAuthorization {
                    scan: target.scan,
                    root: target.root.to_string(),
                    command: manual_authorization_instructions(&request),
                    timeout: env.poll_timeout,
                });
                match poll_result(
                    &prepared.result_path,
                    env.poll_timeout,
                    env.poll_interval,
                    &is_cancelled,
                ) {
                    Err(error) => return Err(AttemptError::Failed(error.to_string())),
                    Ok(ElevationPoll::Ready) => {}
                    Ok(ElevationPoll::Cancelled) => {
                        return Err(stopped("stopped waiting for the authorized helper"));
                    }
                    Ok(ElevationPoll::TimedOut) => {
                        return Err(AttemptError::Failed(format!(
                            "no helper result after waiting {} s",
                            env.poll_timeout.as_secs()
                        )));
                    }
                }
            }
        }
        if wait.end() {
            return Err(stopped("stopped waiting for the authorized helper"));
        }
    }
    // The result is ready: a re-run of the helper command must not reopen
    // (and truncate) it while it is read.
    files
        .expire_session()
        .map_err(|e| failed(&ProtocolError::Io(e)))?;
    prompter.notify(&PrivilegePrompt::ReadingElevatedResult {
        scan: target.scan,
        root: target.root.to_string(),
    });
    // An interrupt from here on stops the attempt: the walk (if still
    // parked) is cancelled and nothing is published.
    let interrupted = || {
        job.interrupted().then(|| {
            job.control.cancel();
            AttemptError::Cancelled
        })
    };
    let opened = elevated::open_result_for_helper(&prepared.result_path);
    if let Some(cancelled) = interrupted() {
        return Err(cancelled);
    }
    let mut file = opened.map_err(|e| failed(&ProtocolError::Io(e)))?;
    let validated = validate_pass(&mut file, &prepared.session);
    #[cfg(test)]
    if let Some(hook) = &env.after_validate {
        hook(&prepared.result_path);
    }
    if let Some(cancelled) = interrupted() {
        return Err(cancelled);
    }
    let validated = validated.map_err(|e| failed(&e))?;
    Ok(ValidatedAttempt {
        files,
        session: prepared.session,
        file,
        validated,
    })
}

/// The `AuthorizationFailed` reason for a protocol error. Only extra devices
/// mean a volume appeared while the helper ran; a missing or changed session
/// volume has its own reason.
fn failure_reason(error: &ProtocolError) -> String {
    match error {
        ProtocolError::VolumeMismatch { extra: true } => VOLUME_MOUNTED_REASON.into(),
        ProtocolError::VolumeMismatch { extra: false } => VOLUME_CHANGED_REASON.into(),
        other => other.to_string(),
    }
}

/// The publication pass: streams the validated records into a writer begun
/// under `lock`, then removes the session files. A pass-2 divergence or an
/// interrupt discards that writer and publishes nothing.
fn publish_elevated(
    attempt: ValidatedAttempt,
    lock: WriteLock,
    parts: PreparedScanParts,
    root: &str,
    job: &ScanJob,
    #[cfg_attr(not(test), allow(unused_variables))] env: &ElevationEnv,
) -> Result<ScanOutcome, FlowError> {
    let ValidatedAttempt {
        files,
        session,
        mut file,
        validated,
    } = attempt;
    let summary = ElevationSummary {
        path: ElevationPath::Elevated,
        operation: Some(HelperOperation::FullScan),
        session_id: Some(files.id().to_string()),
        requested_roots: vec![root.to_string()],
        successful_roots: vec![root.to_string()],
        unresolved_roots: validated.footer.unresolved_roots.clone(),
    };
    let mut pushed = false;
    let committed =
        snapshots::commit_records(lock, parts, validated.footer.counts.clone(), &mut |push| {
            publish_pass(&mut file, &session, &validated, &mut |record| {
                if !pushed {
                    pushed = true;
                    #[cfg(test)]
                    if let Some(hook) = &env.on_publish {
                        hook(&session.result_path);
                    }
                }
                // An interrupt discards the writer: nothing is published.
                if job.interrupted() {
                    return Err(ProtocolError::Invalid(
                        "the elevated scan was interrupted".into(),
                    ));
                }
                push(record)
            })
        });
    drop(file);
    drop(files);
    match committed {
        Err(_) if job.interrupted() => Err(FlowError::Cancelled),
        Ok(mut outcome) => {
            outcome.elevation = Some(summary);
            Ok(outcome)
        }
        Err(AppError::Runtime(message)) => Err(FlowError::App(AppError::Runtime(format!(
            "elevated result changed after validation: {message}"
        )))),
        Err(error) => Err(FlowError::App(error)),
    }
}

#[cfg(test)]
mod tests;
