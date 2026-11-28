use super::policy::FailureReason;
use diskdrift_core::duplicates::comparator::{EvidenceKind, FileState, MemberView};
use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
use diskdrift_core::native::NativePath;
use diskdrift_core::record::{FileId, FileIdScheme, FileIdScope, TimestampResolution};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::mem::size_of;
use std::path::Path;

use super::discover::VolumeBinding;

const MEMBER: u8 = 1;
const ALIAS: u8 = 2;
const EVIDENCE: u8 = 3;

/// Hash observations kept outside the fixed-size member table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemberEvidence {
    pub sample: Option<([u8; 16], i64)>,
    pub full: Option<([u8; 32], i64)>,
    pub sample_conflict: bool,
    pub full_conflict: bool,
    pub sample_unsaved: bool,
    pub full_unsaved: bool,
    pub reason: Option<FailureReason>,
}

/// An append-only, anonymous file in the store's scratch directory.
pub struct Spill {
    reader: Option<File>,
    writer: Option<BufWriter<File>>,
    logical_end: u64,
    record: Vec<u8>,
}

pub(crate) struct SpillReader {
    file: File,
}

impl Spill {
    pub fn create(dir: &Path) -> io::Result<Self> {
        let mut file = tempfile::tempfile_in(dir)?;
        // Offset zero denotes absent evidence in MemberSlot.
        file.write_all(&[0])?;
        let logical_end = 1;
        Ok(Self {
            reader: None,
            writer: Some(BufWriter::new(file)),
            logical_end,
            record: Vec::new(),
        })
    }

    pub fn push_member(
        &mut self,
        path: &NativePath,
        key: Option<&IdentityKey>,
        vol: u16,
    ) -> io::Result<u64> {
        self.push(MEMBER, |payload| {
            put_path(payload, path);
            match key {
                Some(key) => {
                    payload.push(1);
                    payload.extend_from_slice(&vol.to_le_bytes());
                    put_key(payload, key);
                }
                None => payload.push(0),
            }
        })
    }

    pub fn push_alias(&mut self, path: &NativePath) -> io::Result<u64> {
        self.push(ALIAS, |payload| put_path(payload, path))
    }

    pub fn push_evidence(&mut self, evidence: &MemberEvidence) -> io::Result<u64> {
        self.push(EVIDENCE, |payload| {
            let mut flags = 0;
            if evidence.sample.is_some() {
                flags |= 1;
            }
            if evidence.full.is_some() {
                flags |= 2;
            }
            if evidence.sample_conflict {
                flags |= 4;
            }
            if evidence.full_conflict {
                flags |= 8;
            }
            if evidence.sample_unsaved {
                flags |= 16;
            }
            if evidence.full_unsaved {
                flags |= 32;
            }
            payload.push(flags);
            if let Some((digest, at)) = evidence.sample {
                payload.extend_from_slice(&digest);
                payload.extend_from_slice(&at.to_le_bytes());
            }
            if let Some((digest, at)) = evidence.full {
                payload.extend_from_slice(&digest);
                payload.extend_from_slice(&at.to_le_bytes());
            }
            payload.push(match evidence.reason {
                None => 0,
                Some(FailureReason::InsufficientSpace) => 1,
                Some(FailureReason::CloudSkipped) => 2,
                Some(FailureReason::DownloadUnsupported) => 3,
                Some(FailureReason::DownloadTimeout) => 4,
                Some(FailureReason::Cancelled) => 5,
            });
        })
    }

