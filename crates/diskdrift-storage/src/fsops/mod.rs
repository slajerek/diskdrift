//! Small, platform-specific filesystem operations used by the store.
//!
//! The store deliberately keeps this boundary narrow.  In particular, a read-only
//! probe never creates a DiskDrift-owned file; only the writer lock path may do so.
//! Windows publication is atomic only when the native replacement API succeeds.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(crate) use platform::Lock;

pub(crate) fn open_read_shared(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    platform::open_read_shared(path)
}

pub(crate) fn open_read_control(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    platform::open_read_control(path)
}

pub(crate) fn read_control_file(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut file = open_read_control(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn open_directory_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    platform::open_directory_nofollow(path)
}

pub(crate) fn open_read_regular_nofollow_at(
    directory: &std::fs::File,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    platform::open_read_regular_nofollow_at(directory, path)
}

pub(crate) fn open_append_regular_nofollow_at(
    directory: &std::fs::File,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    platform::open_append_regular_nofollow_at(directory, path)
}

pub(crate) fn open_truncate_regular_nofollow_at(
    directory: &std::fs::File,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    platform::open_truncate_regular_nofollow_at(directory, path)
}

pub(crate) fn append_all(
    file: &mut std::fs::File,
    path: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;

    let _ = path;
    #[cfg(feature = "test-seams")]
    if let Some(prefix) = append_failure_prefix(path, bytes.len()) {
        file.write_all(&bytes[..prefix])?;
        return Err(std::io::Error::from(std::io::ErrorKind::StorageFull));
    }
    file.write_all(bytes)
}

pub(crate) fn remove_regular_nofollow_at(
    directory: &std::fs::File,
    path: &std::path::Path,
) -> std::io::Result<bool> {
    platform::remove_regular_nofollow_at(directory, path)
}

pub(crate) fn write_atomic_nofollow(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    failure_step()?;
    platform::write_atomic_nofollow(path, bytes)
}

pub(crate) fn read_exact_at(
    file: &std::fs::File,
    buf: &mut [u8],
    offset: u64,
) -> std::io::Result<()> {
    platform::read_exact_at(file, buf, offset)
}

/// Tries to take the writer lock, creating its file when it does not exist.
pub(crate) fn try_lock_exclusive(path: &std::path::Path) -> std::io::Result<Option<Lock>> {
    platform::try_lock_exclusive(path)
}

/// Checks an existing lock without creating, removing, or repairing it.
pub(crate) fn probe_lock(path: &std::path::Path) -> std::io::Result<bool> {
    platform::probe_lock(path)
}

pub(crate) fn flush_file(file: &std::fs::File) -> std::io::Result<()> {
    failure_step()?;
    platform::flush_file(file)
}

/// Flushes a directory where the host provides a directory durability primitive.
pub(crate) fn sync_dir(path: &std::path::Path) -> std::io::Result<()> {
    failure_step()?;
    platform::sync_dir(path)
}

/// Flushes the parent directory of `path` where the host provides that primitive.
pub(crate) fn sync_parent(path: &std::path::Path) -> std::io::Result<()> {
    failure_step()?;
    platform::sync_parent(path)
}

/// Replaces `destination` with `temporary` using a native atomic operation.
/// There is intentionally no copy/delete fallback.
pub(crate) fn replace_atomic(
    temporary: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    failure_step()?;
    #[cfg(any(test, feature = "test-seams"))]
    if replacement_is_forced_unsupported(destination) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic replacement is unavailable",
        ));
    }
    platform::replace_atomic(temporary, destination)
}

/// Atomically replaces a child within an already-validated directory handle.
pub(crate) fn replace_atomic_at(
    directory: &std::fs::File,
    temporary: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    failure_step()?;
    #[cfg(any(test, feature = "test-seams"))]
    if replacement_is_forced_unsupported(destination) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic replacement is unavailable",
        ));
    }
    platform::replace_atomic_at(directory, temporary, destination)
}

pub(crate) fn sync_directory(directory: &std::fs::File) -> std::io::Result<()> {
    failure_step()?;
    directory.sync_all()
}

#[cfg(test)]
pub(crate) fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    platform::same_file(a, b)
}

pub(crate) fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    failure_step()?;
    platform::create_private_dir(path)
}

pub(crate) fn cleanup_owned_files(path: &std::path::Path) -> std::io::Result<bool> {
    failure_step()?;
    platform::cleanup_owned_files(path)
}

#[cfg(any(test, feature = "test-seams"))]
pub(crate) fn failure_step() -> std::io::Result<()> {
    FAILURE_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.done += 1;
        if state.after == Some(state.done) {
            return Err(std::io::Error::other(format!(
                "injected fsops failure at operation {}",
                state.done
            )));
        }
        Ok(())
    })
}

#[cfg(not(any(test, feature = "test-seams")))]
pub(crate) fn failure_step() -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn allocated_size(path: &std::path::Path) -> u64 {
    platform::allocated_size(path)
}

