//! The platform boundary for explicitly authorized elevated read-only scans.
//!
//! This module does not own credentials or session files. The application creates
//! and validates those files, then passes their paths here. Unix launchers only
//! provide a manual command and poll the parent-owned result file; they never run
//! `sudo` or `pkexec` themselves.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// Whether this platform can obtain elevation for one scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationAvailability {
    /// This platform has no supported authorization path.
    Unavailable { reason: String },
    /// The platform can prompt for each explicit launch.
    PromptPerScan,
    /// The user must authorize the helper outside DiskDrift.
    ExternalAuthorizationRequired,
}

/// The paths and identity of one application-owned helper session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElevationRequest {
    pub executable: PathBuf,
    pub store_path: PathBuf,
    pub session_id: String,
    pub session_path: PathBuf,
    pub result_path: PathBuf,
}

/// Consent must be explicit before a launcher is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationConsent {
    Accepted,
    Declined,
}

/// The non-error outcomes of an authorization attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationLaunch {
    /// The platform accepted the helper launch and waited for it to finish.
    Accepted,
    Declined,
    Cancelled,
    /// The user must run the returned command, after which the app can poll the
    /// parent-owned result path with [`poll_result`].
    ExternalAuthorizationRequired {
        instructions: String,
    },
}

/// Failures that prevent an authorization attempt from completing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ElevationError {
    #[error("elevation is unavailable: {reason}")]
    Unavailable { reason: String },
    #[error("elevation launch failed: {0}")]
    Failed(String),
    #[error("elevation I/O failed: {0}")]
    Io(String),
}

impl From<std::io::Error> for ElevationError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Read-only launcher boundary used by the application and by tests.
pub trait ElevationLauncher: Send + Sync {
    fn availability(&self) -> ElevationAvailability;

    fn launch(
        &self,
        request: &ElevationRequest,
        consent: ElevationConsent,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError>;
}

/// Result-file polling outcomes. Parsing and validating the helper result stays
/// in the application protocol layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationPoll {
    Ready,
    Cancelled,
    TimedOut,
}

/// Waits until the parent-owned result file contains data, without modifying it.
pub fn poll_result(
    result_path: &Path,
    timeout: Duration,
    interval: Duration,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ElevationPoll, ElevationError> {
    let started = Instant::now();
    loop {
        if is_cancelled() {
            return Ok(ElevationPoll::Cancelled);
        }

        let metadata = fs::symlink_metadata(result_path)?;
        if !metadata.file_type().is_file() {
            return Err(ElevationError::Failed(
                "helper result path is not a regular file".into(),
            ));
        }
        if metadata.len() > 0 && result_complete(result_path)? {
            return Ok(ElevationPoll::Ready);
        }

        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(ElevationPoll::TimedOut);
        }

        if interval.is_zero() {
            thread::yield_now();
        } else {
            thread::sleep(interval.min(remaining));
        }
    }
}

/// The first bytes of a v4 result's integrity footer line.
pub const RESULT_FOOTER_PREFIX: &[u8] = br#"{"kind":"footer""#;
/// The last bytes of a complete v4 footer line (before its newline).
pub const RESULT_COMPLETE_SUFFIX: &[u8] = br#""complete":true}"#;
/// The first bytes of the line a helper writes when it stops early.
pub const RESULT_FAILED_PREFIX: &[u8] = br#"{"kind":"failed""#;

/// Beyond any valid footer line (64 MiB); a longer last line is handed to the
/// parent, whose limits reject it.
const MAX_TERMINAL_LINE_SCAN: u64 = 65 << 20;

/// True once the last newline-terminated line is a complete footer or a
/// `failed` line. Only the file's tail is read.
fn result_complete(path: &Path) -> Result<bool, ElevationError> {
    const CHUNK: u64 = 64 << 10;
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    if length < 2 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(length - 1))?;
    let mut last = [0u8; 1];
    if file.read_exact(&mut last).is_err() || last[0] != b'\n' {
        return Ok(false);
    }
    // Walk back from the final newline to the start of the last line.
    let line_end = length - 1;
    let mut line_start = 0;
    let mut cursor = line_end;
    let mut buf = vec![0u8; CHUNK as usize];
    'scan: while cursor > 0 {
        if line_end - cursor > MAX_TERMINAL_LINE_SCAN {
            return Ok(true);
        }
        let read = cursor.min(CHUNK);
        let from = cursor - read;
        file.seek(SeekFrom::Start(from))?;
        if file.read_exact(&mut buf[..read as usize]).is_err() {
            return Ok(false);
        }
        if let Some(index) = buf[..read as usize].iter().rposition(|byte| *byte == b'\n') {
            line_start = from + index as u64 + 1;
            break 'scan;
        }
        cursor = from;
    }
    let line_len = line_end - line_start;
    let head_len = line_len.min(RESULT_FOOTER_PREFIX.len().max(RESULT_FAILED_PREFIX.len()) as u64);
    let mut head = vec![0u8; head_len as usize];
    file.seek(SeekFrom::Start(line_start))?;
    if file.read_exact(&mut head).is_err() {
        return Ok(false);
    }
    if head.starts_with(RESULT_FAILED_PREFIX) {
        return Ok(true);
    }
    if !head.starts_with(RESULT_FOOTER_PREFIX) || line_len < RESULT_COMPLETE_SUFFIX.len() as u64 {
        return Ok(false);
    }
    let mut tail = vec![0u8; RESULT_COMPLETE_SUFFIX.len()];
    file.seek(SeekFrom::Start(
        line_end - RESULT_COMPLETE_SUFFIX.len() as u64,
    ))?;
    if file.read_exact(&mut tail).is_err() {
        return Ok(false);
    }
    Ok(tail == RESULT_COMPLETE_SUFFIX)
}

