//! No-follow, handle-bound live-file access for duplicate verification.

use diskdrift_core::duplicates::identity::VolumeKey;
#[cfg(target_os = "macos")]
use diskdrift_core::native::NativePath;
use diskdrift_core::record::{FileId, FileIdScheme, FileIdScope, Kind};
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::Arc;

pub const SF_DATALESS: u32 = 0x4000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveStat {
    pub dev: u64,
    pub file_id: FileId,
    pub scheme: FileIdScheme,
    pub scope: FileIdScope,
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nanos: u32,
    pub btime: Option<(i64, u32)>,
    pub ctime: i64,
    pub ctime_nanos: u32,
    pub dataless: bool,
}

pub trait LiveHandle: Send {
    fn stat(&self) -> io::Result<LiveStat>;
    fn volume_key(&self) -> io::Result<Option<VolumeKey>>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

#[derive(Debug)]
pub enum OpenError {
    Dataless,
    Symlink,
    Unsupported,
    Failed(io::Error),
}

#[derive(Debug)]
pub enum DownloadError {
    NotUbiquitous,
    Failed(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DownloadProgress {
    Local,
    Pending { percent: Option<f64> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeSpace {
    pub domain: String,
    pub free: u64,
    pub capacity: u64,
}

pub trait LiveFs: Send + Sync {
    fn lstat(&self, path: &Path) -> io::Result<LiveStat>;
    fn open_local_nofollow(&self, path: &Path) -> Result<Box<dyn LiveHandle>, OpenError>;
    fn space(&self, path: &Path) -> io::Result<VolumeSpace>;
    fn start_download(&self, path: &Path) -> Result<(), DownloadError>;
    fn download_progress(&self, path: &Path) -> io::Result<DownloadProgress>;
    fn is_internal(&self, mount: &Path) -> Option<bool>;
    fn change_precise(&self) -> bool;
}

pub fn system_live_fs() -> Arc<dyn LiveFs> {
    Arc::new(SystemLiveFs)
}

struct SystemLiveFs;

impl LiveFs for SystemLiveFs {
    fn lstat(&self, path: &Path) -> io::Result<LiveStat> {
        #[cfg(unix)]
        {
            lstat(path)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "live file metadata is unavailable",
            ))
        }
    }

    fn open_local_nofollow(&self, path: &Path) -> Result<Box<dyn LiveHandle>, OpenError> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
                OpenError::Failed(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path contains NUL",
                ))
            })?;
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                let error = io::Error::last_os_error();
                return Err(if error.raw_os_error() == Some(libc::ELOOP) {
                    OpenError::Symlink
                } else {
                    OpenError::Failed(error)
                });
            }
            let file = unsafe { File::from_raw_fd(fd) };
            let stat = stat_file(&file).map_err(OpenError::Failed)?;
            if stat.dataless {
                return Err(OpenError::Dataless);
            }
            Ok(Box::new(SystemHandle { file }))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(OpenError::Unsupported)
        }
    }

    fn space(&self, path: &Path) -> io::Result<VolumeSpace> {
        let capacity = crate::volume_capacity(path)?;
        Ok(VolumeSpace {
            domain: capacity.domain.unwrap_or_else(|| "unknown".into()),
            free: capacity.available_bytes.unwrap_or(0),
            capacity: capacity.total_bytes.unwrap_or(0),
        })
    }

    fn start_download(&self, path: &Path) -> Result<(), DownloadError> {
        #[cfg(target_os = "macos")]
        {
            start_download(path)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Err(DownloadError::NotUbiquitous)
        }
    }

    fn download_progress(&self, path: &Path) -> io::Result<DownloadProgress> {
        Ok(if self.lstat(path)?.dataless {
            DownloadProgress::Pending { percent: None }
        } else {
            DownloadProgress::Local
        })
    }

    fn is_internal(&self, mount: &Path) -> Option<bool> {
        crate::disk_info(mount)
            .ok()
            .and_then(|info| info.device.internal)
    }

    fn change_precise(&self) -> bool {
        cfg!(target_os = "macos")
    }
}

