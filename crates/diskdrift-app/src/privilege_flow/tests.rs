use super::*;
use crate::disks::DiskChoice;
use diskdrift_core::record::Record;
use diskdrift_core::testutil::TestDir;
#[cfg(unix)]
use diskdrift_core::testutil::test_tmp_root;
use diskdrift_platform::elevation::ElevationError;
use diskdrift_storage::{Status, Store, StoreError};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

struct Fixture {
    _dir: TestDir,
    settings: Effective,
    tree: PathBuf,
    store: PathBuf,
}

fn fixture(name: &str) -> Fixture {
    let dir = TestDir::new(name);
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("a/b")).unwrap();
    std::fs::write(tree.join("f"), b"1").unwrap();
    std::fs::write(tree.join("a/g"), b"22").unwrap();
    std::fs::write(tree.join("a/b/h"), b"333").unwrap();
    std::fs::write(dir.path().join("config.json"), r#"{"schemaVersion":1}"#).unwrap();
    let store = dir.path().join("store");
    let overrides = crate::config::Overrides {
        config: Some(dir.path().join("config.json")),
        db: Some(store.clone()),
        ..Default::default()
    };
    let settings = crate::config::resolve_with(&overrides, dir.path(), Path::new("/")).unwrap();
    Fixture {
        _dir: dir,
        settings,
        tree,
        store,
    }
}

impl Fixture {
    fn request(&self, name: &str) -> ScanRequest {
        ScanRequest::from_settings(
            &self.settings,
            Some(self.tree.clone()),
            Some(name.into()),
            &[],
        )
    }

    fn confirmed_request(&self, name: &str) -> ScanRequest {
        ScanRequest {
            disk_choice: Some(DiskChoice::Same),
            ..self.request(name)
        }
    }

    fn snapshot_names(&self) -> Vec<String> {
        if !Store::exists(&self.store) {
            return Vec::new();
        }
        Store::open(&self.store)
            .unwrap()
            .list()
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect()
    }

    fn records(&self, id: u64) -> Vec<Record> {
        Store::open(&self.store)
            .unwrap()
            .records(id)
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap()
    }

    fn assert_no_helper_files(&self) {
        assert_eq!(helper_files(&self.store), 0, "helper files left behind");
    }
}