    pub fn finish(&mut self) -> io::Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::other("spill writer is unavailable"))?;
        writer.flush()?;
        if self.reader.is_none() {
            self.reader = Some(writer.get_ref().try_clone()?);
        }
        Ok(())
    }

    pub fn read_member(
        &self,
        offset: u64,
        volumes: &[Option<VolumeBinding>],
    ) -> io::Result<(NativePath, Option<IdentityKey>)> {
        let payload = self.read(MEMBER, offset)?;
        let mut input = payload.as_slice();
        let path = take_path(&mut input)?;
        let has_key = take_byte(&mut input)?;
        let key = if has_key == 0 {
            None
        } else if has_key == 1 {
            let vol = usize::from(take_u16(&mut input)?);
            let volume = volumes
                .get(vol)
                .and_then(Option::as_ref)
                .map(|binding| binding.key.clone())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "missing volume binding")
                })?;
            Some(take_key(&mut input, volume)?)
        } else {
            return invalid("invalid member identity marker");
        };
        if !input.is_empty() {
            return invalid("trailing member payload");
        }
        Ok((path, key))
    }

    pub fn read_alias(&self, offset: u64) -> io::Result<NativePath> {
        let payload = self.read(ALIAS, offset)?;
        let mut input = payload.as_slice();
        let path = take_path(&mut input)?;
        if !input.is_empty() {
            return invalid("trailing alias payload");
        }
        Ok(path)
    }

    pub fn read_evidence(&self, offset: u64) -> io::Result<MemberEvidence> {
        let payload = self.read(EVIDENCE, offset)?;
        let mut input = payload.as_slice();
        let flags = take_byte(&mut input)?;
        let sample = (flags & 1 != 0)
            .then(|| {
                let mut digest = [0; 16];
                digest.copy_from_slice(take(&mut input, 16)?);
                Ok::<_, io::Error>((digest, take_i64(&mut input)?))
            })
            .transpose()?;
        let full = (flags & 2 != 0)
            .then(|| {
                let mut digest = [0; 32];
                digest.copy_from_slice(take(&mut input, 32)?);
                Ok::<_, io::Error>((digest, take_i64(&mut input)?))
            })
            .transpose()?;
        let reason = match take_byte(&mut input)? {
            0 => None,
            1 => Some(FailureReason::InsufficientSpace),
            2 => Some(FailureReason::CloudSkipped),
            3 => Some(FailureReason::DownloadUnsupported),
            4 => Some(FailureReason::DownloadTimeout),
            5 => Some(FailureReason::Cancelled),
            _ => return invalid("invalid evidence failure reason"),
        };
        if !input.is_empty() {
            return invalid("trailing evidence payload");
        }
        Ok(MemberEvidence {
            sample,
            full,
            sample_conflict: flags & 4 != 0,
            full_conflict: flags & 8 != 0,
            sample_unsaved: flags & 16 != 0,
            full_unsaved: flags & 32 != 0,
            reason,
        })
    }

    pub(crate) fn reader(&self) -> io::Result<SpillReader> {
        Ok(SpillReader {
            file: self
                .reader
                .as_ref()
                .ok_or_else(|| io::Error::other("spill is not finalized"))?
                .try_clone()?,
        })
    }

    fn push(&mut self, tag: u8, write_payload: impl FnOnce(&mut Vec<u8>)) -> io::Result<u64> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::other("spill is finalized"))?;
        self.record.clear();
        self.record.push(tag);
        self.record.resize(11, 0);
        write_payload(&mut self.record);
        let payload_len = self.record.len() - 11;
        let payload_len =
            u64::try_from(payload_len).map_err(|_| io::Error::other("spill payload too large"))?;
        let mut varint = Vec::with_capacity(10);
        put_varint_vec(&mut varint, payload_len);
        let encoded_len = 1usize
            .checked_add(varint.len())
            .and_then(|n| n.checked_add(usize::try_from(payload_len).ok()?))
            .ok_or_else(|| io::Error::other("spill record too large"))?;
        self.record.copy_within(11.., 1 + varint.len());
        self.record[1..1 + varint.len()].copy_from_slice(&varint);
        self.record.truncate(encoded_len);
        let offset = self.logical_end;
        self.logical_end = self
            .logical_end
            .checked_add(
                u64::try_from(encoded_len).map_err(|_| io::Error::other("spill too large"))?,
            )
            .ok_or_else(|| io::Error::other("spill too large"))?;
        writer.write_all(&self.record)?;
        Ok(offset)
    }

    fn read(&self, tag: u8, offset: u64) -> io::Result<Vec<u8>> {
        if offset == 0 {
            return invalid("zero spill offset");
        }
        let file = self
            .reader
            .as_ref()
            .ok_or_else(|| io::Error::other("spill is not finalized"))?
            .try_clone()?;
        let mut cursor = offset;
        if read_byte_at(&file, cursor)? != tag {
            return invalid("unexpected spill record tag");
        }
        cursor += 1;
        let (encoded_len, varint_bytes) = get_varint_at(&file, cursor)?;
        cursor += varint_bytes;
        let len = usize::try_from(encoded_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "spill record too large"))?;
        let mut payload = vec![0; len];
        read_exact_at(&file, cursor, &mut payload)?;
        Ok(payload)
    }
}

