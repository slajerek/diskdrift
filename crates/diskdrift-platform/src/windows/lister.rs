//! Wide Win32 directory enumeration and no-follow metadata reads.

use diskdrift_core::native::NativeName;
use diskdrift_core::record::{
    EntryFields, FileId, FileIdScheme, FileIdScope, Kind, TimestampResolution,
};
use diskdrift_core::walk::{DirLister, RawEntry};
use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileBasicInfo,
    FileIdInfo, FileStandardInfo, FindClose, FindFirstFileW, FindNextFileW,
    GetFileInformationByHandle, GetFileInformationByHandleEx, OPEN_EXISTING, WIN32_FIND_DATAW,
};

const ERROR_NO_MORE_FILES: u32 = 18;
const FILETIME_UNIX_EPOCH: i128 = 116_444_736_000_000_000;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            // SAFETY: the handle is owned by this guard and is closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            // SAFETY: the handle is owned by this guard and is closed exactly once.
            unsafe { FindClose(self.0) };
        }
    }
}

/// Win32 lister using raw UTF-16 names and `OPEN_REPARSE_POINT` metadata handles.
#[derive(Debug, Clone, Copy)]
pub struct WideLister;

impl WideLister {
    fn inspect(path: &Path) -> io::Result<RawEntry> {
        let path_wide = wide_path(path);
        // OPEN_REPARSE_POINT makes the final component itself observable instead
        // of following a symlink/junction into a different tree.
        let handle = unsafe {
            CreateFileW(
                path_wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        let _handle = OwnedHandle(handle);
        let basic = query::<FILE_BASIC_INFO>(handle, FileBasicInfo)?;
        let standard = query::<FILE_STANDARD_INFO>(handle, FileStandardInfo)?;
        let id = query::<FILE_ID_INFO>(handle, FileIdInfo).ok();
        let attrs = basic.FileAttributes;
        let reparse = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        let kind = if reparse {
            Kind::Symlink
        } else if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            Kind::Dir
        } else {
            Kind::File
        };
        let mtime_value = filetime_i64_to_unix(basic.LastWriteTime);
        let btime_value = filetime_i64_to_unix(basic.CreationTime);
        let (mtime, mtime_nanos) = mtime_value.unwrap_or((0, 0));
        let (btime, btime_nanos) = btime_value.unwrap_or((0, 0));
        let mut available = EntryFields::KIND
            .union(EntryFields::LINK_COUNT)
            .union(timestamp_fields(mtime_value, btime_value));
        if standard.EndOfFile >= 0 {
            available = available.union(EntryFields::LOGICAL_SIZE);
        }
        if standard.AllocationSize >= 0 {
            available = available.union(EntryFields::ALLOCATED_SIZE);
        }
        let file_id = id
            .map(|id| file_id_from_bytes(id.FileId.Identifier))
            .unwrap_or(FileId::ZERO);
        // Mount discovery uses GetVolumeInformationW's 32-bit serial. Keep the
        // walker's device key in that same namespace; FILE_ID_INFO's 64-bit
        // volume serial is not interchangeable with it. The FILE_ID_INFO file
        // ID remains the volume-scoped file identity.
        let dev = volume_serial(handle)?;
        if file_id != FileId::ZERO {
            available = available.union(EntryFields::FILE_ID);
        }
        let name = NativeName::windows(path_wide[..path_wide.len().saturating_sub(1)].to_vec());
        Ok(RawEntry {
            name,
            kind,
            size: if kind == Kind::Dir {
                0
            } else {
                standard.EndOfFile.max(0) as u64
            },
            alloc: standard.AllocationSize.max(0) as u64,
            mtime,
            mtime_nanos,
            btime,
            btime_nanos,
            ino: file_id.low,
            file_id,
            available,
            nlink: standard.NumberOfLinks,
            dev,
            timestamp_resolution: TimestampResolution::Nanoseconds,
            file_id_scheme: if file_id == FileId::ZERO {
                FileIdScheme::Unavailable
            } else {
                FileIdScheme::WindowsFileId128
            },
            file_id_scope: FileIdScope::Volume,
            is_mount_point: false,
            is_trigger: false,
            error: None,
        })
    }

    fn raw_from_error(
        name: Vec<u16>,
        data: &WIN32_FIND_DATAW,
        error: &io::Error,
        parent_dev: Option<u64>,
    ) -> RawEntry {
        let attrs = data.dwFileAttributes;
        let kind = if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            Kind::Symlink
        } else if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            Kind::Dir
        } else {
            Kind::File
        };
        RawEntry {
            name: NativeName::windows(name),
            kind,
            dev: parent_dev.unwrap_or(0),
            error: Some(error.raw_os_error().unwrap_or(5)),
            ..RawEntry::default()
        }
    }
}