fn helper_files(store: &Path) -> usize {
    match std::fs::read_dir(store.join("helper")) {
        Ok(entries) => entries.count(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => panic!("reading the helper dir: {error}"),
    }
}

/// Scripted answers; records every prompt, notice and the helper file count
/// at each prompt.
struct MockPrompter {
    answers: Mutex<VecDeque<Option<PrivilegeDecision>>>,
    prompts: Mutex<Vec<PrivilegePrompt>>,
    notices: Mutex<Vec<PrivilegePrompt>>,
    helper_files_at_ask: Mutex<Vec<usize>>,
    store: PathBuf,
    interrupt_on_notify: Mutex<Option<Arc<ScanJob>>>,
}

impl MockPrompter {
    fn new(store: &Path, answers: &[Option<PrivilegeDecision>]) -> Self {
        MockPrompter {
            answers: Mutex::new(answers.iter().copied().collect()),
            prompts: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            helper_files_at_ask: Mutex::new(Vec::new()),
            store: store.to_path_buf(),
            interrupt_on_notify: Mutex::new(None),
        }
    }

    fn prompts(&self) -> Vec<PrivilegePrompt> {
        self.prompts.lock().unwrap().clone()
    }
}

impl PrivilegePrompter for MockPrompter {
    fn ask(&self, prompt: &PrivilegePrompt) -> Option<PrivilegeDecision> {
        self.prompts.lock().unwrap().push(prompt.clone());
        self.helper_files_at_ask
            .lock()
            .unwrap()
            .push(helper_files(&self.store));
        self.answers.lock().unwrap().pop_front().flatten()
    }

    fn notify(&self, prompt: &PrivilegePrompt) {
        self.notices.lock().unwrap().push(prompt.clone());
        if let Some(job) = self.interrupt_on_notify.lock().unwrap().as_ref() {
            job.interrupt();
        }
    }
}

enum Outcome {
    /// Runs the helper in-process and reports `Accepted`.
    Accept,
    /// The launch itself fails.
    Fail,
    /// Asks for external authorization; nothing runs the helper.
    External,
    /// Asks for external authorization and runs the helper, as a user who
    /// runs the command at once: the wait finds the result ready.
    ExternalRan,
    /// Runs the helper, then rewrites its footer line.
    Rewrite(fn(&str) -> String),
}

struct MockLauncher {
    availability: ElevationAvailability,
    outcomes: Mutex<VecDeque<Outcome>>,
    launches: AtomicUsize,
    /// Restored to mode 0o755 before the helper runs: elevated read access.
    grant: Option<PathBuf>,
}

impl MockLauncher {
    fn new(availability: ElevationAvailability, outcomes: Vec<Outcome>) -> Arc<Self> {
        Arc::new(MockLauncher {
            availability,
            outcomes: Mutex::new(outcomes.into()),
            launches: AtomicUsize::new(0),
            grant: None,
        })
    }

    fn launches(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }

    fn run_helper(&self, request: &ElevationRequest) {
        #[cfg(unix)]
        if let Some(path) = &self.grant {
            use std::os::unix::fs::PermissionsExt;
            assert!(path.starts_with(test_tmp_root()), "{}", path.display());
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Same uid as the session's invoking uid, so it may run in-process.
        let _ = elevated::run_helper(&request.store_path, &request.session_id);
    }
}

impl ElevationLauncher for MockLauncher {
    fn availability(&self) -> ElevationAvailability {
        self.availability.clone()
    }

    fn launch(
        &self,
        request: &ElevationRequest,
        consent: ElevationConsent,
        _is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError> {
        assert_eq!(consent, ElevationConsent::Accepted);
        self.launches.fetch_add(1, Ordering::SeqCst);
        let outcome = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Outcome::Accept);
        match outcome {
            Outcome::Accept => {
                self.run_helper(request);
                Ok(ElevationLaunch::Accepted)
            }
            Outcome::Fail => Err(ElevationError::Failed("mock launch failure".into())),
            Outcome::External => Ok(ElevationLaunch::ExternalAuthorizationRequired {
                instructions: manual_authorization_instructions(request),
            }),
            Outcome::ExternalRan => {
                self.run_helper(request);
                Ok(ElevationLaunch::ExternalAuthorizationRequired {
                    instructions: manual_authorization_instructions(request),
                })
            }
            Outcome::Rewrite(rewrite) => {
                self.run_helper(request);
                rewrite_footer(&request.result_path, rewrite);
                Ok(ElevationLaunch::Accepted)
            }
        }
    }
}

/// Rewrites the last line in place, keeping the file's identity.
fn rewrite_footer(path: &Path, rewrite: fn(&str) -> String) {
    let text = std::fs::read_to_string(path).unwrap();
    let body = text.strip_suffix('\n').unwrap();
    let (head, footer) = body.rsplit_once('\n').unwrap();
    assert!(footer.starts_with(r#"{"kind":"footer""#), "{footer}");
    let rewritten = format!("{head}\n{}\n", rewrite(footer));
    assert_ne!(rewritten, text);
    // Truncate and write in place: a replaced file would change identity.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.write_all(rewritten.as_bytes()).unwrap();
    file.sync_all().unwrap();
}

fn bad_crc(footer: &str) -> String {
    let at = footer.find(r#""contentHash":"crc32:"#).unwrap() + r#""contentHash":"crc32:"#.len();
    let old = &footer[at..at + 8];
    let new = if old == "00000000" {
        "ffffffff"
    } else {
        "00000000"
    };
    format!("{}{new}{}", &footer[..at], &footer[at + 8..])
}

fn extra_device(footer: &str) -> String {
    let at = footer.find(r#""devices":["#).unwrap();
    let close = at + footer[at..].find(']').unwrap();
    format!("{},4242424242{}", &footer[..close], &footer[close..])
}

fn env(launcher: &Arc<MockLauncher>) -> ElevationEnv {
    ElevationEnv {
        launcher: launcher.clone(),
        executable: PathBuf::from("diskdrift"),
        poll_timeout: Duration::from_secs(5),
        poll_interval: Duration::from_millis(1),
        free_space: Arc::new(|_| Ok(Some(1 << 50))),
        used_inodes: Arc::new(|_| Ok(Some(1000))),
        after_validate: None,
        on_publish: None,
    }
}

fn external() -> ElevationAvailability {
    ElevationAvailability::ExternalAuthorizationRequired
}

fn run(
    f: &Fixture,
    req: &ScanRequest,
    interactive: bool,
    prompter: &MockPrompter,
    env: &ElevationEnv,
) -> Result<ScanOutcome, FlowError> {
    let job = ScanJob::new();
    run_user_scan(
        &f.settings,
        req,
        PrivilegePolicy::Always,
        interactive,
        &job,
        None,
        prompter,
        env,
    )
}

fn is_before(prompt: &PrivilegePrompt) -> bool {
    matches!(prompt, PrivilegePrompt::BeforeFullScan { .. })
}

fn failure_reason_of(prompt: &PrivilegePrompt) -> &str {
    match prompt {
        PrivilegePrompt::AuthorizationFailed {
            reason,
            continue_allowed: false,
            ..
        } => reason,
        other => panic!("expected AuthorizationFailed without continue, got {other:?}"),
    }
}

/// Restores a directory's mode when dropped, so a failing test still lets
/// the scratch directory be removed.
#[cfg(unix)]
struct ModeGuard(PathBuf);

#[cfg(unix)]
impl ModeGuard {
    fn deny(path: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        ModeGuard(path)
    }
}

#[cfg(unix)]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[cfg(unix)]
fn running_as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn always_declined_writes_nothing() {
    let f = fixture("flow-declined");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Cancel)]);
    let result = run(&f, &f.request("declined"), true, &prompter, &env(&launcher));
    assert!(matches!(result, Err(FlowError::Declined)), "{result:?}");
    assert!(f.snapshot_names().is_empty());
    assert_eq!(launcher.launches(), 0);
    f.assert_no_helper_files();
}

#[test]
fn always_authorized_commits_one_elevated_snapshot() {
    let f = fixture("flow-authorized");
    let launcher = MockLauncher::new(external(), vec![Outcome::Accept]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let outcome = run(&f, &f.request("elevated"), true, &prompter, &env(&launcher)).unwrap();
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 1);
    assert!(is_before(&prompts[0]), "{prompts:?}");
    assert_eq!(outcome.snapshot.status, Status::Completed);
    let summary = outcome.elevation.clone().unwrap();
    assert_eq!(summary.path, ElevationPath::Elevated);
    assert_eq!(summary.operation, Some(HelperOperation::FullScan));
    assert!(summary.session_id.is_some());
    assert_eq!(summary.requested_roots, summary.successful_roots);
    assert!(summary.unresolved_roots.is_empty());
    let json = serde_json::to_value(&outcome).unwrap();
    assert_eq!(json["elevation"]["path"], "elevated");
    assert_eq!(json["elevation"]["operation"], "full_scan");
    f.assert_no_helper_files();

    let normal = snapshots::scan(
        &f.settings,
        &f.confirmed_request("normal"),
        &AtomicBool::new(false),
        None,
    )
    .unwrap();
    assert!(normal.elevation.is_none());
    assert!(
        serde_json::to_value(&normal)
            .unwrap()
            .get("elevation")
            .is_none()
    );
    assert_eq!(f.snapshot_names(), ["elevated", "normal"]);
    let elevated = f.records(outcome.snapshot.id);
    assert!(elevated.len() > 4);
    assert_eq!(elevated, f.records(normal.snapshot.id));
}

#[cfg(unix)]
#[test]
fn always_elevated_reads_a_denied_dir() {
    if running_as_root() {
        return;
    }
    let f = fixture("flow-denied-dir");
    let denied = f.tree.join("a/b");
    let _guard = ModeGuard::deny(denied.clone());
    let mut launcher = MockLauncher::new(external(), vec![Outcome::Accept]);
    Arc::get_mut(&mut launcher).unwrap().grant = Some(denied);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let outcome = run(&f, &f.request("elevated"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    assert!(outcome.elevation.unwrap().unresolved_roots.is_empty());
    let names = f
        .records(outcome.snapshot.id)
        .iter()
        .map(|r| r.name.display())
        .collect::<Vec<_>>();
    assert!(names.iter().any(|n| n == "h"), "{names:?}");
    f.assert_no_helper_files();
}

#[test]
fn always_failure_then_retry_succeeds() {
    let f = fixture("flow-retry");
    let launcher = MockLauncher::new(external(), vec![Outcome::Fail, Outcome::Accept]);
    let prompter = MockPrompter::new(
        &f.store,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::Retry),
        ],
    );
    let outcome = run(&f, &f.request("retried"), true, &prompter, &env(&launcher)).unwrap();
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(is_before(&prompts[0]));
    assert!(failure_reason_of(&prompts[1]).contains("mock launch failure"));
    // The failed attempt's session files were gone before the user was asked.
    assert_eq!(prompter.helper_files_at_ask.lock().unwrap()[1], 0);
    assert_eq!(launcher.launches(), 2);
    assert_eq!(outcome.elevation.unwrap().path, ElevationPath::Elevated);
    assert_eq!(f.snapshot_names(), ["retried"]);
    f.assert_no_helper_files();
}

#[test]
fn always_failure_then_prompt_closed_is_cancel() {
    let f = fixture("flow-closed");
    let launcher = MockLauncher::new(external(), vec![Outcome::Fail]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize), None]);
    let result = run(&f, &f.request("closed"), true, &prompter, &env(&launcher));
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    assert_eq!(prompter.prompts().len(), 2);
    assert_eq!(launcher.launches(), 1);
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn external_wait_stop_raises_authorization_failed() {
    let f = fixture("flow-external-stop");
    let launcher = MockLauncher::new(external(), vec![Outcome::External]);
    let prompter = MockPrompter::new(
        &f.store,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::Cancel),
        ],
    );
    let job = ScanJob::new();
    *prompter.interrupt_on_notify.lock().unwrap() = Some(job.clone());
    let result = run_user_scan(
        &f.settings,
        &f.request("external"),
        PrivilegePolicy::Always,
        true,
        &job,
        None,
        &prompter,
        &env(&launcher),
    );
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    let notices = prompter.notices.lock().unwrap().clone();
    match notices.as_slice() {
        [PrivilegePrompt::AwaitingExternalAuthorization { command, .. }] => {
            assert!(command.contains("helper"), "{command}");
        }
        other => panic!("expected one wait notice, got {other:?}"),
    }
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    failure_reason_of(&prompts[1]);
    assert_eq!(prompter.helper_files_at_ask.lock().unwrap()[1], 0);
    // Stopping the wait did not cancel the job itself.
    assert!(!job.control.is_stopped());
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn pass_one_failure_publishes_nothing() {
    let f = fixture("flow-bad-crc");
    let launcher = MockLauncher::new(external(), vec![Outcome::Rewrite(bad_crc)]);
    let prompter = MockPrompter::new(
        &f.store,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::Cancel),
        ],
    );
    let result = run(&f, &f.request("bad"), true, &prompter, &env(&launcher));
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    let prompts = prompter.prompts();
    assert!(
        failure_reason_of(&prompts[1]).contains("content hash"),
        "{prompts:?}"
    );
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn extra_volume_is_rejected_with_retry_reason() {
    let f = fixture("flow-extra-volume");
    let launcher = MockLauncher::new(external(), vec![Outcome::Rewrite(extra_device)]);
    let prompter = MockPrompter::new(
        &f.store,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::Cancel),
        ],
    );
    let result = run(&f, &f.request("extra"), true, &prompter, &env(&launcher));
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    let prompts = prompter.prompts();
    assert!(
        failure_reason_of(&prompts[1])
            .contains("a volume was mounted during the elevated scan; retry"),
        "{prompts:?}"
    );
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn pass_two_change_publishes_nothing() {
    let f = fixture("flow-pass-two");
    let launcher = MockLauncher::new(external(), vec![Outcome::Accept]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let mut env = env(&launcher);
    env.after_validate = Some(Arc::new(|path: &Path| {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"\n").unwrap();
    }));
    let result = run(&f, &f.request("changed"), true, &prompter, &env);
    match result {
        Err(FlowError::App(AppError::Runtime(message))) => {
            assert!(
                message.starts_with("elevated result changed after validation: "),
                "{message}"
            );
        }
        other => panic!("expected a pass-2 runtime error, got {other:?}"),
    }
    assert_eq!(prompter.prompts().len(), 1);
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
    // The writer and its lock are gone.
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[test]
fn preflight_refuses_before_any_prompt() {
    let f = fixture("flow-preflight-refuses");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let mut env = env(&launcher);
    env.free_space = Arc::new(|_| Ok(Some(1 << 20)));
    env.used_inodes = Arc::new(|_| Ok(Some(10_000_000)));
    let result = run(&f, &f.request("big"), true, &prompter, &env);
    match result {
        Err(FlowError::App(AppError::Usage(text))) => {
            let store = std::path::absolute(&f.store).unwrap();
            assert!(text.contains(&store.display().to_string()), "{text}");
            assert!(text.contains("5120000000"), "{text}");
        }
        other => panic!("expected a preflight refusal, got {other:?}"),
    }
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 0);
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn preflight_skipped_without_inode_count() {
    let f = fixture("flow-preflight-skipped");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Cancel)]);
    let mut env = env(&launcher);
    env.free_space = Arc::new(|_| Ok(Some(1 << 20)));
    env.used_inodes = Arc::new(|_| Ok(None));
    let result = run(&f, &f.request("unknown"), true, &prompter, &env);
    assert!(matches!(result, Err(FlowError::Declined)), "{result:?}");
    assert_eq!(prompter.prompts().len(), 1);
    f.assert_no_helper_files();
}

