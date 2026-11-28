//! Bounded positional content reads used by duplicate verification.

use super::live_path::ResolvedLivePath;
use diskdrift_core::duplicates::comparator::{Digest, EvidenceKind, FileState};
use diskdrift_core::duplicates::identity::IdentityKey;
use diskdrift_core::duplicates::sample::{SampleHasher, sample_ranges};
use diskdrift_platform::live::{LiveHandle, LiveStat};

const READ_BLOCK: usize = 8 * 1024 * 1024;

pub fn check_snapshot(
    stat: &LiveStat,
    key: &IdentityKey,
    resolved: &ResolvedLivePath,
) -> Result<(), FileState> {
    if stat.kind != diskdrift_core::record::Kind::File {
        return Err(FileState::NonRegular);
    }
    if stat.dev != resolved.mount_dev
        || stat.scheme != key.scheme
        || stat.scope != key.scope
        || stat.file_id != key.file_id
    {
        return Err(FileState::Replaced);
    }
    let timestamp_matches = |left: (i64, u32), right: (i64, u32)| {
        if key.precision == diskdrift_core::record::TimestampResolution::Unknown {
            return true;
        }
        let unit = key.precision.nanos();
        (left.0, i64::from(left.1).div_euclid(unit))
            == (right.0, i64::from(right.1).div_euclid(unit))
    };
    let birth_matches = match (stat.btime, key.btime) {
        (Some(left), Some(right)) => timestamp_matches(left, right),
        _ => true,
    };
    if stat.size != key.size
        || !timestamp_matches((stat.mtime, stat.mtime_nanos), (key.mtime, key.mtime_nanos))
        || !birth_matches
    {
        return Err(FileState::ChangedSinceScan);
    }
    Ok(())
}

pub fn same_live_fingerprint(left: &LiveStat, right: &LiveStat, precise: bool) -> bool {
    left.dev == right.dev
        && left.file_id == right.file_id
        && left.scheme == right.scheme
        && left.scope == right.scope
        && left.kind == right.kind
        && left.size == right.size
        && left.mtime == right.mtime
        && (!precise || left.mtime_nanos == right.mtime_nanos)
        && left.btime == right.btime
        && left.ctime == right.ctime
        && (!precise || left.ctime_nanos == right.ctime_nanos)
        && left.dataless == right.dataless
}

pub fn read_digest(
    handle: &dyn LiveHandle,
    size: u64,
    kind: EvidenceKind,
) -> Result<Digest, FileState> {
    match kind {
        EvidenceKind::Sample1 => read_sample(handle, size),
        EvidenceKind::Full1 => read_full(handle, size),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Continue,
    Pause,
    Cancel,
}

#[derive(Debug)]
pub enum ControlledRead {
    Done(Digest),
    Paused,
    Cancelled,
    Failed(FileState),
}

/// Reads at bounded control points. A pause deliberately discards the partial
/// hasher and closes the handle; retrying revalidates and restarts the member.
/// This trades some rereading for a simple fail-closed fingerprint contract.
pub fn read_digest_controlled(
    handle: &dyn LiveHandle,
    size: u64,
    kind: EvidenceKind,
    ctl: &mut dyn FnMut(u64) -> Control,
) -> ControlledRead {
    match kind {
        EvidenceKind::Sample1 => {
            let Some(ranges) = sample_ranges(size) else {
                return ControlledRead::Failed(FileState::ChangedSinceScan);
            };
            let mut hasher = SampleHasher::new(size);
            let mut buffer = vec![0; 64 * 1024];
            let mut done = 0;
            for range in ranges {
                if let Err(state) = read_exact_at(handle, range.start, &mut buffer) {
                    return ControlledRead::Failed(state);
                }
                hasher.update(range.start, &buffer);
                done += buffer.len() as u64;
                match ctl(done) {
                    Control::Continue => {}
                    Control::Pause => return ControlledRead::Paused,
                    Control::Cancel => return ControlledRead::Cancelled,
                }
            }
            ControlledRead::Done(Digest::Sample(hasher.finish()))
        }
        EvidenceKind::Full1 => {
            let mut hasher = blake3::Hasher::new();
            let mut buffer = vec![0; READ_BLOCK];
            let mut offset = 0;
            while offset < size {
                let length = match usize::try_from((size - offset).min(READ_BLOCK as u64)) {
                    Ok(length) => length,
                    Err(_) => return ControlledRead::Failed(FileState::ReadError),
                };
                if let Err(state) = read_exact_at(handle, offset, &mut buffer[..length]) {
                    return ControlledRead::Failed(state);
                }
                hasher.update(&buffer[..length]);
                offset += length as u64;
                match ctl(offset) {
                    Control::Continue => {}
                    Control::Pause => return ControlledRead::Paused,
                    Control::Cancel => return ControlledRead::Cancelled,
                }
            }
            ControlledRead::Done(Digest::Full(*hasher.finalize().as_bytes()))
        }
    }
}

fn read_sample(handle: &dyn LiveHandle, size: u64) -> Result<Digest, FileState> {
    let mut hasher = SampleHasher::new(size);
    let mut buffer = vec![0; 64 * 1024];
    for range in sample_ranges(size).ok_or(FileState::ChangedSinceScan)? {
        read_exact_at(handle, range.start, &mut buffer)?;
        hasher.update(range.start, &buffer);
    }
    Ok(Digest::Sample(hasher.finish()))
}

fn read_full(handle: &dyn LiveHandle, size: u64) -> Result<Digest, FileState> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; READ_BLOCK];
    let mut offset = 0;
    while offset < size {
        let length = usize::try_from((size - offset).min(READ_BLOCK as u64))
            .map_err(|_| FileState::ReadError)?;
        read_exact_at(handle, offset, &mut buffer[..length])?;
        hasher.update(&buffer[..length]);
        offset += length as u64;
    }
    Ok(Digest::Full(*hasher.finalize().as_bytes()))
}

