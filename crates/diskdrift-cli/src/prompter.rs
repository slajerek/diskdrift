//! The CLI's answers to the privilege flow's prompts (spec 3D, "CLI Flow")
//! and the Ctrl-C handling of a scan. The flow itself lives in
//! `diskdrift_app::privilege_flow`; this only asks, prints and listens.

use diskdrift_app::core::control::ControlState;
use diskdrift_app::privilege_flow::{
    PrivilegeDecision, PrivilegePrompt, PrivilegePrompter, ScanJob,
};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// What the Ctrl-C handler should do after a press.
#[derive(Debug, PartialEq, Eq)]
pub enum Press {
    Handled,
    /// A second press while a cancel or interrupt is already pending and no
    /// prompt is open: the user wants out now.
    Exit,
}

/// The state shared by the Ctrl-C handler, the stdin reader thread, the
/// prompter and the progress line.
pub struct ScanSignals {
    job: Arc<ScanJob>,
    state: Mutex<SignalState>,
    changed: Condvar,
}

#[derive(Default)]
struct SignalState {
    /// A prompt is waiting for an answer.
    in_prompt: bool,
    /// Ctrl-C arrived while the current prompt was open.
    prompt_interrupted: bool,
    /// A prompt or the authorization notice owns stderr: no progress line.
    quiet: bool,
    lines: VecDeque<String>,
    eof: bool,
}

impl ScanSignals {
    pub fn new(job: Arc<ScanJob>) -> Arc<Self> {
        Arc::new(ScanSignals {
            job,
            state: Mutex::new(SignalState::default()),
            changed: Condvar::new(),
        })
    }

    pub fn job(&self) -> &Arc<ScanJob> {
        &self.job
    }

    fn lock(&self) -> MutexGuard<'_, SignalState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One Ctrl-C. It always interrupts the job (stops an elevation wait,
    /// otherwise cancels the scan). An open prompt answers `None`, which the
    /// flow takes as Cancel. Only a press with no prompt open and a cancel
    /// or interrupt already pending asks for the hard exit; the interrupt
    /// flag counts even after the walk was abandoned, when `cancel` no
    /// longer changes the control state.
    pub fn press(&self) -> Press {
        let mut state = self.lock();
        if state.in_prompt {
            state.prompt_interrupted = true;
            self.changed.notify_all();
        } else if self.job.interrupted() || self.job.control.state() == ControlState::UserCancelled
        {
            return Press::Exit;
        }
        drop(state);
        self.job.interrupt();
        Press::Handled
    }

    /// Routes Ctrl-C to [`ScanSignals::press`] for the rest of the process.
    pub fn install(self: &Arc<Self>, exit_code: i32) {
        let signals = self.clone();
        let _ = ctrlc::set_handler(move || {
            if signals.press() == Press::Exit {
                std::process::exit(exit_code);
            }
        });
    }

    /// Runs `draw` unless a prompt or the authorization notice owns stderr.
    pub fn unless_prompting(&self, draw: impl FnOnce()) {
        let state = self.lock();
        if !state.quiet {
            draw();
        }
    }

    fn push_line(&self, line: String) {
        self.lock().lines.push_back(line);
        self.changed.notify_all();
    }

    fn end_of_input(&self) {
        self.lock().eof = true;
        self.changed.notify_all();
    }
}

/// Answers the privilege flow on a terminal: writes the prompt to `out`
/// (stderr) and reads answers line by line from a reader thread (stdin), so
/// a Ctrl-C can end a prompt while the read still blocks.
pub struct CliPrompter {
    signals: Arc<ScanSignals>,
    /// Taken by the reader thread on the first prompt, so a run that never
    /// asks never reads stdin.
    reader: Mutex<Option<Box<dyn BufRead + Send>>>,
    out: Mutex<Box<dyn Write + Send>>,
}

impl CliPrompter {
    pub fn new(
        signals: Arc<ScanSignals>,
        reader: Box<dyn BufRead + Send>,
        out: Box<dyn Write + Send>,
    ) -> Self {
        CliPrompter {
            signals,
            reader: Mutex::new(Some(reader)),
            out: Mutex::new(out),
        }
    }

    /// Reads stdin, writes stderr.
    pub fn stdio(signals: Arc<ScanSignals>) -> Self {
        CliPrompter::new(
            signals,
            Box::new(std::io::BufReader::new(std::io::stdin())),
            Box::new(std::io::stderr()),
        )
    }