#[test]
fn preflight_estimate_prefers_the_previous_snapshot() {
    let f = fixture("flow-preflight-previous");
    let root = f.tree.join("a/b");
    for i in 1..99 {
        std::fs::write(root.join(format!("file-{i}")), b"x").unwrap();
    }
    let request = |name: &str| {
        ScanRequest::from_settings(&f.settings, Some(root.clone()), Some(name.into()), &[])
    };
    let previous = snapshots::scan(
        &f.settings,
        &request("previous"),
        &AtomicBool::new(false),
        None,
    )
    .unwrap();
    assert_eq!(previous.snapshot.counts.as_ref().unwrap().entries, 100);
    let launcher = MockLauncher::new(external(), vec![]);
    let mut env = env(&launcher);
    env.used_inodes = Arc::new(|_| Ok(Some(10_000_000)));
    let mut next = request("next");
    next.disk_choice = Some(DiskChoice::Same);
    let prepared = snapshots::prepare_scan(&f.settings, &next).unwrap();
    assert_eq!(prepared.previous_records, Some(100));
    assert_eq!(
        preflight_estimate(&PreflightInputs::of(&prepared), &env).unwrap(),
        Some(125)
    );
    // Without a previous snapshot, the traversable volumes' inodes count.
    let fresh = fixture("flow-preflight-fresh");
    let prepared =
        snapshots::prepare_scan(&fresh.settings, &fresh.confirmed_request("first")).unwrap();
    assert_eq!(prepared.previous_records, None);
    assert_eq!(
        preflight_estimate(&PreflightInputs::of(&prepared), &env).unwrap(),
        Some(10_000_000 * prepared.traversable_mounts.len() as u64)
    );
    env.used_inodes = Arc::new(|_| Ok(None));
    assert_eq!(
        preflight_estimate(&PreflightInputs::of(&prepared), &env).unwrap(),
        None
    );
}