impl SpillReader {
    pub(crate) fn read_member(
        &self,
        offset: u64,
        volumes: &[Option<VolumeBinding>],
    ) -> io::Result<(NativePath, Option<IdentityKey>)> {
        let payload = self.read(MEMBER, offset)?;
        let mut input = payload.as_slice();
        let path = take_path(&mut input)?;
        let has_key = take_byte(&mut input)?;
        let key = if has_key == 0 {
            None
        } else if has_key == 1 {
            let vol = usize::from(take_u16(&mut input)?);
            let volume = volumes
                .get(vol)
                .and_then(Option::as_ref)
                .map(|binding| binding.key.clone())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "missing volume binding")
                })?;
            Some(take_key(&mut input, volume)?)
        } else {
            return invalid("invalid member identity marker");
        };
        if !input.is_empty() {
            return invalid("trailing member payload");
        }
        Ok((path, key))
    }

    pub(crate) fn read_alias(&self, offset: u64) -> io::Result<NativePath> {
        let payload = self.read(ALIAS, offset)?;
        let mut input = payload.as_slice();
        let path = take_path(&mut input)?;
        if !input.is_empty() {
            return invalid("trailing alias payload");
        }
        Ok(path)
    }

    pub(crate) fn read_evidence(&self, offset: u64) -> io::Result<MemberEvidence> {
        let payload = self.read(EVIDENCE, offset)?;
        let mut input = payload.as_slice();
        let flags = take_byte(&mut input)?;
        let sample = (flags & 1 != 0)
            .then(|| {
                let mut digest = [0; 16];
                digest.copy_from_slice(take(&mut input, 16)?);
                Ok::<_, io::Error>((digest, take_i64(&mut input)?))
            })
            .transpose()?;
        let full = (flags & 2 != 0)
            .then(|| {
                let mut digest = [0; 32];
                digest.copy_from_slice(take(&mut input, 32)?);
                Ok::<_, io::Error>((digest, take_i64(&mut input)?))
            })
            .transpose()?;
        let reason = match take_byte(&mut input)? {
            0 => None,
            1 => Some(FailureReason::InsufficientSpace),
            2 => Some(FailureReason::CloudSkipped),
            3 => Some(FailureReason::DownloadUnsupported),
            4 => Some(FailureReason::DownloadTimeout),
            5 => Some(FailureReason::Cancelled),
            _ => return invalid("invalid evidence failure reason"),
        };
        if !input.is_empty() {
            return invalid("trailing evidence payload");
        }
        Ok(MemberEvidence {
            sample,
            full,
            sample_conflict: flags & 4 != 0,
            full_conflict: flags & 8 != 0,
            sample_unsaved: flags & 16 != 0,
            full_unsaved: flags & 32 != 0,
            reason,
        })
    }

    fn read(&self, tag: u8, offset: u64) -> io::Result<Vec<u8>> {
        if offset == 0 {
            return invalid("zero spill offset");
        }
        let mut cursor = offset;
        if read_byte_at(&self.file, cursor)? != tag {
            return invalid("unexpected spill record tag");
        }
        cursor += 1;
        let (encoded_len, varint_bytes) = get_varint_at(&self.file, cursor)?;
        cursor += varint_bytes;
        let len = usize::try_from(encoded_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "spill record too large"))?;
        let mut payload = vec![0; len];
        read_exact_at(&self.file, cursor, &mut payload)?;
        Ok(payload)
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut offset: u64, mut output: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !output.is_empty() {
        let read = file.read_at(output, offset)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "spill record"));
        }
        offset += read as u64;
        output = &mut output[read..];
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut output: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !output.is_empty() {
        let read = file.seek_read(output, offset)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "spill record"));
        }
        offset += read as u64;
        output = &mut output[read..];
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, offset: u64, output: &mut [u8]) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(output)
}

fn read_byte_at(file: &File, offset: u64) -> io::Result<u8> {
    let mut byte = [0];
    read_exact_at(file, offset, &mut byte)?;
    Ok(byte[0])
}

fn get_varint_at(file: &File, offset: u64) -> io::Result<(u64, u64)> {
    let mut value = 0u64;
    for index in 0..10 {
        let byte = read_byte_at(file, offset + index)?;
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Ok((value, index + 1));
        }
    }
    invalid("varint too long")
}