fn read_exact_at(
    handle: &dyn LiveHandle,
    mut offset: u64,
    mut buffer: &mut [u8],
) -> Result<(), FileState> {
    while !buffer.is_empty() {
        let read = handle
            .read_at(offset, buffer)
            .map_err(|_| FileState::ReadError)?;
        if read == 0 {
            return Err(FileState::ChangedSinceScan);
        }
        offset += read as u64;
        buffer = &mut buffer[read..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_snapshot, read_digest};
    use crate::duplicates::live_path::ResolvedLivePath;
    use diskdrift_core::duplicates::comparator::{Digest, EvidenceKind, FileState};
    use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
    use diskdrift_core::duplicates::sample::{SampleHasher, sample_ranges};
    use diskdrift_core::record::{FileId, FileIdScheme, FileIdScope, Kind, TimestampResolution};
    use diskdrift_core::testutil::TestDir;
    use diskdrift_platform::live::LiveStat;
    #[cfg(unix)]
    use diskdrift_platform::live::system_live_fs;

    #[test]
    #[cfg(unix)]
    fn full_hash_matches_blake3_of_content() {
        let temp = TestDir::new("duplicates-full-reader");
        let path = temp.file("item", 300_000);
        let fs = system_live_fs();
        let handle = fs.open_local_nofollow(&path).unwrap();
        assert_eq!(
            read_digest(&*handle, 300_000, EvidenceKind::Full1).unwrap(),
            Digest::Full(*blake3::hash(&std::fs::read(path).unwrap()).as_bytes())
        );
    }

    #[test]
    #[cfg(unix)]
    fn sample_hash_uses_the_specified_ranges() {
        let temp = TestDir::new("duplicates-sample-reader");
        let path = temp.file("item", 300_000);
        let bytes = std::fs::read(&path).unwrap();
        let fs = system_live_fs();
        let handle = fs.open_local_nofollow(&path).unwrap();
        let mut expected = SampleHasher::new(bytes.len() as u64);
        for range in sample_ranges(bytes.len() as u64).unwrap() {
            expected.update(
                range.start,
                &bytes[range.start as usize..range.end as usize],
            );
        }
        assert_eq!(
            read_digest(&*handle, bytes.len() as u64, EvidenceKind::Sample1).unwrap(),
            Digest::Sample(expected.finish())
        );
    }

    #[test]
    fn changed_metadata_is_not_accepted_as_snapshot_evidence() {
        let key = IdentityKey {
            volume: VolumeKey(vec![1]),
            scheme: FileIdScheme::PosixInode64,
            scope: FileIdScope::Volume,
            file_id: FileId { low: 7, high: 0 },
            size: 10,
            mtime: 20,
            mtime_nanos: 0,
            precision: TimestampResolution::Seconds,
            btime: None,
        };
        let stat = LiveStat {
            dev: 1,
            file_id: key.file_id,
            scheme: key.scheme,
            scope: key.scope,
            kind: Kind::File,
            size: 11,
            mtime: key.mtime,
            mtime_nanos: key.mtime_nanos,
            btime: key.btime,
            ctime: 0,
            ctime_nanos: 0,
            dataless: false,
        };
        assert_eq!(
            check_snapshot(
                &stat,
                &key,
                &ResolvedLivePath {
                    path: "/unused".into(),
                    volume: key.volume.clone(),
                    mount_dev: stat.dev,
                },
            ),
            Err(FileState::ChangedSinceScan)
        );
    }
}