#[test]
fn always_duplicate_name_fails_before_prompt() {
    let f = fixture("flow-duplicate");
    snapshots::scan(&f.settings, &f.request("n"), &AtomicBool::new(false), None).unwrap();
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let result = run(
        &f,
        &f.confirmed_request("n"),
        true,
        &prompter,
        &env(&launcher),
    );
    assert!(
        matches!(
            &result,
            Err(FlowError::App(AppError::Store(StoreError::DuplicateName(n)))) if n == "n"
        ),
        "{result:?}"
    );
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 0);
    assert_eq!(f.snapshot_names(), ["n"]);
    f.assert_no_helper_files();
}

#[test]
fn non_interactive_always_on_external_platform_needs_consent() {
    let f = fixture("flow-non-interactive-external");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[]);
    let result = run(&f, &f.request("ni"), false, &prompter, &env(&launcher));
    match result {
        Err(FlowError::NeedsInteractiveConsent(text)) => {
            assert!(text.contains("sudo diskdrift --db"), "{text}");
            assert!(text.contains("interactive"), "{text}");
        }
        other => panic!("expected NeedsInteractiveConsent, got {other:?}"),
    }
    assert!(!f.store.exists(), "the store must not be created");
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 0);
}

#[test]
fn non_interactive_always_prompt_per_scan_launches_once_without_asking() {
    let f = fixture("flow-non-interactive-uac");
    let launcher = MockLauncher::new(ElevationAvailability::PromptPerScan, vec![Outcome::Accept]);
    let prompter = MockPrompter::new(&f.store, &[]);
    let outcome = run(&f, &f.request("uac"), false, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.elevation.unwrap().path, ElevationPath::Elevated);
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 1);
    assert_eq!(f.snapshot_names(), ["uac"]);
    f.assert_no_helper_files();
}

#[test]
fn non_interactive_prompt_per_scan_failure_needs_consent() {
    let f = fixture("flow-non-interactive-uac-fails");
    let launcher = MockLauncher::new(ElevationAvailability::PromptPerScan, vec![Outcome::Fail]);
    let prompter = MockPrompter::new(&f.store, &[]);
    let result = run(&f, &f.request("uac"), false, &prompter, &env(&launcher));
    assert!(
        matches!(&result, Err(FlowError::NeedsInteractiveConsent(t)) if t.contains("mock launch failure")),
        "{result:?}"
    );
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 1);
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn interrupt_before_launch_cancels() {
    let f = fixture("flow-interrupt-before");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let job = ScanJob::new();
    job.interrupt();
    assert!(job.control.is_stopped());
    let result = run_user_scan(
        &f.settings,
        &f.request("interrupted"),
        PrivilegePolicy::Always,
        true,
        &job,
        None,
        &prompter,
        &env(&launcher),
    );
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    assert_eq!(launcher.launches(), 0);
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
}

#[test]
fn non_user_started_requests_never_prompt() {
    let f = fixture("flow-non-user");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[]);
    let env = env(&launcher);
    let requests = [
        ScanRequest {
            background: true,
            ..f.request("background")
        },
        ScanRequest {
            disk_choice: Some(DiskChoice::Same),
            doubt_rescan: true,
            ..f.request("doubtful")
        },
        ScanRequest {
            careful: true,
            disk_choice: Some(DiskChoice::Same),
            ..f.request("careful")
        },
    ];
    for req in &requests {
        let outcome = run(&f, req, true, &prompter, &env).unwrap();
        assert!(!outcome.cancelled);
        assert!(outcome.elevation.is_none());
    }
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 0);
    assert_eq!(f.snapshot_names().len(), 3);
    f.assert_no_helper_files();
}

#[test]
fn normal_policy_scans_without_elevation() {
    let f = fixture("flow-normal");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = MockPrompter::new(&f.store, &[]);
    let job = ScanJob::new();
    let outcome = run_user_scan(
        &f.settings,
        &f.request("plain"),
        PrivilegePolicy::Normal,
        true,
        &job,
        None,
        &prompter,
        &env(&launcher),
    )
    .unwrap();
    assert!(outcome.elevation.is_none());
    assert_eq!(outcome.snapshot.status, Status::Completed);
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 0);
    f.assert_no_helper_files();
}

// --- askOnAccessDenied: the first-denial pause -----------------------------

/// Pays the platform's one-time volume lookup cost (tens of seconds on a
/// cold process) outside the per-test deadline.
fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let f = fixture("flow-warm-up");
        drop(snapshots::prepare_scan(&f.settings, &f.request("warm")).unwrap());
    });
}