impl DirLister for WideLister {
    fn name(&self) -> &'static str {
        "FindFirstFileExW"
    }

    fn stat(&self, path: &Path) -> io::Result<RawEntry> {
        Self::inspect(path)
    }

    fn list(&self, dir: &Path, out: &mut Vec<RawEntry>) -> io::Result<()> {
        // Some protected children (notably under `$Recycle.Bin`) expose basic
        // metadata but report a zero legacy volume serial. That is not a
        // usable volume identity; retain the containing directory's device so
        // the entry remains attributable without inventing a volume table row.
        let parent_dev = Self::inspect(dir)
            .ok()
            .map(|entry| entry.dev)
            .filter(|&dev| dev != 0);
        let mut pattern = wide_path(dir);
        let terminator = pattern.pop();
        debug_assert_eq!(terminator, Some(0));
        if !pattern.ends_with(&[b'\\' as u16]) {
            pattern.push(b'\\' as u16);
        }
        pattern.push(b'*' as u16);
        pattern.push(0);
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        let _handle = FindHandle(handle);
        loop {
            let name = find_name(&data);
            if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] {
                let child = dir.join(OsString::from_wide(&name));
                match Self::inspect(&child) {
                    Ok(mut entry) => {
                        if entry.dev == 0
                            && let Some(dev) = parent_dev
                        {
                            entry.dev = dev;
                        }
                        // Keep the directory enumeration's exact leaf spelling;
                        // metadata APIs return the complete path, not the leaf.
                        entry.name = NativeName::windows(name);
                        out.push(entry);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => out.push(Self::raw_from_error(name, &data, &error, parent_dev)),
                }
            }
            let next = unsafe { FindNextFileW(handle, &mut data) };
            if next == 0 {
                let error = unsafe { GetLastError() };
                if error != ERROR_NO_MORE_FILES {
                    return Err(io::Error::from_raw_os_error(error as i32));
                }
                break;
            }
        }
        Ok(())
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn find_name(data: &WIN32_FIND_DATAW) -> Vec<u16> {
    let len = data
        .cFileName
        .iter()
        .position(|&u| u == 0)
        .unwrap_or(data.cFileName.len());
    data.cFileName[..len].to_vec()
}

fn query<T: Copy + Default>(handle: HANDLE, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut value = T::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            class,
            &mut value as *mut T as *mut std::ffi::c_void,
            std::mem::size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(value)
    }
}

fn volume_serial(handle: HANDLE) -> io::Result<u64> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(u64::from(info.dwVolumeSerialNumber))
    }
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}

pub fn file_id_from_bytes(bytes: [u8; 16]) -> FileId {
    FileId::from_le_bytes(bytes)
}

pub fn filetime_to_unix_nanos(ticks: u64) -> Option<(i64, u32)> {
    if ticks == 0 {
        return None;
    }
    let nanos = (ticks as i128 - FILETIME_UNIX_EPOCH) * 100;
    let seconds = nanos.div_euclid(1_000_000_000);
    let subsecond = nanos.rem_euclid(1_000_000_000);
    Some((i64::try_from(seconds).ok()?, u32::try_from(subsecond).ok()?))
}

fn filetime_i64_to_unix(value: i64) -> Option<(i64, u32)> {
    (value > 0)
        .then(|| filetime_to_unix_nanos(value as u64))
        .flatten()
}