/// Test-only seam for a filesystem that cannot provide atomic replacement.
/// The returned guard restores the previous setting when dropped.
#[doc(hidden)]
#[cfg(any(test, feature = "test-seams"))]
pub(crate) fn force_unsupported_replacement_for(
    destination: &std::path::Path,
) -> ReplacementSupportGuard {
    force_unsupported_replacement(destination, usize::MAX)
}

#[cfg(feature = "test-seams")]
pub(crate) fn fail_append_after_bytes_for(
    destination: &std::path::Path,
    bytes: usize,
) -> AppendFailureGuard {
    let previous = APPEND_FAILURE.with(|failure| {
        failure.replace(Some(AppendFailure {
            destination: destination.to_path_buf(),
            bytes,
        }))
    });
    AppendFailureGuard { previous }
}

/// Test-only seam that fails one matching replacement, then allows recovery to
/// publish its failure metadata through the same boundary.
#[doc(hidden)]
#[cfg(feature = "test-seams")]
pub(crate) fn force_unsupported_replacement_once_for(
    destination: &std::path::Path,
) -> ReplacementSupportGuard {
    force_unsupported_replacement(destination, 1)
}

#[cfg(any(test, feature = "test-seams"))]
fn force_unsupported_replacement(
    destination: &std::path::Path,
    remaining: usize,
) -> ReplacementSupportGuard {
    let previous = FORCE_UNSUPPORTED_REPLACEMENT.with(|path| {
        path.replace(Some(ReplacementFailure {
            destination: destination.to_path_buf(),
            remaining,
        }))
    });
    ReplacementSupportGuard { previous }
}

/// Test-only seam for failing one deterministic filesystem boundary.
#[doc(hidden)]
#[cfg(any(test, feature = "test-seams"))]
pub(crate) fn fail_after(step: usize) -> FailureGuard {
    let previous = FAILURE_STATE.with(|state| {
        state.replace(FailureState {
            after: Some(step),
            done: 0,
        })
    });
    FailureGuard { previous }
}

#[cfg(any(test, feature = "test-seams"))]
#[derive(Clone, Copy)]
struct FailureState {
    after: Option<usize>,
    done: usize,
}

#[cfg(any(test, feature = "test-seams"))]
pub(crate) struct FailureGuard {
    previous: FailureState,
}

#[cfg(any(test, feature = "test-seams"))]
impl Drop for FailureGuard {
    fn drop(&mut self) {
        FAILURE_STATE.with(|state| {
            state.replace(self.previous);
        });
    }
}

#[doc(hidden)]
#[cfg(any(test, feature = "test-seams"))]
pub(crate) struct ReplacementSupportGuard {
    previous: Option<ReplacementFailure>,
}

#[cfg(feature = "test-seams")]
pub(crate) struct AppendFailureGuard {
    previous: Option<AppendFailure>,
}

#[cfg(feature = "test-seams")]
struct AppendFailure {
    destination: std::path::PathBuf,
    bytes: usize,
}

#[cfg(feature = "test-seams")]
impl Drop for AppendFailureGuard {
    fn drop(&mut self) {
        APPEND_FAILURE.with(|failure| {
            let _ = failure.replace(self.previous.take());
        });
    }
}

#[cfg(any(test, feature = "test-seams"))]
struct ReplacementFailure {
    destination: std::path::PathBuf,
    remaining: usize,
}

#[cfg(any(test, feature = "test-seams"))]
impl Drop for ReplacementSupportGuard {
    fn drop(&mut self) {
        FORCE_UNSUPPORTED_REPLACEMENT.with(|path| {
            let _ = path.replace(self.previous.take());
        });
    }
}

thread_local! {
    #[cfg(any(test, feature = "test-seams"))]
    static FORCE_UNSUPPORTED_REPLACEMENT: std::cell::RefCell<Option<ReplacementFailure>> = const { std::cell::RefCell::new(None) };
    #[cfg(feature = "test-seams")]
    static APPEND_FAILURE: std::cell::RefCell<Option<AppendFailure>> = const { std::cell::RefCell::new(None) };
    #[cfg(any(test, feature = "test-seams"))]
    static FAILURE_STATE: std::cell::RefCell<FailureState> = const { std::cell::RefCell::new(FailureState { after: None, done: 0 }) };
}

#[cfg(feature = "test-seams")]
fn append_failure_prefix(path: &std::path::Path, len: usize) -> Option<usize> {
    APPEND_FAILURE.with(|failure| {
        let mut failure = failure.borrow_mut();
        let configured = failure.as_ref()?;
        if configured.destination != path {
            return None;
        }
        let prefix = configured.bytes.clamp(1, len);
        *failure = None;
        Some(prefix)
    })
}

#[cfg(any(test, feature = "test-seams"))]
fn replacement_is_forced_unsupported(destination: &std::path::Path) -> bool {
    FORCE_UNSUPPORTED_REPLACEMENT.with(|path| {
        let mut path = path.borrow_mut();
        let Some(forced) = path.as_mut() else {
            return false;
        };
        if forced.destination.file_name() != destination.file_name() || forced.remaining == 0 {
            return false;
        }
        forced.remaining -= 1;
        true
    })
}

#[cfg(test)]
mod tests;