/// Runs an `askOnAccessDenied` scan on its own thread.
fn spawn_ask(
    f: &Fixture,
    req: ScanRequest,
    interactive: bool,
    job: &Arc<ScanJob>,
    prompter: Arc<dyn PrivilegePrompter>,
    env: &ElevationEnv,
) -> std::sync::mpsc::Receiver<Result<ScanOutcome, FlowError>> {
    warm_up();
    let (tx, rx) = std::sync::mpsc::channel();
    let settings = f.settings.clone();
    let job = job.clone();
    let env = env.clone();
    std::thread::spawn(move || {
        let result = run_user_scan(
            &settings,
            &req,
            PrivilegePolicy::AskOnAccessDenied,
            interactive,
            &job,
            None,
            &*prompter,
            &env,
        );
        let _ = tx.send(result);
    });
    rx
}

/// The flow's result, or a failure (not a hang) after 10 s.
fn joined(
    rx: std::sync::mpsc::Receiver<Result<ScanOutcome, FlowError>>,
) -> Result<ScanOutcome, FlowError> {
    rx.recv_timeout(Duration::from_secs(10))
        .expect("run_user_scan did not return within 10 s")
}

fn run_ask(
    f: &Fixture,
    req: ScanRequest,
    interactive: bool,
    prompter: &Arc<MockPrompter>,
    env: &ElevationEnv,
) -> Result<ScanOutcome, FlowError> {
    joined(spawn_ask(
        f,
        req,
        interactive,
        &ScanJob::new(),
        prompter.clone(),
        env,
    ))
}

fn ask_prompter(f: &Fixture, answers: &[Option<PrivilegeDecision>]) -> Arc<MockPrompter> {
    Arc::new(MockPrompter::new(&f.store, answers))
}

/// The records a plain `snapshots::scan` of the fixture gives now.
fn normal_records(f: &Fixture, name: &str) -> Vec<Record> {
    let normal = snapshots::scan(
        &f.settings,
        &f.confirmed_request(name),
        &AtomicBool::new(false),
        None,
    )
    .unwrap();
    f.records(normal.snapshot.id)
}

fn statuses(f: &Fixture) -> Vec<(String, Status)> {
    Store::open(&f.store)
        .unwrap()
        .list()
        .unwrap()
        .into_iter()
        .map(|m| (m.name, m.status))
        .collect()
}

fn access_denied(prompt: &PrivilegePrompt) -> (&str, Option<&str>) {
    match prompt {
        PrivilegePrompt::AccessDenied {
            first_denied,
            elevation_unavailable,
            ..
        } => (first_denied, elevation_unavailable.as_deref()),
        other => panic!("expected AccessDenied, got {other:?}"),
    }
}

fn continue_failure_reason(prompt: &PrivilegePrompt) -> &str {
    match prompt {
        PrivilegePrompt::AuthorizationFailed {
            reason,
            continue_allowed: true,
            ..
        } => reason,
        other => panic!("expected AuthorizationFailed with continue, got {other:?}"),
    }
}

fn names(records: &[Record]) -> Vec<String> {
    records.iter().map(|r| r.name.display()).collect()
}

/// The standard fixture with `a/b` (holding `h`) unreadable.
#[cfg(unix)]
fn denied_fixture(name: &str) -> (Fixture, ModeGuard, PathBuf) {
    let f = fixture(name);
    let denied = f.tree.join("a/b");
    let guard = ModeGuard::deny(denied.clone());
    (f, guard, denied)
}

#[cfg(unix)]
fn granting_launcher(outcomes: Vec<Outcome>, grant: &Path) -> Arc<MockLauncher> {
    let mut launcher = MockLauncher::new(external(), outcomes);
    Arc::get_mut(&mut launcher).unwrap().grant = Some(grant.to_path_buf());
    launcher
}

/// Answers once, after the test releases it; tells the test when it is asked.
struct BlockingPrompter {
    asked: Mutex<std::sync::mpsc::Sender<()>>,
    release: Mutex<std::sync::mpsc::Receiver<Option<PrivilegeDecision>>>,
    prompts: Mutex<Vec<PrivilegePrompt>>,
}

impl BlockingPrompter {
    fn new() -> (
        Arc<Self>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<Option<PrivilegeDecision>>,
    ) {
        let (asked_tx, asked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let prompter = Arc::new(BlockingPrompter {
            asked: Mutex::new(asked_tx),
            release: Mutex::new(release_rx),
            prompts: Mutex::new(Vec::new()),
        });
        (prompter, asked_rx, release_tx)
    }
}

impl PrivilegePrompter for BlockingPrompter {
    fn ask(&self, prompt: &PrivilegePrompt) -> Option<PrivilegeDecision> {
        self.prompts.lock().unwrap().push(prompt.clone());
        let _ = self.asked.lock().unwrap().send(());
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .ok()
            .flatten()
    }