fn timestamp_fields(mtime: Option<(i64, u32)>, btime: Option<(i64, u32)>) -> EntryFields {
    let mut fields = EntryFields::empty();
    if mtime.is_some() {
        fields = fields
            .union(EntryFields::MTIME)
            .union(EntryFields::MTIME_NANOS);
    }
    if btime.is_some() {
        fields = fields
            .union(EntryFields::BIRTH_TIME)
            .union(EntryFields::BIRTH_TIME_NANOS);
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn windows_lister_diagnostic() {
        let Some(root) = std::env::var_os("DISKDRIFT_WINDOWS_FIXTURE") else {
            eprintln!("windows lister diagnostic skipped: DISKDRIFT_WINDOWS_FIXTURE is unset");
            return;
        };
        let root = PathBuf::from(root);

        let mut pattern = wide_path(&root);
        if !pattern[..pattern.len().saturating_sub(1)].ends_with(&[b'\\' as u16]) {
            pattern.insert(pattern.len() - 1, b'\\' as u16);
        }
        pattern.insert(pattern.len() - 1, b'*' as u16);
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
        assert_ne!(
            handle,
            INVALID_HANDLE_VALUE,
            "direct FindFirstFileW failed: {}",
            last_error()
        );
        let _handle = FindHandle(handle);
        loop {
            let raw_name = find_name(&data);
            eprintln!("direct FindFirstFileW cFileName={raw_name:?}");
            let path = root.join(OsString::from_wide(&raw_name));
            match WideLister::inspect(&path) {
                Ok(entry) => eprintln!(
                    "WideLister::inspect cFileName={raw_name:?} name={:?} dev={}",
                    entry.name, entry.dev
                ),
                Err(error) => eprintln!(
                    "WideLister::inspect cFileName={raw_name:?} error_kind={:?} raw_os_error={:?}",
                    error.kind(),
                    error.raw_os_error()
                ),
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                let error = unsafe { GetLastError() };
                assert_eq!(
                    error, ERROR_NO_MORE_FILES,
                    "direct FindNextFileW failed: {error}"
                );
                break;
            }
        }

        let mut listed = Vec::new();
        WideLister
            .list(&root, &mut listed)
            .expect("WideLister::list fixture");
        for entry in listed {
            eprintln!("WideLister::list name={:?} dev={}", entry.name, entry.dev);
        }

        for path in [&root, &root.join("regular.txt")] {
            let path_wide = wide_path(path);
            let handle = unsafe {
                CreateFileW(
                    path_wide.as_ptr(),
                    FILE_READ_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    std::ptr::null_mut(),
                )
            };
            assert_ne!(
                handle,
                INVALID_HANDLE_VALUE,
                "open {}: {}",
                path.display(),
                last_error()
            );
            let _handle = OwnedHandle(handle);
            let file_id = query::<FILE_ID_INFO>(handle, FileIdInfo).expect("FILE_ID_INFO");
            let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
            assert_ne!(
                unsafe { GetFileInformationByHandle(handle, &mut legacy) },
                0,
                "BY_HANDLE_FILE_INFORMATION {}: {}",
                path.display(),
                last_error()
            );
            eprintln!(
                "volume serial path={} FILE_ID_INFO.VolumeSerialNumber={} BY_HANDLE_FILE_INFORMATION.dwVolumeSerialNumber={}",
                path.display(),
                file_id.VolumeSerialNumber,
                legacy.dwVolumeSerialNumber
            );
        }

        eprintln!(
            "statfs_path root={} dev={}",
            root.display(),
            crate::statfs_path(&root).expect("statfs fixture root").dev
        );
        for mount in crate::mounts().expect("mounted volumes").mounts {
            eprintln!(
                "mount path={} dev={}",
                mount.mount_point.display(),
                mount.dev
            );
        }
    }

    #[test]
    fn filetime_uses_euclidean_pre_epoch_units() {
        assert_eq!(
            filetime_to_unix_nanos(116444735999999999),
            Some((-1, 999_999_900))
        );
    }

    #[test]
    fn missing_filetimes_do_not_claim_timestamp_fields() {
        assert!(!timestamp_fields(None, None).contains(EntryFields::MTIME));
        assert!(!timestamp_fields(None, None).contains(EntryFields::BIRTH_TIME));
        assert!(timestamp_fields(Some((1, 0)), None).contains(EntryFields::MTIME));
        assert!(timestamp_fields(None, Some((1, 0))).contains(EntryFields::BIRTH_TIME));
    }

    #[test]
    fn error_entries_preserve_find_data_kind_and_known_parent_device() {
        let directory = WIN32_FIND_DATAW {
            dwFileAttributes: FILE_ATTRIBUTE_DIRECTORY,
            ..Default::default()
        };
        let file = WIN32_FIND_DATAW::default();

        let error = io::Error::from_raw_os_error(5);
        let directory = WideLister::raw_from_error(
            vec![b'd' as u16, b'i' as u16, b'r' as u16],
            &directory,
            &error,
            Some(42),
        );
        let file = WideLister::raw_from_error(
            vec![b'f' as u16, b'i' as u16, b'l' as u16, b'e' as u16],
            &file,
            &error,
            None,
        );

        assert_eq!(directory.kind, Kind::Dir);
        assert_eq!(directory.dev, 42);
        assert_eq!(file.kind, Kind::File);
        assert_eq!(file.dev, 0);
        assert_eq!(directory.error, Some(5));
        assert_eq!(file.error, Some(5));
    }
}