/// Requests materialisation through NSFileManager. The URL is a CoreFoundation
/// file URL, toll-free bridged to NSURL; no read/open is attempted here.
#[cfg(target_os = "macos")]
fn start_download(path: &Path) -> Result<(), DownloadError> {
    use std::ffi::{c_char, c_void};

    type Id = *mut c_void;
    type Sel = *mut c_void;
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    let url = crate::macos::cf::Url::new(path, false).ok_or_else(|| {
        DownloadError::Failed(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot construct file URL",
        ))
    })?;
    let manager_class = unsafe { objc_getClass(c"NSFileManager".as_ptr()) };
    if manager_class.is_null() {
        return Err(DownloadError::Failed(io::Error::other(
            "NSFileManager is unavailable",
        )));
    }
    let send_id: unsafe extern "C" fn(Id, Sel) -> Id =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let send_bool_url: unsafe extern "C" fn(Id, Sel, Id) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let send_start: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    let manager = unsafe { send_id(manager_class, sel_registerName(c"defaultManager".as_ptr())) };
    let nsurl = url.0.0.cast_mut();
    let ubiquitous = unsafe {
        send_bool_url(
            manager,
            sel_registerName(c"isUbiquitousItemAtURL:".as_ptr()),
            nsurl,
        )
    };
    if !ubiquitous {
        return Err(DownloadError::NotUbiquitous);
    }
    let mut error: Id = std::ptr::null_mut();
    let started = unsafe {
        send_start(
            manager,
            sel_registerName(c"startDownloadingUbiquitousItemAtURL:error:".as_ptr()),
            nsurl,
            &mut error,
        )
    };
    if started {
        Ok(())
    } else {
        Err(DownloadError::Failed(io::Error::other(
            "macOS refused the cloud-file download request",
        )))
    }
}

struct SystemHandle {
    file: File,
}

impl LiveHandle for SystemHandle {
    fn stat(&self) -> io::Result<LiveStat> {
        #[cfg(unix)]
        {
            stat_file(&self.file)
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "live handle metadata is unavailable",
            ))
        }
    }

    fn volume_key(&self) -> io::Result<Option<VolumeKey>> {
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            handle_volume_key(self.file.as_raw_fd()).map(Some)
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Exact handle-bound volume identities are platform-specific.
            // Returning None is intentionally fail-closed rather than treating
            // st_dev as proof of an exact volume identity.
            Ok(None)
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_at(buf, offset)
        }
        #[cfg(not(unix))]
        {
            let _ = (offset, buf);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "positional reads unavailable",
            ))
        }
    }
}

/// Reads the volume UUID from the opened vnode. This intentionally uses the
/// descriptor, rather than resolving a path after opening it, so a rename or
/// mount change cannot turn into a different identity observation.
#[cfg(target_os = "macos")]
fn handle_volume_key(fd: std::os::fd::RawFd) -> io::Result<VolumeKey> {
    #[repr(C)]
    struct VolumeUuid {
        length: u32,
        uuid: libc::uuid_t,
    }

    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut value = VolumeUuid {
        length: 0,
        uuid: [0; 16],
    };
    if unsafe {
        libc::fgetattrlist(
            fd,
            (&mut attrs as *mut libc::attrlist).cast(),
            (&mut value as *mut VolumeUuid).cast(),
            std::mem::size_of::<VolumeUuid>(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if value.length < std::mem::size_of::<VolumeUuid>() as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "fgetattrlist returned a truncated volume UUID",
        ));
    }
    let uuid = format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-\
         {:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        value.uuid[0],
        value.uuid[1],
        value.uuid[2],
        value.uuid[3],
        value.uuid[4],
        value.uuid[5],
        value.uuid[6],
        value.uuid[7],
        value.uuid[8],
        value.uuid[9],
        value.uuid[10],
        value.uuid[11],
        value.uuid[12],
        value.uuid[13],
        value.uuid[14],
        value.uuid[15],
    );
    VolumeKey::from_descriptor("macos", "uuid", &NativePath::unix(uuid.into_bytes())).ok_or_else(
        || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "volume UUID cannot form a volume key",
            )
        },
    )
}

#[cfg(unix)]
fn lstat(path: &Path) -> io::Result<LiveStat> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::lstat(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    live_stat(stat)
}