/// Four words: one packed state/path word, evidence offset, and digest prefixes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MemberSlot([u64; 4]);

impl MemberSlot {
    const OFFSET_MASK: u64 = (1 << 48) - 1;
    const ATTEMPTED: u64 = 1 << 56;
    const UNSAVED: u64 = 1 << 57;
    const SAMPLE: u64 = 1 << 58;
    const FULL: u64 = 1 << 59;

    pub fn new(
        path_off: u64,
        state: FileState,
        evidence_off: u64,
        evidence: Option<&MemberEvidence>,
    ) -> Self {
        assert!(
            path_off <= Self::OFFSET_MASK,
            "spill offset exceeds 48 bits"
        );
        let mut word = path_off | (u64::from(state_code(state)) << 48);
        let mut slot = Self([word, evidence_off, 0, 0]);
        if let Some(evidence) = evidence {
            word |= Self::ATTEMPTED;
            if let Some((digest, _)) = evidence.sample {
                word |= Self::SAMPLE;
                slot.0[2] = prefix(digest);
            }
            if let Some((digest, _)) = evidence.full {
                word |= Self::FULL;
                slot.0[3] = prefix(digest);
            }
            slot.0[0] = word;
        }
        slot
    }
    pub const fn path_off(&self) -> u64 {
        self.0[0] & Self::OFFSET_MASK
    }
    pub fn state(&self) -> FileState {
        state_from_code(((self.0[0] >> 48) & 0xff) as u8)
    }
    pub fn set_state(&mut self, state: FileState) {
        self.0[0] = (self.0[0] & !(0xff << 48)) | (u64::from(state_code(state)) << 48);
    }
    pub fn set_evidence(&mut self, evidence_off: u64, evidence: &MemberEvidence) {
        self.0[1] = evidence_off;
        self.0[0] |= Self::ATTEMPTED;
        if let Some((digest, _)) = evidence.sample {
            self.0[0] |= Self::SAMPLE;
            self.0[2] = prefix(digest);
        }
        if let Some((digest, _)) = evidence.full {
            self.0[0] |= Self::FULL;
            self.0[3] = prefix(digest);
        }
    }
    pub fn set_unsaved(&mut self, unsaved: bool) {
        if unsaved {
            self.0[0] |= Self::UNSAVED;
        } else {
            self.0[0] &= !Self::UNSAVED;
        }
    }
    pub const fn evidence_off(&self) -> u64 {
        self.0[1]
    }
    pub fn view(&self) -> MemberView {
        MemberView {
            state: self.state(),
            sample: (self.0[0] & Self::SAMPLE != 0).then_some(self.0[2]),
            full: (self.0[0] & Self::FULL != 0).then_some(self.0[3]),
        }
    }
    pub const fn attempted(&self) -> bool {
        self.0[0] & Self::ATTEMPTED != 0
    }
    pub const fn unsaved(&self) -> bool {
        self.0[0] & Self::UNSAVED != 0
    }
}

const _: () = assert!(size_of::<MemberSlot>() == 32);