/// Produces the manual authorization command without executing it.
pub fn manual_authorization_instructions(request: &ElevationRequest) -> String {
    let command = format!(
        "sudo {} --db {} helper {}",
        shell_word(&request.executable),
        shell_word(&request.store_path),
        shell_word(Path::new(&request.session_id)),
    );

    instructions_text(&command, cfg!(target_os = "linux"))
}

/// The instruction text around `command`; `linux` adds the `pkexec` note.
fn instructions_text(command: &str, linux: bool) -> String {
    if linux {
        format!(
            concat!(
                "Run this read-only helper command in another terminal:\n\n{command}\n\n",
                "If a desktop authorization agent is available, `pkexec {pkexec}` may be used ",
                "instead; DiskDrift does not invoke either command.",
            ),
            command = command,
            pkexec = command.strip_prefix("sudo ").unwrap_or(command),
        )
    } else {
        format!(
            "Run this read-only helper command in another terminal:\n\n{command}\n\nDiskDrift does not invoke sudo or store credentials."
        )
    }
}

#[cfg(unix)]
fn shell_word(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    if let Ok(value) = std::str::from_utf8(bytes)
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "/._-:".contains(character))
    {
        return value.to_owned();
    }

    let mut quoted = String::from("$'");
    for byte in bytes {
        match byte {
            b'\\' => quoted.push_str("\\\\"),
            b'\'' => quoted.push_str("\\'"),
            b' '..=b'~' if *byte != b'`' && *byte != b'$' => quoted.push(*byte as char),
            _ => quoted.push_str(&format!("\\x{byte:02x}")),
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(not(unix))]
fn shell_word(path: &Path) -> String {
    let value = path.to_string_lossy();
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "/._-:\\".contains(character))
    {
        return value.into_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct ManualElevationLauncher;

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ElevationLauncher for ManualElevationLauncher {
    fn availability(&self) -> ElevationAvailability {
        ElevationAvailability::ExternalAuthorizationRequired
    }

    fn launch(
        &self,
        request: &ElevationRequest,
        consent: ElevationConsent,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError> {
        if is_cancelled() {
            return Ok(ElevationLaunch::Cancelled);
        }
        if consent == ElevationConsent::Declined {
            return Ok(ElevationLaunch::Declined);
        }
        Ok(ElevationLaunch::ExternalAuthorizationRequired {
            instructions: manual_authorization_instructions(request),
        })
    }
}

#[cfg(all(not(windows), not(any(target_os = "macos", target_os = "linux"))))]
struct UnavailableElevationLauncher {
    reason: &'static str,
}

#[cfg(all(not(windows), not(any(target_os = "macos", target_os = "linux"))))]
impl ElevationLauncher for UnavailableElevationLauncher {
    fn availability(&self) -> ElevationAvailability {
        ElevationAvailability::Unavailable {
            reason: self.reason.into(),
        }
    }

    fn launch(
        &self,
        _request: &ElevationRequest,
        _consent: ElevationConsent,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError> {
        if is_cancelled() {
            return Ok(ElevationLaunch::Cancelled);
        }
        Err(ElevationError::Unavailable {
            reason: self.reason.into(),
        })
    }
}

#[cfg(windows)]
struct WindowsElevationLauncher;

#[cfg(windows)]
impl ElevationLauncher for WindowsElevationLauncher {
    fn availability(&self) -> ElevationAvailability {
        ElevationAvailability::PromptPerScan
    }

    fn launch(
        &self,
        request: &ElevationRequest,
        consent: ElevationConsent,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ElevationLaunch, ElevationError> {
        if is_cancelled() {
            return Ok(ElevationLaunch::Cancelled);
        }
        if consent == ElevationConsent::Declined {
            return Ok(ElevationLaunch::Declined);
        }
        launch_windows_runas(request, is_cancelled)
    }
}

/// Returns the platform's default launcher. Unix implementations never spawn a
/// process; Windows uses UAC only after explicit consent.
pub fn default_elevation_launcher() -> Box<dyn ElevationLauncher> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        Box::new(ManualElevationLauncher)
    }
    #[cfg(windows)]
    {
        return Box::new(WindowsElevationLauncher);
    }
    #[cfg(all(not(windows), not(any(target_os = "macos", target_os = "linux"))))]
    {
        Box::new(UnavailableElevationLauncher {
            reason: "elevated scan launching is not implemented on this platform",
        })
    }
}

#[cfg(windows)]
/// Builds the exact UTF-16 parameter string passed to the UAC `runas` verb.
pub fn windows_runas_command(request: &ElevationRequest) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    let mut command = Vec::new();
    append_windows_arg(
        &mut command,
        &OsStr::new("--db").encode_wide().collect::<Vec<_>>(),
    );
    append_windows_arg(
        &mut command,
        &request
            .store_path
            .as_os_str()
            .encode_wide()
            .collect::<Vec<_>>(),
    );
    append_windows_arg(
        &mut command,
        &OsStr::new("helper").encode_wide().collect::<Vec<_>>(),
    );
    append_windows_arg(
        &mut command,
        &OsStr::new(&request.session_id)
            .encode_wide()
            .collect::<Vec<_>>(),
    );
    command.push(0);
    command
}

#[cfg(windows)]
fn append_windows_arg(command: &mut Vec<u16>, value: &[u16]) {
    if !command.is_empty() {
        command.push(b' ' as u16);
    }
    let needs_quotes = value.is_empty()
        || value
            .iter()
            .any(|unit| *unit == b' ' as u16 || *unit == b'\t' as u16 || *unit == b'"' as u16);
    if !needs_quotes {
        command.extend_from_slice(value);
        return;
    }

    command.push(b'"' as u16);
    let mut slashes = 0;
    for unit in value {
        if *unit == b'\\' as u16 {
            slashes += 1;
        } else if *unit == b'"' as u16 {
            command.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
            command.push(*unit);
            slashes = 0;
        } else {
            command.extend(std::iter::repeat_n(b'\\' as u16, slashes));
            command.push(*unit);
            slashes = 0;
        }
    }
    command.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    command.push(b'"' as u16);
}

#[cfg(windows)]
fn launch_windows_runas(
    request: &ElevationRequest,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ElevationLaunch, ElevationError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    let verb: Vec<u16> = OsStr::new("runas")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let file: Vec<u16> = request
        .executable
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let parameters = windows_runas_command(request);
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: std::ptr::null_mut(),
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        lpDirectory: std::ptr::null(),
        nShow: 1,
        hInstApp: std::ptr::null_mut(),
        lpIDList: std::ptr::null_mut(),
        lpClass: std::ptr::null(),
        hkeyClass: std::ptr::null_mut(),
        dwHotKey: 0,
        Anonymous: unsafe { std::mem::zeroed() },
        hProcess: std::ptr::null_mut(),
    };

    if unsafe { ShellExecuteExW(&mut execute) } == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(1223) {
            return Ok(ElevationLaunch::Declined);
        }
        return Err(ElevationError::Failed(error.to_string()));
    }
    if execute.hProcess.is_null() {
        return Err(ElevationError::Failed(
            "UAC did not return a child process handle".into(),
        ));
    }

    loop {
        if is_cancelled() {
            unsafe {
                let _ = TerminateProcess(execute.hProcess, 1);
                let _ = CloseHandle(execute.hProcess);
            }
            return Ok(ElevationLaunch::Cancelled);
        }
        let result = unsafe { WaitForSingleObject(execute.hProcess, 50) };
        if result == WAIT_OBJECT_0 {
            unsafe {
                let _ = CloseHandle(execute.hProcess);
            }
            return Ok(ElevationLaunch::Accepted);
        }
        if result == WAIT_FAILED {
            unsafe {
                let _ = CloseHandle(execute.hProcess);
            }
            return Err(ElevationError::Failed(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        if result != WAIT_TIMEOUT {
            unsafe {
                let _ = CloseHandle(execute.hProcess);
            }
            return Err(ElevationError::Failed(format!(
                "unexpected UAC wait result: {result}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::instructions_text;

    #[test]
    fn instructions_text_covers_both_platform_branches() {
        let command = "sudo /bin/diskdrift --db /s helper abc";
        assert_eq!(
            instructions_text(command, false),
            "Run this read-only helper command in another terminal:\n\n\
             sudo /bin/diskdrift --db /s helper abc\n\n\
             DiskDrift does not invoke sudo or store credentials."
        );
        assert_eq!(
            instructions_text(command, true),
            "Run this read-only helper command in another terminal:\n\n\
             sudo /bin/diskdrift --db /s helper abc\n\n\
             If a desktop authorization agent is available, \
             `pkexec /bin/diskdrift --db /s helper abc` may be used \
             instead; DiskDrift does not invoke either command."
        );
    }
}