#[cfg(unix)]
fn stat_file(file: &File) -> io::Result<LiveStat> {
    use std::os::fd::AsRawFd;
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(file.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    live_stat(stat)
}

#[cfg(unix)]
fn live_stat(stat: libc::stat) -> io::Result<LiveStat> {
    let kind = match stat.st_mode & libc::S_IFMT {
        libc::S_IFREG => Kind::File,
        libc::S_IFDIR => Kind::Dir,
        libc::S_IFLNK => Kind::Symlink,
        _ => Kind::Other,
    };
    #[cfg(target_os = "macos")]
    let (mtime, mtime_nanos, ctime, ctime_nanos, btime) = (
        stat.st_mtime,
        u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
        stat.st_ctime,
        u32::try_from(stat.st_ctime_nsec).unwrap_or(0),
        Some((
            stat.st_birthtime,
            u32::try_from(stat.st_birthtime_nsec).unwrap_or(0),
        )),
    );
    #[cfg(not(target_os = "macos"))]
    let (mtime, mtime_nanos, ctime, ctime_nanos, btime) = (
        stat.st_mtime,
        u32::try_from(stat.st_mtime_nsec).unwrap_or(0),
        stat.st_ctime,
        u32::try_from(stat.st_ctime_nsec).unwrap_or(0),
        None,
    );
    #[cfg(target_os = "macos")]
    let dev = u64::try_from(stat.st_dev).unwrap_or_default();
    #[cfg(not(target_os = "macos"))]
    let dev = stat.st_dev;
    Ok(LiveStat {
        dev,
        file_id: FileId {
            low: stat.st_ino,
            high: 0,
        },
        scheme: FileIdScheme::PosixInode64,
        scope: FileIdScope::Volume,
        kind,
        size: u64::try_from(stat.st_size).unwrap_or(0),
        mtime,
        mtime_nanos,
        btime,
        ctime,
        ctime_nanos,
        dataless: stat_is_dataless(&stat),
    })
}

#[cfg(target_os = "macos")]
fn stat_is_dataless(stat: &libc::stat) -> bool {
    stat.st_flags & SF_DATALESS != 0
}

#[cfg(all(unix, not(target_os = "macos")))]
fn stat_is_dataless(_: &libc::stat) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::{OpenError, system_live_fs};
    use diskdrift_core::record::Kind;
    use diskdrift_core::testutil::TestDir;

    #[test]
    fn lstat_reports_file_identity_and_size() {
        let temp = TestDir::new("live-lstat");
        let path = temp.file("item", 7);
        let stat = system_live_fs().lstat(&path).unwrap();
        assert_eq!(stat.kind, Kind::File);
        assert_eq!(stat.size, 7);
        assert_ne!(stat.file_id.low, 0);
    }

    #[cfg(unix)]
    #[test]
    fn open_nofollow_refuses_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TestDir::new("live-symlink");
        let target = temp.file("target", 3);
        let link = temp.path().join("link");
        symlink(target, &link).unwrap();
        assert_eq!(system_live_fs().lstat(&link).unwrap().kind, Kind::Symlink);
        assert!(matches!(
            system_live_fs().open_local_nofollow(&link),
            Err(OpenError::Symlink)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn handle_stat_matches_lstat_for_regular_file() {
        let temp = TestDir::new("live-handle-stat");
        let path = temp.file("item", 7);
        let fs = system_live_fs();
        let expected = fs.lstat(&path).unwrap();
        let handle = fs.open_local_nofollow(&path).unwrap();
        assert_eq!(handle.stat().unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn read_at_reads_exact_ranges() {
        let temp = TestDir::new("live-read-at");
        let path = temp.file("item", 0);
        std::fs::write(&path, b"abcdefgh").unwrap();
        let handle = system_live_fs().open_local_nofollow(&path).unwrap();
        let mut bytes = [0; 3];
        assert_eq!(handle.read_at(2, &mut bytes).unwrap(), 3);
        assert_eq!(&bytes, b"cde");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn handle_volume_key_is_exact_and_tagged() {
        use diskdrift_core::duplicates::identity::VolumeKey;
        use diskdrift_core::native::NativePath;
        use std::path::Path;

        let temp = TestDir::new("live-volume-key");
        let path = temp.file("item", 1);
        let handle = system_live_fs().open_local_nofollow(&path).unwrap();
        let observed = handle.volume_key().unwrap().unwrap();
        let uuid = crate::volume_capacity(Path::new(&path))
            .unwrap()
            .volume_uuid
            .unwrap();
        let expected =
            VolumeKey::from_descriptor("macos", "uuid", &NativePath::unix(uuid.into_bytes()))
                .unwrap();
        assert_eq!(observed, expected);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn start_download_on_local_file_is_not_ubiquitous() {
        let temp = TestDir::new("live-download-local");
        let path = temp.file("item", 1);
        assert!(matches!(
            system_live_fs().start_download(&path),
            Err(super::DownloadError::NotUbiquitous)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn space_uses_strict_available_capacity() {
        let temp = TestDir::new("live-space");
        let space = system_live_fs().space(temp.path()).unwrap();
        assert!(space.free <= space.capacity);
        assert!(!space.domain.is_empty());
    }
}