fn prefix(digest: impl AsRef<[u8]>) -> u64 {
    u64::from_le_bytes(digest.as_ref()[..8].try_into().unwrap())
}
fn put_path(out: &mut Vec<u8>, path: &NativePath) {
    match path {
        NativePath::Unix(bytes) => {
            out.push(0);
            put_vec(out, bytes);
        }
        NativePath::Windows(words) => {
            out.push(1);
            put_vec(
                out,
                &words
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect::<Vec<_>>(),
            );
        }
    }
}
fn take_path(input: &mut &[u8]) -> io::Result<NativePath> {
    let encoding = take_byte(input)?;
    let bytes = take_vec(input)?;
    match encoding {
        0 => Ok(NativePath::unix(bytes)),
        1 if bytes.len() % 2 == 0 => {
            let (words, remainder) = bytes.as_chunks::<2>();
            debug_assert!(remainder.is_empty());
            Ok(NativePath::windows(
                words.iter().map(|word| u16::from_le_bytes(*word)).collect(),
            ))
        }
        _ => invalid("invalid native path encoding"),
    }
}
fn put_key(out: &mut Vec<u8>, key: &IdentityKey) {
    out.push(scheme_code(key.scheme));
    out.push(scope_code(key.scope));
    out.extend_from_slice(&key.file_id.low.to_le_bytes());
    out.extend_from_slice(&key.file_id.high.to_le_bytes());
    out.extend_from_slice(&key.size.to_le_bytes());
    out.extend_from_slice(&key.mtime.to_le_bytes());
    out.extend_from_slice(&key.mtime_nanos.to_le_bytes());
    out.push(resolution_code(key.precision));
    match key.btime {
        Some((seconds, nanos)) => {
            out.push(1);
            out.extend_from_slice(&seconds.to_le_bytes());
            out.extend_from_slice(&nanos.to_le_bytes());
        }
        None => out.push(0),
    }
}
fn take_key(input: &mut &[u8], volume: VolumeKey) -> io::Result<IdentityKey> {
    let scheme = take_scheme(take_byte(input)?)?;
    let scope = take_scope(take_byte(input)?)?;
    let file_id = FileId {
        low: take_u64(input)?,
        high: take_u64(input)?,
    };
    let size = take_u64(input)?;
    let mtime = take_i64(input)?;
    let mtime_nanos = take_u32(input)?;
    let precision = take_resolution(take_byte(input)?)?;
    let btime = match take_byte(input)? {
        0 => None,
        1 => Some((take_i64(input)?, take_u32(input)?)),
        _ => return invalid("invalid birth time marker"),
    };
    Ok(IdentityKey {
        volume,
        scheme,
        scope,
        file_id,
        size,
        mtime,
        mtime_nanos,
        precision,
        btime,
    })
}
fn put_vec(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint_vec(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}
fn take_vec(input: &mut &[u8]) -> io::Result<Vec<u8>> {
    let length = usize::try_from(get_varint_slice(input)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "spill value too large"))?;
    Ok(take(input, length)?.to_vec())
}
fn put_varint_vec(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}
fn get_varint_slice(input: &mut &[u8]) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = take_byte(input)?;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    invalid("invalid spill varint")
}
fn take<'a>(input: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if input.len() < n {
        return invalid("truncated spill record");
    }
    let (taken, rest) = input.split_at(n);
    *input = rest;
    Ok(taken)
}
fn take_byte(input: &mut &[u8]) -> io::Result<u8> {
    Ok(take(input, 1)?[0])
}
fn take_u16(input: &mut &[u8]) -> io::Result<u16> {
    Ok(u16::from_le_bytes(take(input, 2)?.try_into().unwrap()))
}
fn take_u32(input: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(take(input, 4)?.try_into().unwrap()))
}
fn take_u64(input: &mut &[u8]) -> io::Result<u64> {
    Ok(u64::from_le_bytes(take(input, 8)?.try_into().unwrap()))
}
fn take_i64(input: &mut &[u8]) -> io::Result<i64> {
    Ok(i64::from_le_bytes(take(input, 8)?.try_into().unwrap()))
}
fn invalid<T>(message: &str) -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, message))
}
fn scheme_code(value: FileIdScheme) -> u8 {
    match value {
        FileIdScheme::PosixInode64 => 0,
        FileIdScheme::WindowsFileId128 => 1,
        FileIdScheme::Unavailable => 2,
    }
}
fn take_scheme(value: u8) -> io::Result<FileIdScheme> {
    Ok(match value {
        0 => FileIdScheme::PosixInode64,
        1 => FileIdScheme::WindowsFileId128,
        2 => FileIdScheme::Unavailable,
        _ => return invalid("invalid file ID scheme"),
    })
}
fn scope_code(value: FileIdScope) -> u8 {
    match value {
        FileIdScope::Volume => 0,
        FileIdScope::Filesystem => 1,
        FileIdScope::Global => 2,
    }
}
fn take_scope(value: u8) -> io::Result<FileIdScope> {
    Ok(match value {
        0 => FileIdScope::Volume,
        1 => FileIdScope::Filesystem,
        2 => FileIdScope::Global,
        _ => return invalid("invalid file ID scope"),
    })
}
fn resolution_code(value: TimestampResolution) -> u8 {
    match value {
        TimestampResolution::Seconds => 0,
        TimestampResolution::Milliseconds => 1,
        TimestampResolution::Microseconds => 2,
        TimestampResolution::Nanoseconds => 3,
        TimestampResolution::Unknown => 4,
    }
}
fn take_resolution(value: u8) -> io::Result<TimestampResolution> {
    Ok(match value {
        0 => TimestampResolution::Seconds,
        1 => TimestampResolution::Milliseconds,
        2 => TimestampResolution::Microseconds,
        3 => TimestampResolution::Nanoseconds,
        4 => TimestampResolution::Unknown,
        _ => return invalid("invalid timestamp resolution"),
    })
}
fn state_code(value: FileState) -> u8 {
    match value {
        FileState::Unverified => 0,
        FileState::Queued => 1,
        FileState::Downloading => 2,
        FileState::Reading(EvidenceKind::Sample1) => 3,
        FileState::Reading(EvidenceKind::Full1) => 4,
        FileState::Distinct => 5,
        FileState::Confirmed => 6,
        FileState::ConfirmedUnsaved => 7,
        FileState::DiskUnavailable => 8,
        FileState::Missing => 9,
        FileState::Replaced => 10,
        FileState::NonRegular => 11,
        FileState::PermissionDenied => 12,
        FileState::ReadError => 13,
        FileState::ChangedSinceScan => 14,
        FileState::NotLocal => 15,
        FileState::Unpaired => 16,
        FileState::UnsupportedEvidence => 17,
    }
}
fn state_from_code(value: u8) -> FileState {
    match value {
        0 => FileState::Unverified,
        1 => FileState::Queued,
        2 => FileState::Downloading,
        3 => FileState::Reading(EvidenceKind::Sample1),
        4 => FileState::Reading(EvidenceKind::Full1),
        5 => FileState::Distinct,
        6 => FileState::Confirmed,
        7 => FileState::ConfirmedUnsaved,
        8 => FileState::DiskUnavailable,
        9 => FileState::Missing,
        10 => FileState::Replaced,
        11 => FileState::NonRegular,
        12 => FileState::PermissionDenied,
        13 => FileState::ReadError,
        14 => FileState::ChangedSinceScan,
        15 => FileState::NotLocal,
        16 => FileState::Unpaired,
        _ => FileState::UnsupportedEvidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diskdrift_core::testutil::TestDir;

    #[test]
    fn non_utf8_names_round_trip() {
        let temp = TestDir::new("duplicate-spill-non-utf8");
        let mut spill = Spill::create(temp.path()).unwrap();
        let offset = spill
            .push_member(&NativePath::unix(b"/root/caf\xe9.bin".to_vec()), None, 0)
            .unwrap();
        spill.finish().unwrap();
        let (path, key) = spill.read_member(offset, &[]).unwrap();
        assert_eq!(path, NativePath::unix(b"/root/caf\xe9.bin".to_vec()));
        assert_eq!(key, None);
    }

    #[test]
    fn buffered_alias_offsets_round_trip_after_finish() {
        let temp = TestDir::new("duplicate-spill-buffered-aliases");
        let mut spill = Spill::create(temp.path()).unwrap();
        let first = spill
            .push_alias(&NativePath::unix(b"/root/first".to_vec()))
            .unwrap();
        let second = spill
            .push_alias(&NativePath::unix(b"/root/second".to_vec()))
            .unwrap();

        spill.finish().unwrap();

        assert_eq!(
            spill.read_alias(first).unwrap(),
            NativePath::unix(b"/root/first".to_vec())
        );
        assert_eq!(
            spill.read_alias(second).unwrap(),
            NativePath::unix(b"/root/second".to_vec())
        );
    }

    #[test]
    fn evidence_appended_after_finish_is_visible_after_flush() {
        let temp = TestDir::new("duplicate-spill-appended-evidence");
        let mut spill = Spill::create(temp.path()).unwrap();
        let alias = spill
            .push_alias(&NativePath::unix(b"/root/first".to_vec()))
            .unwrap();
        spill.finish().unwrap();
        assert_eq!(
            spill.read_alias(alias).unwrap(),
            NativePath::unix(b"/root/first".to_vec())
        );
        let evidence = MemberEvidence {
            full: Some(([9; 32], 42)),
            ..Default::default()
        };
        let offset = spill.push_evidence(&evidence).unwrap();
        spill.finish().unwrap();
        assert_eq!(spill.read_evidence(offset).unwrap(), evidence);
    }

    #[test]
    fn member_slot_is_32_bytes() {
        assert_eq!(size_of::<MemberSlot>(), 32);
    }
}