    fn notify(&self, _prompt: &PrivilegePrompt) {}
}

#[test]
fn denial_free_ask_scan_completes_without_prompt() {
    let f = fixture("flow-ask-denial-free");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = ask_prompter(&f, &[]);
    let outcome = run_ask(&f, f.request("free"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    assert!(prompter.prompts().is_empty());
    assert_eq!(outcome.elevation.unwrap().path, ElevationPath::Normal);
    assert_eq!(launcher.launches(), 0);
    f.assert_no_helper_files();
}

#[cfg(unix)]
#[test]
fn non_interactive_ask_never_parks() {
    if running_as_root() {
        return;
    }
    let (f, _guard, _) = denied_fixture("flow-ask-non-interactive");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = ask_prompter(&f, &[]);
    let outcome = run_ask(&f, f.request("ni"), false, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Partial);
    assert!(prompter.prompts().is_empty());
    assert_eq!(launcher.launches(), 0);
    assert_eq!(f.records(outcome.snapshot.id), normal_records(&f, "normal"));
    f.assert_no_helper_files();
}

#[cfg(unix)]
#[test]
fn pause_continue_gives_partial_like_a_normal_scan() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-continue");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::ContinueWithoutElevation)]);
    let outcome = run_ask(&f, f.request("cont"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Partial);
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    let (first_denied, unavailable) = access_denied(&prompts[0]);
    assert_eq!(Path::new(first_denied), denied.canonicalize().unwrap());
    assert_eq!(unavailable, None);
    assert_eq!(
        outcome.elevation.unwrap().path,
        ElevationPath::ContinuedWithoutElevation
    );
    assert_eq!(launcher.launches(), 0);
    assert_eq!(f.records(outcome.snapshot.id), normal_records(&f, "normal"));
    f.assert_no_helper_files();
}

#[cfg(unix)]
fn assert_cancelled_walk(f: &Fixture, answers: &[Option<PrivilegeDecision>]) {
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = ask_prompter(f, answers);
    let outcome = run_ask(f, f.request("cancelled"), true, &prompter, &env(&launcher)).unwrap();
    assert!(outcome.cancelled);
    assert_eq!(outcome.snapshot.status, Status::Cancelled);
    assert!(outcome.elevation.is_none());
    assert_eq!(prompter.prompts().len(), 1);
    assert_eq!(launcher.launches(), 0);
    assert!(
        statuses(f).iter().all(|(_, status)| !status.is_usable()),
        "{:?}",
        statuses(f)
    );
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[cfg(unix)]
#[test]
fn pause_cancel_returns_the_cancelled_outcome() {
    if running_as_root() {
        return;
    }
    let (f, _guard, _) = denied_fixture("flow-ask-cancel");
    assert_cancelled_walk(&f, &[Some(PrivilegeDecision::Cancel)]);
}

#[cfg(unix)]
#[test]
fn pause_prompt_closed_is_cancel() {
    if running_as_root() {
        return;
    }
    let (f, _guard, _) = denied_fixture("flow-ask-closed");
    assert_cancelled_walk(&f, &[None]);
}

#[cfg(unix)]
#[test]
fn pause_authorize_replaces_the_walk_with_an_elevated_snapshot() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-authorize");
    let launcher = granting_launcher(vec![Outcome::Accept], &denied);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::Authorize)]);
    let outcome = run_ask(
        &f,
        f.confirmed_request("elevated"),
        true,
        &prompter,
        &env(&launcher),
    )
    .unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    let summary = outcome.elevation.clone().unwrap();
    assert_eq!(summary.path, ElevationPath::Elevated);
    assert_eq!(summary.operation, Some(HelperOperation::FullScan));
    assert_eq!(prompter.prompts().len(), 1);
    assert_eq!(launcher.launches(), 1);
    assert_eq!(statuses(&f), [("elevated".to_string(), Status::Completed)]);
    let names = names(&f.records(outcome.snapshot.id));
    assert!(names.iter().any(|n| n == "h"), "{names:?}");
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[cfg(unix)]
#[test]
fn pause_preflight_refusal_offers_only_continue_and_cancel() {
    if running_as_root() {
        return;
    }
    let (f, _guard, _) = denied_fixture("flow-ask-preflight");
    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = ask_prompter(
        &f,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::ContinueWithoutElevation),
        ],
    );
    let mut env = env(&launcher);
    env.free_space = Arc::new(|_| Ok(Some(1 << 20)));
    env.used_inodes = Arc::new(|_| Ok(Some(10_000_000)));
    let outcome = run_ask(&f, f.request("big"), true, &prompter, &env).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Partial);
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let store = std::path::absolute(&f.store).unwrap().display().to_string();
    for prompt in &prompts {
        let (_, unavailable) = access_denied(prompt);
        let text = unavailable.expect("the preflight refusal");
        assert!(text.contains(&store), "{text}");
    }
    assert_eq!(launcher.launches(), 0);
    f.assert_no_helper_files();
}

#[cfg(unix)]
#[test]
fn pause_failure_then_continue_resumes_the_same_walk() {
    if running_as_root() {
        return;
    }
    let (f, _guard, _) = denied_fixture("flow-ask-fail-continue");
    let launcher = MockLauncher::new(external(), vec![Outcome::Fail]);
    let prompter = ask_prompter(
        &f,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::ContinueWithoutElevation),
        ],
    );
    let outcome = run_ask(&f, f.request("cont"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Partial);
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    access_denied(&prompts[0]);
    assert!(continue_failure_reason(&prompts[1]).contains("mock launch failure"));
    assert_eq!(prompter.helper_files_at_ask.lock().unwrap()[1], 0);
    assert_eq!(
        outcome.elevation.unwrap().path,
        ElevationPath::ContinuedWithoutElevation
    );
    assert_eq!(launcher.launches(), 1);
    assert_eq!(f.records(outcome.snapshot.id), normal_records(&f, "normal"));
    f.assert_no_helper_files();
}

