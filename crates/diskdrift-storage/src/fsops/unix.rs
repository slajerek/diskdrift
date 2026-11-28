use std::ffi::{CStr, CString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub struct Lock {
    file: File,
}

impl Lock {
    pub fn write_owner(&mut self, owner: &str) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.write_all(owner.as_bytes())
    }
}

pub fn open_read_shared(path: &Path) -> io::Result<File> {
    File::open(path)
}

pub fn open_read_control(path: &Path) -> io::Result<File> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control file is a symlink",
            ));
        }
        Err(error) => return Err(error),
    };
    ensure_regular(&file)?;
    Ok(file)
}

pub fn open_directory_nofollow(path: &Path) -> io::Result<File> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata directory is a symlink",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata directory is not a directory",
            ));
        }
        Err(error) => return Err(error),
    };
    if !file.metadata()?.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "metadata directory is not a directory",
        ));
    }
    Ok(file)
}

pub fn open_read_regular_nofollow_at(directory: &File, path: &Path) -> io::Result<File> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing child name"))?;
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ELOOP) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "metadata file is a symlink",
            ));
        }
        return Err(error);
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if let Err(error) = ensure_regular(&file) {
        drop(file);
        return Err(error);
    }
    Ok(file)
}

pub fn open_append_regular_nofollow_at(directory: &File, path: &Path) -> io::Result<File> {
    open_write_regular_nofollow_at(directory, path, libc::O_APPEND)
}

pub fn open_truncate_regular_nofollow_at(directory: &File, path: &Path) -> io::Result<File> {
    open_write_regular_nofollow_at(directory, path, libc::O_TRUNC)
}

fn open_write_regular_nofollow_at(
    directory: &File,
    path: &Path,
    mode: libc::c_int,
) -> io::Result<File> {
    let name = child_name(path)?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW | mode,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if let Err(error) = ensure_regular(&file) {
        drop(file);
        return Err(error);
    }
    Ok(file)
}

pub fn remove_regular_nofollow_at(directory: &File, path: &Path) -> io::Result<bool> {
    let name = child_name(path)?;
    let mut metadata = unsafe { std::mem::zeroed::<libc::stat>() };
    let stat = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            &mut metadata,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if stat != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error)
        };
    }
    if (metadata.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Ok(false);
    }
    let removed = unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) };
    if removed == 0 {
        Ok(true)
    } else {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error)
        }
    }
}

fn ensure_regular(file: &File) -> io::Result<()> {
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "metadata entry is not a regular file",
        ));
    }
    Ok(())
}

pub fn write_atomic_nofollow(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let directory = open_directory_nofollow(parent)?;
    let destination = child_name(path)?;
    let temporary_path = path.with_extension("json.tmp");
    let temporary = child_name(&temporary_path)?;

    let result = (|| -> io::Result<()> {
        match open_read_regular_nofollow_at(&directory, path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                temporary.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o666,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        ensure_regular(&file)?;
        file.write_all(bytes)?;
        file.sync_all()?;

        Ok(())
    })();
    if let Err(error) = result {
        let mut metadata = unsafe { std::mem::zeroed::<libc::stat>() };
        let is_symlink = unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                temporary.as_ptr(),
                &mut metadata,
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0
                && (metadata.st_mode & libc::S_IFMT) == libc::S_IFLNK
        };
        if !is_symlink {
            let _ = unsafe { libc::unlinkat(directory.as_raw_fd(), temporary.as_ptr(), 0) };
        }
        return Err(error);
    }

    #[cfg(any(test, feature = "test-seams"))]
    if super::replacement_is_forced_unsupported(path) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic replacement is unavailable",
        ));
    }

    let renamed = unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            directory.as_raw_fd(),
            destination.as_ptr(),
        )
    };
    if renamed != 0 {
        return Err(io::Error::last_os_error());
    }
    directory.sync_all()
}

fn child_name(path: &Path) -> io::Result<CString> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing child name"))?;
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    file.read_exact_at(buf, offset)
}

fn lock_file(file: File) -> io::Result<Option<Lock>> {
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(Some(Lock { file }));
    }
    let error = io::Error::last_os_error();
    if matches!(error.raw_os_error(), Some(code) if code == libc::EACCES || code == libc::EAGAIN) {
        Ok(None)
    } else {
        Err(error)
    }
}

pub fn try_lock_exclusive(path: &Path) -> io::Result<Option<Lock>> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lock file is a symlink",
            ));
        }
        Err(error) => return Err(error),
    };
    ensure_regular(&file)?;
    lock_file(file)
}

pub fn probe_lock(path: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lock file is a symlink",
            ));
        }
        Err(error) => return Err(error),
    };
    ensure_regular(&file)?;
    Ok(lock_file(file)?.is_none())
}

pub fn flush_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

pub fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub fn sync_parent(path: &Path) -> io::Result<()> {
    sync_dir(path.parent().unwrap_or(Path::new("/")))
}

pub fn replace_atomic(temporary: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(temporary, destination)
}

pub fn replace_atomic_at(directory: &File, temporary: &Path, destination: &Path) -> io::Result<()> {
    let temporary = CString::new(temporary.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "temporary contains NUL"))?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "destination contains NUL"))?;
    let result = unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            directory.as_raw_fd(),
            destination.as_ptr(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(first), Ok(second)) => first.dev() == second.dev() && first.ino() == second.ino(),
        _ => false,
    }
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

pub fn cleanup_owned_files(path: &Path) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let directory = unsafe { libc::fdopendir(fd) };
    if directory.is_null() {
        let error = io::Error::last_os_error();
        unsafe {
            libc::close(fd);
        }
        return Err(error);
    }

    let directory_fd = unsafe { libc::dirfd(directory) };
    let mut removed = false;
    let result = (|| -> io::Result<()> {
        loop {
            set_errno(0);
            let entry = unsafe { libc::readdir(directory) };
            if entry.is_null() {
                let error = errno();
                if error != 0 {
                    return Err(io::Error::from_raw_os_error(error));
                }
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }

            let mut metadata = unsafe { std::mem::zeroed::<libc::stat>() };
            let stat = unsafe {
                libc::fstatat(
                    directory_fd,
                    name.as_ptr(),
                    &mut metadata,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if stat != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::NotFound {
                    continue;
                }
                return Err(error);
            }
            let regular = (metadata.st_mode & libc::S_IFMT) == libc::S_IFREG;
            if regular && metadata.st_uid == unsafe { libc::geteuid() } {
                let unlinked = unsafe { libc::unlinkat(directory_fd, name.as_ptr(), 0) };
                if unlinked != 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::NotFound {
                        continue;
                    }
                    return Err(error);
                }
                removed = true;
            }
        }
        if removed {
            let synced = unsafe { libc::fsync(directory_fd) };
            if synced != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    })();
    let closed = unsafe { libc::closedir(directory) };
    result.and_then(|()| {
        if closed != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })?;
    Ok(removed)
}

#[cfg(target_os = "macos")]
fn errno_location() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
fn errno_location() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}

fn set_errno(value: libc::c_int) {
    unsafe {
        *errno_location() = value;
    }
}

fn errno() -> libc::c_int {
    unsafe { *errno_location() }
}

pub fn allocated_size(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.blocks() * 512)
        .unwrap_or(0)
}