    fn start_reader(&self) {
        let Some(mut reader) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let signals = self.signals.clone();
        std::thread::spawn(move || {
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => signals.push_line(line),
                }
            }
            signals.end_of_input();
        });
    }

    fn write(&self, text: &str) {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    /// Waits for the next answer line; `None` on Ctrl-C or end of input.
    fn next_line<'a>(
        &'a self,
        mut state: MutexGuard<'a, SignalState>,
    ) -> (MutexGuard<'a, SignalState>, Option<String>) {
        loop {
            if state.prompt_interrupted {
                return (state, None);
            }
            if let Some(line) = state.lines.pop_front() {
                return (state, Some(line));
            }
            if state.eof {
                return (state, None);
            }
            state = self
                .signals
                .changed
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl PrivilegePrompter for CliPrompter {
    fn ask(&self, prompt: &PrivilegePrompt) -> Option<PrivilegeDecision> {
        let Some(question) = Question::of(prompt) else {
            self.notify(prompt);
            return None;
        };
        let mut state = self.signals.lock();
        state.in_prompt = true;
        state.prompt_interrupted = false;
        state.quiet = true;
        // Only a line typed for this prompt answers it: drop what was typed
        // before it opened (during the scan or a wait).
        state.lines.clear();
        // Started under the lock: the reader's first line waits for it, so it
        // cannot be queued (and dropped) before the clear above.
        self.start_reader();
        let answer = loop {
            self.write(&question.text);
            let (guard, line) = self.next_line(state);
            state = guard;
            let Some(line) = line else {
                self.write("\n");
                break None;
            };
            if let Some(decision) = question.decide(line.trim()) {
                break Some(decision);
            }
            self.write(&format!("Please answer {}.\n", question.keys()));
        };
        state.in_prompt = false;
        state.prompt_interrupted = false;
        state.quiet = false;
        answer
    }

    fn notify(&self, prompt: &PrivilegePrompt) {
        match prompt {
            PrivilegePrompt::AwaitingExternalAuthorization {
                command, timeout, ..
            } => {
                self.signals.lock().quiet = true;
                let minutes = timeout.as_secs().div_ceil(60);
                self.write(&format!(
                    "\r\x1b[2K{command}\n\nWaiting up to {minutes} min (Ctrl-C stops waiting)\n"
                ));
            }
            PrivilegePrompt::ReadingElevatedResult { .. } => {
                self.write("\r\x1b[2KReading the elevated result…\n");
                // The command is no longer usable: the progress line may come back.
                self.signals.lock().quiet = false;
            }
            _ => {}
        }
    }
}

/// One prompt as the terminal shows it: the text and the offered keys.
struct Question {
    text: String,
    choices: Vec<(char, PrivilegeDecision)>,
}

impl Question {
    fn of(prompt: &PrivilegePrompt) -> Option<Question> {
        let mut text = String::from("\r\x1b[2K");
        let mut choices = Vec::new();
        let mut offer = |text: &mut String, key: char, decision, what: &str| {
            text.push_str(&format!("  [{key}] {what}\n"));
            choices.push((key, decision));
        };
        match prompt {
            PrivilegePrompt::BeforeFullScan { root, .. } => {
                text.push_str(&format!(
                    "The scan of {root} will run with administrator rights, in a \
                     read-only helper you authorize in another terminal.\n"
                ));
                offer(
                    &mut text,
                    'e',
                    PrivilegeDecision::Authorize,
                    "elevate: prepare the elevated scan and show the helper command",
                );
                offer(
                    &mut text,
                    'q',
                    PrivilegeDecision::Cancel,
                    "quit: cancel, nothing is scanned",
                );
            }
            PrivilegePrompt::AccessDenied {
                root,
                first_denied,
                elevation_unavailable,
                ..
            } => {
                text.push_str(&format!(
                    "Access denied: {first_denied}\nThe scan of {root} is paused.\n"
                ));
                match elevation_unavailable {
                    Some(reason) => {
                        text.push_str(&format!("An elevated scan is not possible: {reason}\n"));
                    }
                    None => offer(
                        &mut text,
                        'e',
                        PrivilegeDecision::Authorize,
                        "elevate: switch to an elevated scan of the whole root",
                    ),
                }
                offer(
                    &mut text,
                    'c',
                    PrivilegeDecision::ContinueWithoutElevation,
                    "continue: finish without elevation; the snapshot will be PARTIAL",
                );
                offer(
                    &mut text,
                    'q',
                    PrivilegeDecision::Cancel,
                    "quit: cancel the scan (no data is kept)",
                );
            }
            PrivilegePrompt::AuthorizationFailed {
                root,
                reason,
                continue_allowed,
                ..
            } => {
                text.push_str(&format!(
                    "The elevated scan of {root} did not complete: {reason}\n"
                ));
                offer(
                    &mut text,
                    'r',
                    PrivilegeDecision::Retry,
                    "retry: prepare a new helper session and wait again",
                );
                if *continue_allowed {
                    offer(
                        &mut text,
                        'c',
                        PrivilegeDecision::ContinueWithoutElevation,
                        "continue: finish without elevation; the snapshot will be PARTIAL",
                    );
                }
                offer(
                    &mut text,
                    'q',
                    PrivilegeDecision::Cancel,
                    "quit: cancel the scan (no data is kept)",
                );
            }
            PrivilegePrompt::AwaitingExternalAuthorization { .. }
            | PrivilegePrompt::ReadingElevatedResult { .. } => return None,
        }
        let keys: Vec<String> = choices.iter().map(|(k, _)| k.to_string()).collect();
        text.push_str(&format!("Choice [{}]: ", keys.join("/")));
        Some(Question { text, choices })
    }

    fn decide(&self, answer: &str) -> Option<PrivilegeDecision> {
        let mut chars = answer.chars();
        let key = chars.next()?.to_ascii_lowercase();
        if chars.next().is_some() {
            return None;
        }
        self.choices
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, decision)| *decision)
    }

    fn keys(&self) -> String {
        let keys: Vec<String> = self.choices.iter().map(|(k, _)| k.to_string()).collect();
        keys.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A `Write` the test can read back.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// A reader that blocks until the test ends, like a terminal nobody types into.
    struct Blocking(mpsc::Receiver<()>);

    impl std::io::Read for Blocking {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    fn with_input(input: &str) -> (CliPrompter, Shared) {
        let out = Shared::default();
        let prompter = CliPrompter::new(
            ScanSignals::new(ScanJob::new()),
            Box::new(Cursor::new(input.to_string().into_bytes())),
            Box::new(out.clone()),
        );
        (prompter, out)
    }

    fn before() -> PrivilegePrompt {
        PrivilegePrompt::BeforeFullScan {
            scan: 1,
            root: "/data".into(),
        }
    }

    fn denied(unavailable: Option<&str>) -> PrivilegePrompt {
        PrivilegePrompt::AccessDenied {
            scan: 1,
            root: "/data".into(),
            first_denied: "/data/locked".into(),
            elevation_unavailable: unavailable.map(str::to_string),
        }
    }

    fn failed(continue_allowed: bool) -> PrivilegePrompt {
        PrivilegePrompt::AuthorizationFailed {
            scan: 1,
            root: "/data".into(),
            reason: "the wait was stopped".into(),
            continue_allowed,
        }
    }

    #[test]
    fn cli_prompter_maps_keys() {
        use PrivilegeDecision::*;
        let cases: Vec<(PrivilegePrompt, &str, PrivilegeDecision)> = vec![
            (before(), "e\n", Authorize),
            (before(), "Q\n", Cancel),
            (denied(None), "e\n", Authorize),
            (denied(None), " c \n", ContinueWithoutElevation),
            (denied(None), "q\n", Cancel),
            (failed(true), "r\n", Retry),
            (failed(true), "c\n", ContinueWithoutElevation),
            (failed(true), "q\n", Cancel),
            // Keys that are not offered repeat the prompt.
            (before(), "c\nx\n\ne\n", Authorize),
            (
                denied(Some("no helper here")),
                "e\nc\n",
                ContinueWithoutElevation,
            ),
            (failed(false), "c\nr\n", Retry),
        ];
        for (prompt, input, expected) in cases {
            let (prompter, out) = with_input(input);
            assert_eq!(
                prompter.ask(&prompt),
                Some(expected),
                "{prompt:?} {input:?}"
            );
            let shown = out.text();
            let lines = input.lines().count();
            assert_eq!(
                shown.matches("Choice [").count(),
                lines,
                "every unusable answer repeats the prompt: {shown}"
            );
        }
        let (prompter, out) = with_input("q\n");
        prompter.ask(&failed(false));
        assert!(!out.text().contains("[c]"), "{}", out.text());
        assert!(out.text().contains("Choice [r/q]"), "{}", out.text());
        let (prompter, out) = with_input("q\n");
        prompter.ask(&denied(Some("no helper here")));
        assert!(!out.text().contains("[e]"), "{}", out.text());
        assert!(out.text().contains("no helper here"), "{}", out.text());
    }

    #[test]
    fn eof_is_none() {
        let (prompter, _) = with_input("");
        assert_eq!(prompter.ask(&before()), None);
        let (prompter, _) = with_input("x\n");
        assert_eq!(prompter.ask(&denied(None)), None);
    }

    #[test]
    fn notify_prints_the_command_unwrapped() {
        let (prompter, out) = with_input("");
        let command = "Run this read-only helper command in another terminal:\n\n\
                       sudo diskdrift --db /s helper 0123\n\nDiskDrift does not invoke sudo.";
        prompter.notify(&PrivilegePrompt::AwaitingExternalAuthorization {
            scan: 1,
            root: "/data".into(),
            command: command.into(),
            timeout: Duration::from_secs(3600),
        });
        let shown = out.text();
        assert!(shown.contains(command), "{shown}");
        assert!(
            shown.contains("Waiting up to 60 min (Ctrl-C stops waiting)"),
            "{shown}"
        );
    }

    #[test]
    fn ctrl_c_during_prompt_cancels() {
        let job = ScanJob::new();
        let signals = ScanSignals::new(job.clone());
        let (_keep_blocking, rx) = mpsc::channel();
        let prompter = Arc::new(CliPrompter::new(
            signals.clone(),
            Box::new(std::io::BufReader::new(Blocking(rx))),
            Box::new(Shared::default()),
        ));
        let (answered, answer) = mpsc::channel();
        {
            let prompter = prompter.clone();
            std::thread::spawn(move || {
                let _ = answered.send(prompter.ask(&denied(None)));
            });
        }
        // The prompt is open once the prompter holds `in_prompt`.
        while !signals.lock().in_prompt {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(signals.press(), Press::Handled, "no hard exit at a prompt");
        assert_eq!(
            answer.recv_timeout(Duration::from_millis(500)),
            Ok(None),
            "Ctrl-C at a prompt answers Cancel"
        );
        assert_eq!(job.control.state(), ControlState::UserCancelled);
        // A further press with no prompt open and the cancel pending exits.
        assert_eq!(signals.press(), Press::Exit);
    }

    /// A terminal the test types into: each sent chunk is one read.
    struct Typed(mpsc::Receiver<Vec<u8>>);

    impl std::io::Read for Typed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.recv() {
                Ok(bytes) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Err(_) => Ok(0),
            }
        }
    }

    #[test]
    fn a_line_typed_before_a_prompt_does_not_answer_it() {
        let signals = ScanSignals::new(ScanJob::new());
        let (typed, rx) = mpsc::channel::<Vec<u8>>();
        let prompter = Arc::new(CliPrompter::new(
            signals.clone(),
            Box::new(std::io::BufReader::new(Typed(rx))),
            Box::new(Shared::default()),
        ));
        typed.send(b"e\n".to_vec()).unwrap();
        assert_eq!(prompter.ask(&before()), Some(PrivilegeDecision::Authorize));
        // A stray line while no prompt is open (during the scan).
        typed.send(b"c\n".to_vec()).unwrap();
        while signals.lock().lines.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (answered, answer) = mpsc::channel();
        {
            let prompter = prompter.clone();
            std::thread::spawn(move || {
                let _ = answered.send(prompter.ask(&denied(None)));
            });
        }
        // Type the real answer once the prompt waits for one; a prompt that
        // took the stray line has answered already.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let got = loop {
            if let Ok(got) = answer.try_recv() {
                break got;
            }
            if signals.lock().in_prompt && signals.lock().lines.is_empty() {
                typed.send(b"q\n".to_vec()).unwrap();
                break answer.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the prompt never opened"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            got,
            Some(PrivilegeDecision::Cancel),
            "the stray 'c' must not continue the scan"
        );
    }

    #[test]
    fn reading_notice_prints_its_line_and_ends_the_quiet() {
        let (prompter, out) = with_input("");
        prompter.notify(&PrivilegePrompt::AwaitingExternalAuthorization {
            scan: 1,
            root: "/data".into(),
            command: "sudo diskdrift --db /s helper 0123".into(),
            timeout: Duration::from_secs(60),
        });
        assert!(prompter.signals.lock().quiet);
        prompter.notify(&PrivilegePrompt::ReadingElevatedResult {
            scan: 1,
            root: "/data".into(),
        });
        assert!(
            out.text()
                .ends_with("(Ctrl-C stops waiting)\n\r\x1b[2KReading the elevated result…\n"),
            "{}",
            out.text()
        );
        assert!(!prompter.signals.lock().quiet);
    }

    #[test]
    fn second_press_exits_once_the_walk_is_abandoned() {
        let job = ScanJob::new();
        let signals = ScanSignals::new(job.clone());
        // An elevated result is being published: `cancel` is ignored now.
        job.control.abandon();
        assert_eq!(
            signals.press(),
            Press::Handled,
            "the first press interrupts"
        );
        assert!(job.interrupted());
        assert_eq!(job.control.state(), ControlState::Abandoned);
        assert_eq!(signals.press(), Press::Exit);
    }

    #[test]
    fn first_press_outside_a_prompt_interrupts_without_exiting() {
        let job = ScanJob::new();
        let signals = ScanSignals::new(job.clone());
        assert_eq!(signals.press(), Press::Handled);
        assert_eq!(job.control.state(), ControlState::UserCancelled);
        assert_eq!(signals.press(), Press::Exit);
    }
}