#[cfg(unix)]
#[test]
fn pause_failure_then_retry_then_success() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-fail-retry");
    let launcher = granting_launcher(vec![Outcome::Fail, Outcome::Accept], &denied);
    let prompter = ask_prompter(
        &f,
        &[
            Some(PrivilegeDecision::Authorize),
            Some(PrivilegeDecision::Retry),
        ],
    );
    let outcome = run_ask(&f, f.request("retried"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    assert_eq!(outcome.elevation.unwrap().path, ElevationPath::Elevated);
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    continue_failure_reason(&prompts[1]);
    assert_eq!(prompter.helper_files_at_ask.lock().unwrap()[1], 0);
    assert_eq!(launcher.launches(), 2);
    assert_eq!(statuses(&f), [("retried".to_string(), Status::Completed)]);
    f.assert_no_helper_files();
}

#[cfg(unix)]
#[test]
fn pass_two_mismatch_after_abandon_is_failed_and_leaves_prior_snapshots() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-pass-two");
    let prior = normal_records(&f, "prior");
    let launcher = granting_launcher(vec![Outcome::Accept], &denied);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::Authorize)]);
    let mut env = env(&launcher);
    env.after_validate = Some(Arc::new(|path: &Path| {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"\n").unwrap();
    }));
    let result = run_ask(&f, f.confirmed_request("changed"), true, &prompter, &env);
    match result {
        Err(FlowError::App(AppError::Runtime(message))) => {
            assert!(message.contains("changed after validation"), "{message}");
        }
        other => panic!("expected a pass-2 runtime error, got {other:?}"),
    }
    assert_eq!(statuses(&f), [("prior".to_string(), Status::Partial)]);
    let id = Store::open(&f.store).unwrap().list().unwrap()[0].id;
    assert_eq!(f.records(id), prior);
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[cfg(unix)]
#[test]
fn pause_when_root_itself_is_denied() {
    if running_as_root() {
        return;
    }
    let f = fixture("flow-ask-root-denied");
    let _guard = ModeGuard::deny(f.tree.clone());
    let root = f.tree.canonicalize().unwrap();

    let launcher = MockLauncher::new(external(), vec![]);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::ContinueWithoutElevation)]);
    let outcome = run_ask(&f, f.request("cont"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Partial);
    let prompts = prompter.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_eq!(Path::new(access_denied(&prompts[0]).0), root);
    assert_eq!(f.records(outcome.snapshot.id).len(), 1);

    let launcher = granting_launcher(vec![Outcome::Accept], &f.tree);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::Authorize)]);
    let outcome = run_ask(
        &f,
        f.confirmed_request("elevated"),
        true,
        &prompter,
        &env(&launcher),
    )
    .unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    assert_eq!(outcome.elevation.unwrap().path, ElevationPath::Elevated);
    assert_eq!(
        statuses(&f),
        [
            ("cont".to_string(), Status::Partial),
            ("elevated".to_string(), Status::Completed)
        ]
    );
    let names = names(&f.records(outcome.snapshot.id));
    assert!(names.iter().any(|n| n == "h"), "{names:?}");
    f.assert_no_helper_files();
}

#[cfg(unix)]
#[test]
fn parked_scan_holds_the_lock_and_others_fail_fast() {
    if running_as_root() {
        return;
    }
    let (f, _guard, _) = denied_fixture("flow-ask-lock");
    let launcher = MockLauncher::new(external(), vec![]);
    let (prompter, asked, release) = BlockingPrompter::new();
    let job = ScanJob::new();
    let rx = spawn_ask(
        &f,
        f.request("parked"),
        true,
        &job,
        prompter.clone(),
        &env(&launcher),
    );
    asked
        .recv_timeout(Duration::from_secs(10))
        .expect("the scan never paused");
    let started = std::time::Instant::now();
    let busy = Store::open(&f.store).unwrap().lock();
    assert!(
        matches!(busy, Err(StoreError::Locked { .. })),
        "{:?}",
        busy.map(|_| ())
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    release.send(Some(PrivilegeDecision::Cancel)).unwrap();
    let outcome = joined(rx).unwrap();
    assert!(outcome.cancelled);
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[cfg(unix)]
#[test]
fn interrupt_while_parked_cancels() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-interrupt");
    let launcher = granting_launcher(vec![Outcome::Accept], &denied);
    let (prompter, asked, release) = BlockingPrompter::new();
    let job = ScanJob::new();
    let rx = spawn_ask(
        &f,
        f.confirmed_request("interrupted"),
        true,
        &job,
        prompter.clone(),
        &env(&launcher),
    );
    asked
        .recv_timeout(Duration::from_secs(10))
        .expect("the scan never paused");
    job.interrupt();
    release.send(Some(PrivilegeDecision::Authorize)).unwrap();
    let outcome = joined(rx).unwrap();
    assert!(outcome.cancelled);
    assert_eq!(outcome.snapshot.status, Status::Cancelled);
    assert!(outcome.elevation.is_none());
    assert_eq!(prompter.prompts.lock().unwrap().len(), 1);
    assert_eq!(launcher.launches(), 0);
    assert!(statuses(&f).iter().all(|(_, status)| !status.is_usable()));
    f.assert_no_helper_files();
}

// --- interrupts after the helper result is ready -----------------------------

/// The session id of a `<store>/helper/<id>.result.json` path.
fn session_id_of(result_path: &Path) -> String {
    let name = result_path.file_name().unwrap().to_str().unwrap();
    name.strip_suffix(".result.json").unwrap().to_string()
}

#[test]
fn always_interrupt_during_validation_cancels_and_writes_nothing() {
    let f = fixture("flow-always-interrupt-validate");
    let launcher = MockLauncher::new(external(), vec![Outcome::ExternalRan]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let job = ScanJob::new();
    let mut env = env(&launcher);
    let interrupter = job.clone();
    env.after_validate = Some(Arc::new(move |_: &Path| interrupter.interrupt()));
    let result = run_user_scan(
        &f.settings,
        &f.request("interrupted"),
        PrivilegePolicy::Always,
        true,
        &job,
        None,
        &prompter,
        &env,
    );
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    assert_eq!(prompter.prompts().len(), 1, "{:?}", prompter.prompts());
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[test]
fn always_interrupt_during_publish_cancels_and_writes_nothing() {
    let f = fixture("flow-always-interrupt-publish");
    let launcher = MockLauncher::new(external(), vec![Outcome::Accept]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let job = ScanJob::new();
    let mut env = env(&launcher);
    let interrupter = job.clone();
    env.on_publish = Some(Arc::new(move |_: &Path| interrupter.interrupt()));
    let result = run_user_scan(
        &f.settings,
        &f.request("interrupted"),
        PrivilegePolicy::Always,
        true,
        &job,
        None,
        &prompter,
        &env,
    );
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    assert!(f.snapshot_names().is_empty());
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[cfg(unix)]
#[test]
fn ask_interrupt_during_validation_cancels_the_parked_walk() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-interrupt-validate");
    let launcher = granting_launcher(vec![Outcome::Accept], &denied);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::Authorize)]);
    let job = ScanJob::new();
    let mut env = env(&launcher);
    let interrupter = job.clone();
    env.after_validate = Some(Arc::new(move |_: &Path| interrupter.interrupt()));
    let outcome = joined(spawn_ask(
        &f,
        f.confirmed_request("interrupted"),
        true,
        &job,
        prompter.clone(),
        &env,
    ))
    .unwrap();
    assert!(outcome.cancelled);
    assert_eq!(outcome.snapshot.status, Status::Cancelled);
    assert!(statuses(&f).iter().all(|(_, status)| !status.is_usable()));
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[cfg(unix)]
#[test]
fn ask_interrupt_during_publish_after_abandon_publishes_nothing() {
    if running_as_root() {
        return;
    }
    let (f, _guard, denied) = denied_fixture("flow-ask-interrupt-publish");
    let prior = normal_records(&f, "prior");
    let launcher = granting_launcher(vec![Outcome::Accept], &denied);
    let prompter = ask_prompter(&f, &[Some(PrivilegeDecision::Authorize)]);
    let job = ScanJob::new();
    let mut env = env(&launcher);
    let interrupter = job.clone();
    env.on_publish = Some(Arc::new(move |_: &Path| interrupter.interrupt()));
    let result = joined(spawn_ask(
        &f,
        f.confirmed_request("interrupted"),
        true,
        &job,
        prompter.clone(),
        &env,
    ));
    assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
    assert_eq!(job.control.state(), ControlState::Abandoned);
    assert_eq!(statuses(&f), [("prior".to_string(), Status::Partial)]);
    let id = Store::open(&f.store).unwrap().list().unwrap()[0].id;
    assert_eq!(f.records(id), prior);
    f.assert_no_helper_files();
    Store::open(&f.store).unwrap().lock().unwrap();
}

#[test]
fn ready_result_expires_the_session_and_still_publishes() {
    let f = fixture("flow-ready-expires");
    let launcher = MockLauncher::new(external(), vec![Outcome::ExternalRan]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let mut env = env(&launcher);
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let (errors, store) = (errors.clone(), f.store.clone());
        env.after_validate = Some(Arc::new(move |path: &Path| {
            let id = session_id_of(path);
            let mut errors = errors.lock().unwrap();
            match elevated::read_session(&store, &id) {
                Ok(_) => errors.push("read_session succeeded".into()),
                Err(error) => errors.push(error.to_string()),
            }
            // A re-run of the manual command.
            match elevated::run_helper(&store, &id) {
                Ok(()) => errors.push("run_helper succeeded".into()),
                Err(error) => errors.push(error.to_string()),
            }
        }));
    }
    let outcome = run(&f, &f.request("expired"), true, &prompter, &env).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    assert_eq!(outcome.elevation.unwrap().path, ElevationPath::Elevated);
    let errors = errors.lock().unwrap().clone();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|error| error.contains("invalid or expired session")),
        "{errors:?}"
    );
    f.assert_no_helper_files();
}

