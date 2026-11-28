use base64::Engine;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::Command;
#[cfg(target_os = "macos")]
use std::process::Stdio;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevealKind {
    File,
    Folder,
}

#[derive(Debug, thiserror::Error)]
pub enum DesktopError {
    #[error("not supported on this system")]
    Unsupported,
    #[error("{0}")]
    Unavailable(String),
    #[error("could not start {0}")]
    Launch(String),
}

pub trait Desktop: Send + Sync {
    fn copy_text(&self, text: &str) -> Result<(), DesktopError>;
    fn reveal(&self, path: &Path, kind: RevealKind) -> Result<(), DesktopError>;
}

pub struct SystemDesktop;

impl Desktop for SystemDesktop {
    fn copy_text(&self, text: &str) -> Result<(), DesktopError> {
        let mut child = copy_command()?
            .spawn()
            .map_err(|error| DesktopError::Unavailable(error.to_string()))?;
        let stdin = child.stdin.take().ok_or_else(|| {
            DesktopError::Unavailable("the clipboard could not be written".into())
        })?;
        write_stdin_or_reap(stdin, text.as_bytes(), || {
            let _ = child.wait();
        })
        .map_err(|error| DesktopError::Unavailable(error.to_string()))?;

        let status = child
            .wait()
            .map_err(|error| DesktopError::Unavailable(error.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(DesktopError::Unavailable(format!(
                "the clipboard could not be written (pbcopy exit {})",
                exit_status(status)
            )))
        }
    }

    fn reveal(&self, path: &Path, kind: RevealKind) -> Result<(), DesktopError> {
        let status = reveal_command(path, kind)?
            .status()
            .map_err(|error| DesktopError::Launch(error.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(DesktopError::Launch(format!(
                "open exit {}",
                exit_status(status)
            )))
        }
    }
}

fn write_stdin_or_reap(
    mut stdin: impl Write,
    text: &[u8],
    reap: impl FnOnce(),
) -> std::io::Result<()> {
    match stdin.write_all(text) {
        Ok(()) => Ok(()),
        Err(error) => {
            drop(stdin);
            reap();
            Err(error)
        }
    }
}

#[cfg(target_os = "macos")]
pub fn copy_command() -> Result<Command, DesktopError> {
    let mut command = Command::new("/usr/bin/pbcopy");
    command.env("LC_CTYPE", "UTF-8").stdin(Stdio::piped());
    Ok(command)
}

#[cfg(not(target_os = "macos"))]
pub fn copy_command() -> Result<Command, DesktopError> {
    Err(DesktopError::Unsupported)
}

#[cfg(target_os = "macos")]
pub fn reveal_command(path: &Path, kind: RevealKind) -> Result<Command, DesktopError> {
    if !path.is_absolute() {
        return Err(DesktopError::Launch("a relative path".into()));
    }

    let mut command = Command::new("/usr/bin/open");
    if kind == RevealKind::File {
        command.arg("-R");
    }
    command.arg(path.as_os_str());
    Ok(command)
}

#[cfg(not(target_os = "macos"))]
pub fn reveal_command(_path: &Path, _kind: RevealKind) -> Result<Command, DesktopError> {
    Err(DesktopError::Unsupported)
}

pub fn osc52_sequence(text: &str) -> String {
    format!(
        "\x1b]52;c;{}\x07",
        base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
    )
}

pub fn is_ssh_session(var: impl Fn(&str) -> Option<OsString>) -> bool {
    var("SSH_CONNECTION").is_some_and(|value| !value.is_empty())
        || var("SSH_TTY").is_some_and(|value| !value.is_empty())
}

fn exit_status(status: std::process::ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| status.to_string(), |code| code.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    use std::ffi::OsStr;
    use std::ffi::OsString;
    use std::path::Path;

    #[cfg(target_os = "macos")]
    #[test]
    fn reveals_a_file_with_finder_selection() {
        let path = Path::new("/Users/space folder/report.txt");
        let command = reveal_command(path, RevealKind::File).unwrap();

        assert_eq!(command.get_program(), OsStr::new("/usr/bin/open"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("-R"), path.as_os_str()]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reveals_a_folder_without_finder_selection() {
        let path = Path::new("/Users/space folder");
        let command = reveal_command(path, RevealKind::Folder).unwrap();

        assert_eq!(command.get_program(), OsStr::new("/usr/bin/open"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![path.as_os_str()]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rejects_a_relative_path_for_reveal() {
        let error = reveal_command(Path::new("relative/file"), RevealKind::File).unwrap_err();

        assert!(matches!(error, DesktopError::Launch(message) if message == "a relative path"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn builds_a_utf8_clipboard_command() {
        let command = copy_command().unwrap();

        assert_eq!(command.get_program(), OsStr::new("/usr/bin/pbcopy"));
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == OsStr::new("LC_CTYPE"))
                .map(|(_, value)| value),
            Some(Some(OsStr::new("UTF-8")))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clipboard_command_pipes_stdin() {
        let mut child = copy_command().unwrap().spawn().unwrap();

        assert!(child.stdin.is_some());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn copy_command_is_unsupported_off_macos() {
        assert!(matches!(copy_command(), Err(DesktopError::Unsupported)));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn reveal_command_is_unsupported_off_macos() {
        assert!(matches!(
            reveal_command(
                Path::new("/Users/space folder/report.txt"),
                RevealKind::File
            ),
            Err(DesktopError::Unsupported)
        ));
    }

    #[test]
    fn reaps_after_stdin_write_failure() {
        struct FailingWriter;

        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed stdin",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut reaped = false;
        let error = write_stdin_or_reap(FailingWriter, b"text", || reaped = true).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(reaped);
    }

    #[test]
    fn encodes_osc52_text_as_utf8_base64() {
        assert_eq!(
            osc52_sequence("/Users/żółw"),
            "\x1b]52;c;L1VzZXJzL8W8w7PFgnc=\x07"
        );
    }

    #[test]
    fn detects_only_nonempty_ssh_session_variables() {
        assert!(is_ssh_session(|name| {
            (name == "SSH_CONNECTION").then(|| OsString::from("127.0.0.1 1 127.0.0.1 2"))
        }));
        assert!(is_ssh_session(|name| {
            (name == "SSH_TTY").then(|| OsString::from("/dev/ttys001"))
        }));
        assert!(!is_ssh_session(|name| {
            (name == "SSH_CONNECTION").then(OsString::new)
        }));
        assert!(!is_ssh_session(|_| None));
    }
}