#[test]
fn ready_result_is_announced_after_the_wait_notice() {
    let f = fixture("flow-ready-notice");
    let launcher = MockLauncher::new(external(), vec![Outcome::ExternalRan]);
    let prompter = MockPrompter::new(&f.store, &[Some(PrivilegeDecision::Authorize)]);
    let outcome = run(&f, &f.request("notice"), true, &prompter, &env(&launcher)).unwrap();
    assert_eq!(outcome.snapshot.status, Status::Completed);
    let root = f.tree.canonicalize().unwrap().display().to_string();
    let notices = prompter.notices.lock().unwrap().clone();
    match notices.as_slice() {
        [
            PrivilegePrompt::AwaitingExternalAuthorization { .. },
            PrivilegePrompt::ReadingElevatedResult { root: read, .. },
        ] => assert_eq!(*read, root),
        other => panic!("expected the wait notice, then the reading notice: {other:?}"),
    }
    f.assert_no_helper_files();
}

// --- volume mismatches --------------------------------------------------------

/// Replaces the footer's device list with `devices`.
fn with_devices(footer: &str, devices: &str) -> String {
    let at = footer.find(r#""devices":["#).unwrap() + r#""devices":["#.len();
    let close = at + footer[at..].find(']').unwrap();
    format!("{}{devices}{}", &footer[..at], &footer[close..])
}

fn changed_device(footer: &str) -> String {
    with_devices(footer, "4242424242")
}

fn missing_device(footer: &str) -> String {
    with_devices(footer, "")
}

#[test]
fn changed_or_missing_volume_has_its_own_reason() {
    for (name, rewrite) in [
        ("flow-changed-volume", changed_device as fn(&str) -> String),
        ("flow-missing-volume", missing_device),
    ] {
        let f = fixture(name);
        let launcher = MockLauncher::new(external(), vec![Outcome::Rewrite(rewrite)]);
        let prompter = MockPrompter::new(
            &f.store,
            &[
                Some(PrivilegeDecision::Authorize),
                Some(PrivilegeDecision::Cancel),
            ],
        );
        let result = run(&f, &f.request("changed"), true, &prompter, &env(&launcher));
        assert!(matches!(result, Err(FlowError::Cancelled)), "{result:?}");
        let prompts = prompter.prompts();
        assert_eq!(
            failure_reason_of(&prompts[1]),
            VOLUME_CHANGED_REASON,
            "{name}: {prompts:?}"
        );
        assert!(f.snapshot_names().is_empty());
        f.assert_no_helper_files();
    }
}

#[test]
fn failure_reasons_follow_the_typed_volume_error() {
    assert_eq!(
        failure_reason(&ProtocolError::VolumeMismatch { extra: true }),
        VOLUME_MOUNTED_REASON
    );
    assert_eq!(
        failure_reason(&ProtocolError::VolumeMismatch { extra: false }),
        VOLUME_CHANGED_REASON
    );
    // A corrupt record stays a validation error, whatever its text says.
    let corrupt = ProtocolError::Invalid("record has a foreign volume index".into());
    assert_eq!(failure_reason(&corrupt), corrupt.to_string());
    // A helper's `failed` line keeps the type across the process boundary.
    for extra in [true, false] {
        let error = ProtocolError::VolumeMismatch { extra };
        assert!(matches!(
            ProtocolError::from_failed_reason(error.to_string()),
            ProtocolError::VolumeMismatch { extra: e } if e == extra
        ));
    }
    assert!(matches!(
        ProtocolError::from_failed_reason("record limit 3 reached".into()),
        ProtocolError::HelperFailed(_)
    ));
}
