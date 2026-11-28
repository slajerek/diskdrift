use diskdrift_core::duplicates::comparator::{Digest, EvidenceKind};
use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
use diskdrift_core::duplicates::sample::SAMPLE_THRESHOLD;
use diskdrift_core::record::{
    FileId, FileIdScheme, FileIdScope, TimestampResolution, put_varint, unzigzag, zigzag,
};
use std::io::{Read, Seek, SeekFrom};

const HEADER_MAGIC: &[u8; 4] = b"DDH1";
const VERSION: u16 = 1;
const BLOCK_MAGIC: &[u8; 4] = b"DDHB";
const BLOCK_TRAILER: &[u8; 4] = b"DDHE";
const BLOCK_HEADER_MIN: usize = 30;
const MAX_BLOCK_LEN: usize = 1 << 20;
const MAX_ENTRIES: usize = 16_384;
const MAX_BLOCK_OFFSET: u64 = 1 << 44;
const MAX_PAYLOAD_OFFSET: u32 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub disk: String,
}

/// A durable observation whose digest type is coupled to its evidence kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceEntry {
    key: IdentityKey,
    pub observed_at: i64,
    pub resolves_conflict: bool,
    kind: EvidenceKind,
    digest: Digest,
}

impl EvidenceEntry {
    pub fn sample(
        key: IdentityKey,
        observed_at: i64,
        digest: [u8; 16],
        resolves_conflict: bool,
    ) -> Result<Self, EntryError> {
        validate_entry(&key, EvidenceKind::Sample1)?;
        Ok(Self {
            key,
            observed_at,
            resolves_conflict,
            kind: EvidenceKind::Sample1,
            digest: Digest::Sample(digest),
        })
    }

    pub fn full(
        key: IdentityKey,
        observed_at: i64,
        digest: [u8; 32],
        resolves_conflict: bool,
    ) -> Result<Self, EntryError> {
        validate_entry(&key, EvidenceKind::Full1)?;
        Ok(Self {
            key,
            observed_at,
            resolves_conflict,
            kind: EvidenceKind::Full1,
            digest: Digest::Full(digest),
        })
    }

    pub const fn kind(&self) -> EvidenceKind {
        self.kind
    }
    pub const fn key(&self) -> &IdentityKey {
        &self.key
    }
    pub const fn digest(&self) -> Digest {
        self.digest
    }

    /// A canonical merge entry never claims to resolve an earlier conflict:
    /// merging histories cannot establish which observation was fresh.
    pub(crate) fn without_conflict_resolution(mut self) -> Self {
        self.resolves_conflict = false;
        self
    }
}

fn validate_entry(key: &IdentityKey, kind: EvidenceKind) -> Result<(), EntryError> {
    validate_identity(
        key.scheme,
        key.file_id,
        key.mtime_nanos,
        key.btime,
        key.size,
        kind,
    )
}

fn validate_identity(
    scheme: FileIdScheme,
    file_id: FileId,
    mtime_nanos: u32,
    btime: Option<(i64, u32)>,
    size: u64,
    kind: EvidenceKind,
) -> Result<(), EntryError> {
    if scheme == FileIdScheme::Unavailable {
        return Err(EntryError::UnavailableFileId);
    }
    if file_id == FileId::ZERO {
        return Err(EntryError::ZeroFileId);
    }
    if mtime_nanos >= 1_000_000_000 || btime.is_some_and(|(_, nanos)| nanos >= 1_000_000_000) {
        return Err(EntryError::InvalidNanos);
    }
    if kind == EvidenceKind::Sample1 && size <= SAMPLE_THRESHOLD {
        return Err(EntryError::SampleTooSmall);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EntryError {
    #[error("an evidence identity cannot use an unavailable file-ID scheme")]
    UnavailableFileId,
    #[error("an evidence identity cannot use the zero file ID")]
    ZeroFileId,
    #[error("an evidence timestamp nanosecond value is out of range")]
    InvalidNanos,
    #[error("sample evidence requires a file larger than the sample threshold")]
    SampleTooSmall,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("DDH1 block exceeds an encoding limit")]
pub struct BlockTooLarge;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntryLocator(u64);

impl EntryLocator {
    pub fn new(block_offset: u64, payload_offset: u32) -> Result<Self, LogTooLarge> {
        if block_offset >= MAX_BLOCK_OFFSET || payload_offset >= MAX_PAYLOAD_OFFSET {
            return Err(LogTooLarge);
        }
        Ok(Self((block_offset << 20) | u64::from(payload_offset)))
    }

    pub const fn block_offset(self) -> u64 {
        self.0 >> 20
    }
    pub const fn payload_offset(self) -> u32 {
        self.0 as u32 & (MAX_PAYLOAD_OFFSET - 1)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("DDH1 log is too large to address")]
pub struct LogTooLarge;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Truncated,
    ImpossibleLength,
    UnknownVersion,
    BadHeaderCrc,
    BadPayloadCrc,
    BadTrailer,
    CountMismatch,
    InvalidVolumeIndex,
    UnknownKind,
    LogTooLarge,
}

#[derive(Debug, thiserror::Error)]
pub enum BlockReaderError<E> {
    #[error("DDH1 reader stopped: {0:?}")]
    Stop(StopReason),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("DDH1 reader callback failed")]
    Callback(E),
}

impl<E> From<StopReason> for BlockReaderError<E> {
    fn from(stop: StopReason) -> Self {
        Self::Stop(stop)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub entries: Vec<(EntryLocator, EvidenceEntry)>,
    pub valid_end: u64,
    pub stop: Option<StopReason>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HeaderError {
    #[error("DDH1 header is truncated")]
    Truncated,
    #[error("DDH1 header magic is invalid")]
    Magic,
    #[error("DDH1 header version is unsupported")]
    Version,
    #[error("DDH1 header is not valid UTF-8")]
    Utf8,
    #[error("DDH1 header CRC is invalid")]
    Crc,
    #[error("DDH1 header kind table is invalid")]
    Kinds,
}

pub fn encode_header(disk: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(HEADER_MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    put_bytes(&mut out, disk.as_bytes());
    out.push(2);
    put_kind(&mut out, 1, b"sample/1", b"BLAKE3-128", &sample_params());
    put_kind(&mut out, 2, b"full/1", b"BLAKE3-256", &[1, 32]);
    out.extend_from_slice(&crc32fast::hash(&out).to_le_bytes());
    out
}

pub fn decode_header(buf: &[u8]) -> Result<(Header, usize), HeaderError> {
    if buf.len() < 6 || &buf[..4] != HEADER_MAGIC {
        return Err(if buf.len() < 6 {
            HeaderError::Truncated
        } else {
            HeaderError::Magic
        });
    }
    if u16::from_le_bytes([buf[4], buf[5]]) != VERSION {
        return Err(HeaderError::Version);
    }
    let mut rest = &buf[6..];
    let disk = take_bytes(&mut rest)?;
    let kind_count = *rest.first().ok_or(HeaderError::Truncated)?;
    rest = &rest[1..];
    if kind_count != 2 {
        return Err(HeaderError::Kinds);
    }
    for (id, name, algorithm, params) in [
        (
            1,
            b"sample/1".as_slice(),
            b"BLAKE3-128".as_slice(),
            sample_params(),
        ),
        (
            2,
            b"full/1".as_slice(),
            b"BLAKE3-256".as_slice(),
            vec![1, 32],
        ),
    ] {
        if rest.first().copied() != Some(id) {
            return Err(HeaderError::Kinds);
        }
        rest = &rest[1..];
        if take_bytes(&mut rest)? != name
            || take_bytes(&mut rest)? != algorithm
            || take_bytes(&mut rest)? != params
        {
            return Err(HeaderError::Kinds);
        }
    }
    if rest.len() < 4 {
        return Err(HeaderError::Truncated);
    }
    let used = buf.len() - rest.len() + 4;
    let expected = u32::from_le_bytes(rest[..4].try_into().unwrap());
    if crc32fast::hash(&buf[..used - 4]) != expected {
        return Err(HeaderError::Crc);
    }
    let disk = String::from_utf8(disk).map_err(|_| HeaderError::Utf8)?;
    Ok((Header { disk }, used))
}

fn put_kind(out: &mut Vec<u8>, id: u8, name: &[u8], algorithm: &[u8], params: &[u8]) {
    out.push(id);
    put_bytes(out, name);
    put_bytes(out, algorithm);
    put_bytes(out, params);
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn take_bytes(buf: &mut &[u8]) -> Result<Vec<u8>, HeaderError> {
    take_bytes_strict(buf).map_err(|_| HeaderError::Truncated)
}

fn sample_params() -> Vec<u8> {
    let mut params = vec![1];
    put_bytes(&mut params, b"diskdrift-sample/1");
    params.extend_from_slice(&262_144u64.to_le_bytes());
    params.extend_from_slice(&65_536u32.to_le_bytes());
    params.extend_from_slice(&4_096u32.to_le_bytes());
    params.extend_from_slice(&[3, 16]);
    params
}

pub fn encoded_block_len(entries: &[EvidenceEntry]) -> Result<usize, BlockTooLarge> {
    if entries.is_empty() || entries.len() > MAX_ENTRIES {
        return Err(BlockTooLarge);
    }
    let base_time = entries.iter().map(|entry| entry.key.mtime).min().unwrap();
    let mut volumes = Vec::<&VolumeKey>::new();
    let mut header_len = BLOCK_HEADER_MIN;
    let mut payload_len = 0usize;

    for entry in entries {
        let volume = volumes.iter().position(|known| *known == &entry.key.volume);
        let volume = match volume {
            Some(index) => index,
            None => {
                let index = volumes.len();
                volumes.push(&entry.key.volume);
                header_len = header_len
                    .checked_add(varint_len(entry.key.volume.0.len() as u64))
                    .and_then(|len| len.checked_add(entry.key.volume.0.len()))
                    .ok_or(BlockTooLarge)?;
                index
            }
        };
        payload_len = payload_len
            .checked_add(encoded_entry_len(entry, volume, base_time)?)
            .ok_or(BlockTooLarge)?;
    }

    u16::try_from(volumes.len()).map_err(|_| BlockTooLarge)?;
    let total_len = header_len
        .checked_add(payload_len)
        .and_then(|len| len.checked_add(8))
        .ok_or(BlockTooLarge)?;
    if header_len > u32::MAX as usize
        || payload_len >= MAX_PAYLOAD_OFFSET as usize
        || total_len > MAX_BLOCK_LEN
    {
        return Err(BlockTooLarge);
    }
    Ok(total_len)
}

fn encoded_entry_len(
    entry: &EvidenceEntry,
    volume: usize,
    base_time: i64,
) -> Result<usize, BlockTooLarge> {
    precision_code(entry.key.precision).ok_or(BlockTooLarge)?;
    scheme_scope(entry.key.scheme, entry.key.scope).ok_or(BlockTooLarge)?;
    let mtime_delta_len = delta_len(entry.key.mtime, base_time)?;
    let mut len = 1usize
        .checked_add(varint_len(volume as u64))
        .and_then(|len| len.checked_add(1))
        .and_then(|len| len.checked_add(varint_len(entry.key.file_id.low)))
        .and_then(|len| len.checked_add(varint_len(entry.key.size)))
        .and_then(|len| len.checked_add(mtime_delta_len))
        .and_then(|len| len.checked_add(varint_len(u64::from(entry.key.mtime_nanos))))
        .ok_or(BlockTooLarge)?;
    if entry.key.file_id.high != 0 {
        len = len
            .checked_add(varint_len(entry.key.file_id.high))
            .ok_or(BlockTooLarge)?;
    }
    if let Some((seconds, nanos)) = entry.key.btime {
        len = len
            .checked_add(delta_len(seconds, base_time)?)
            .and_then(|len| len.checked_add(varint_len(u64::from(nanos))))
            .ok_or(BlockTooLarge)?;
    }
    len = len
        .checked_add(delta_len(entry.observed_at, base_time)?)
        .and_then(|len| {
            len.checked_add(match entry.digest {
                Digest::Sample(_) => 16,
                Digest::Full(_) => 32,
            })
        })
        .ok_or(BlockTooLarge)?;
    Ok(len)
}

fn delta_len(value: i64, base: i64) -> Result<usize, BlockTooLarge> {
    Ok(varint_len(zigzag(
        value.checked_sub(base).ok_or(BlockTooLarge)?,
    )))
}

fn varint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

pub fn encode_block(entries: &[EvidenceEntry]) -> Result<Vec<u8>, BlockTooLarge> {
    if entries.is_empty() || entries.len() > MAX_ENTRIES {
        return Err(BlockTooLarge);
    }
    let base_time = entries.iter().map(|entry| entry.key.mtime).min().unwrap();
    let mut volumes = Vec::<VolumeKey>::new();
    for entry in entries {
        if !volumes.contains(&entry.key.volume) {
            volumes.push(entry.key.volume.clone());
        }
    }
    let mut payload = Vec::new();
    for entry in entries {
        let volume = volumes
            .iter()
            .position(|volume| volume == &entry.key.volume)
            .unwrap();
        encode_entry(&mut payload, entry, volume, base_time)?;
    }

    let mut header = Vec::new();
    header.extend_from_slice(BLOCK_MAGIC);
    header.extend_from_slice(&VERSION.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(
        &(u32::try_from(payload.len()).map_err(|_| BlockTooLarge)?).to_le_bytes(),
    );
    header.extend_from_slice(
        &(u16::try_from(entries.len()).map_err(|_| BlockTooLarge)?).to_le_bytes(),
    );
    header.extend_from_slice(&base_time.to_le_bytes());
    header.extend_from_slice(
        &(u16::try_from(volumes.len()).map_err(|_| BlockTooLarge)?).to_le_bytes(),
    );
    for volume in &volumes {
        put_bytes(&mut header, &volume.0);
    }
    let header_len = header.len().checked_add(4).ok_or(BlockTooLarge)?;
    let total_len = header_len
        .checked_add(payload.len())
        .and_then(|len| len.checked_add(8))
        .ok_or(BlockTooLarge)?;
    if header_len > u32::MAX as usize
        || total_len > MAX_BLOCK_LEN
        || payload.len() >= MAX_PAYLOAD_OFFSET as usize
    {
        return Err(BlockTooLarge);
    }
    header[6..10].copy_from_slice(&(header_len as u32).to_le_bytes());
    header.extend_from_slice(&crc32fast::hash(&header).to_le_bytes());
    header.extend_from_slice(&payload);
    header.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
    header.extend_from_slice(BLOCK_TRAILER);
    Ok(header)
}

fn encode_entry(
    out: &mut Vec<u8>,
    entry: &EvidenceEntry,
    volume: usize,
    base_time: i64,
) -> Result<(), BlockTooLarge> {
    let kind = match entry.kind {
        EvidenceKind::Sample1 => 1,
        EvidenceKind::Full1 => 2,
    };
    let precision = precision_code(entry.key.precision).ok_or(BlockTooLarge)?;
    let mut flags = kind | (precision << 3);
    if entry.key.btime.is_some() {
        flags |= 1 << 2;
    }
    if entry.key.file_id.high != 0 {
        flags |= 1 << 6;
    }
    if entry.resolves_conflict {
        flags |= 1 << 7;
    }
    out.push(flags);
    put_varint(out, volume as u64);
    out.push(scheme_scope(entry.key.scheme, entry.key.scope).ok_or(BlockTooLarge)?);
    put_varint(out, entry.key.file_id.low);
    if entry.key.file_id.high != 0 {
        put_varint(out, entry.key.file_id.high);
    }
    put_varint(out, entry.key.size);
    put_delta(out, entry.key.mtime, base_time)?;
    put_varint(out, u64::from(entry.key.mtime_nanos));
    if let Some((seconds, nanos)) = entry.key.btime {
        put_delta(out, seconds, base_time)?;
        put_varint(out, u64::from(nanos));
    }
    put_delta(out, entry.observed_at, base_time)?;
    match entry.digest {
        Digest::Sample(bytes) => out.extend_from_slice(&bytes),
        Digest::Full(bytes) => out.extend_from_slice(&bytes),
    }
    Ok(())
}

fn put_delta(out: &mut Vec<u8>, value: i64, base: i64) -> Result<(), BlockTooLarge> {
    put_varint(out, zigzag(value.checked_sub(base).ok_or(BlockTooLarge)?));
    Ok(())
}

pub fn decode_blocks(buf: &[u8], start: usize) -> Decoded {
    let mut entries = Vec::new();
    let mut offset = start;
    let mut valid_end = start as u64;
    loop {
        if offset == buf.len() {
            return Decoded {
                entries,
                valid_end,
                stop: None,
            };
        }
        if offset as u64 >= MAX_BLOCK_OFFSET {
            return Decoded {
                entries,
                valid_end,
                stop: Some(StopReason::LogTooLarge),
            };
        }
        let block_start = offset;
        let parsed = match parse_block(&buf[offset..]) {
            Ok(parsed) => parsed,
            Err(stop) => {
                return Decoded {
                    entries,
                    valid_end,
                    stop: Some(stop),
                };
            }
        };
        let block_end = match (block_start as u64).checked_add(parsed.len as u64) {
            Some(end) if end < MAX_BLOCK_OFFSET => end,
            _ => {
                return Decoded {
                    entries,
                    valid_end,
                    stop: Some(StopReason::LogTooLarge),
                };
            }
        };
        let block_entries = match collect_entries(&parsed, block_start as u64) {
            Ok(entries) => entries,
            Err(stop) => {
                return Decoded {
                    entries,
                    valid_end,
                    stop: Some(stop),
                };
            }
        };
        offset += parsed.len;
        valid_end = block_end;
        entries.extend(block_entries);
    }
}

pub fn decode_entry(buf: &[u8], locator: EntryLocator) -> Result<EvidenceEntry, StopReason> {
    let block_start =
        usize::try_from(locator.block_offset()).map_err(|_| StopReason::LogTooLarge)?;
    let parsed = parse_block(buf.get(block_start..).ok_or(StopReason::Truncated)?)?;
    let entry_start =
        usize::try_from(locator.payload_offset()).map_err(|_| StopReason::ImpossibleLength)?;
    if entry_start >= parsed.payload.len() {
        return Err(StopReason::ImpossibleLength);
    }
    decode_entry_from_payload(
        &parsed.payload[entry_start..],
        parsed.volume_rows,
        parsed.volume_count,
        parsed.base_time,
    )
    .map(|(_, entry)| entry)
}

struct ParsedBlock<'a> {
    len: usize,
    payload: &'a [u8],
    // Borrowing the rows keeps reader state to one framed block; entries clone only
    // the volume they are yielded with rather than retaining a second full table.
    volume_rows: &'a [u8],
    volume_count: usize,
    base_time: i64,
    count: usize,
}

fn parse_block(buf: &[u8]) -> Result<ParsedBlock<'_>, StopReason> {
    if buf.len() < 4 {
        return Err(StopReason::Truncated);
    }
    if &buf[..4] != BLOCK_MAGIC {
        return Err(StopReason::BadTrailer);
    }
    if buf.len() < 6 {
        return Err(StopReason::Truncated);
    }
    if u16::from_le_bytes(buf[4..6].try_into().unwrap()) != VERSION {
        return Err(StopReason::UnknownVersion);
    }
    if buf.len() < BLOCK_HEADER_MIN {
        return Err(StopReason::Truncated);
    }
    let header_len = u32::from_le_bytes(buf[6..10].try_into().unwrap()) as usize;
    let payload_len = u32::from_le_bytes(buf[10..14].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(buf[14..16].try_into().unwrap()) as usize;
    let total_len = header_len
        .checked_add(payload_len)
        .and_then(|len| len.checked_add(8))
        .ok_or(StopReason::ImpossibleLength)?;
    if header_len < BLOCK_HEADER_MIN
        || payload_len >= MAX_PAYLOAD_OFFSET as usize
        || total_len > MAX_BLOCK_LEN
        || count == 0
        || count > MAX_ENTRIES
    {
        return Err(StopReason::ImpossibleLength);
    }
    if buf.len() < total_len {
        return Err(StopReason::Truncated);
    }
    if crc32fast::hash(&buf[..header_len - 4])
        != u32::from_le_bytes(buf[header_len - 4..header_len].try_into().unwrap())
    {
        return Err(StopReason::BadHeaderCrc);
    }
    let base_time = i64::from_le_bytes(buf[16..24].try_into().unwrap());
    let volume_count = u16::from_le_bytes(buf[24..26].try_into().unwrap()) as usize;
    let volume_rows = &buf[26..header_len - 4];
    let mut header_tail = volume_rows;
    for _ in 0..volume_count {
        take_slice_strict(&mut header_tail).map_err(|_| StopReason::ImpossibleLength)?;
    }
    if !header_tail.is_empty() {
        return Err(StopReason::ImpossibleLength);
    }
    let payload = &buf[header_len..header_len + payload_len];
    if crc32fast::hash(payload)
        != u32::from_le_bytes(
            buf[header_len + payload_len..header_len + payload_len + 4]
                .try_into()
                .unwrap(),
        )
    {
        return Err(StopReason::BadPayloadCrc);
    }
    if &buf[header_len + payload_len + 4..total_len] != BLOCK_TRAILER {
        return Err(StopReason::BadTrailer);
    }

    Ok(ParsedBlock {
        len: total_len,
        payload,
        volume_rows,
        volume_count,
        base_time,
        count,
    })
}

fn collect_entries(
    parsed: &ParsedBlock<'_>,
    block_offset: u64,
) -> Result<Vec<(EntryLocator, EvidenceEntry)>, StopReason> {
    let mut tail = parsed.payload;
    let mut entries = Vec::with_capacity(parsed.count);
    for _ in 0..parsed.count {
        if tail.is_empty() {
            return Err(StopReason::CountMismatch);
        }
        let payload_offset = parsed.payload.len() - tail.len();
        let locator = EntryLocator::new(
            block_offset,
            u32::try_from(payload_offset).map_err(|_| StopReason::ImpossibleLength)?,
        )
        .map_err(|_| StopReason::LogTooLarge)?;
        let (used, entry) = decode_entry_from_payload(
            tail,
            parsed.volume_rows,
            parsed.volume_count,
            parsed.base_time,
        )?;
        tail = &tail[used..];
        entries.push((locator, entry));
    }
    if !tail.is_empty() {
        return Err(StopReason::CountMismatch);
    }
    Ok(entries)
}

fn validate_entries(parsed: &ParsedBlock<'_>) -> Result<(), StopReason> {
    let mut tail = parsed.payload;
    for _ in 0..parsed.count {
        if tail.is_empty() {
            return Err(StopReason::CountMismatch);
        }
        let (used, _) = parse_entry_fields(tail, parsed.volume_count, parsed.base_time)?;
        tail = &tail[used..];
    }
    if !tail.is_empty() {
        return Err(StopReason::CountMismatch);
    }
    Ok(())
}

fn decode_entry_from_payload(
    buf: &[u8],
    volume_rows: &[u8],
    volume_count: usize,
    base_time: i64,
) -> Result<(usize, EvidenceEntry), StopReason> {
    let (used, fields) = parse_entry_fields(buf, volume_count, base_time)?;
    let key = IdentityKey {
        volume: volume_at(volume_rows, volume_count, fields.volume_index)?,
        scheme: fields.scheme,
        scope: fields.scope,
        file_id: fields.file_id,
        size: fields.size,
        mtime: fields.mtime,
        mtime_nanos: fields.mtime_nanos,
        precision: fields.precision,
        btime: fields.btime,
    };
    Ok((
        used,
        EvidenceEntry {
            key,
            observed_at: fields.observed_at,
            resolves_conflict: fields.resolves_conflict,
            kind: fields.kind,
            digest: fields.digest,
        },
    ))
}

struct EntryFields {
    volume_index: usize,
    scheme: FileIdScheme,
    scope: FileIdScope,
    file_id: FileId,
    size: u64,
    mtime: i64,
    mtime_nanos: u32,
    precision: TimestampResolution,
    btime: Option<(i64, u32)>,
    observed_at: i64,
    resolves_conflict: bool,
    kind: EvidenceKind,
    digest: Digest,
}

fn parse_entry_fields(
    buf: &[u8],
    volume_count: usize,
    base_time: i64,
) -> Result<(usize, EntryFields), StopReason> {
    let original = buf;
    let mut tail = buf;
    let flags = take_u8(&mut tail).ok_or(StopReason::CountMismatch)?;
    let kind = match flags & 0b11 {
        1 => EvidenceKind::Sample1,
        2 => EvidenceKind::Full1,
        _ => return Err(StopReason::UnknownKind),
    };
    let precision = decode_precision((flags >> 3) & 0b111).ok_or(StopReason::UnknownKind)?;
    let btime_present = flags & (1 << 2) != 0;
    let high_present = flags & (1 << 6) != 0;
    let resolves_conflict = flags & (1 << 7) != 0;
    let volume = take_varint(&mut tail).map_err(|_| StopReason::CountMismatch)?;
    let volume_index = usize::try_from(volume).map_err(|_| StopReason::InvalidVolumeIndex)?;
    if volume_index >= volume_count {
        return Err(StopReason::InvalidVolumeIndex);
    }
    let (scheme, scope) = decode_scheme_scope(take_u8(&mut tail).ok_or(StopReason::CountMismatch)?)
        .ok_or(StopReason::UnknownKind)?;
    let low = take_varint(&mut tail).map_err(|_| StopReason::CountMismatch)?;
    let high = if high_present {
        take_varint(&mut tail).map_err(|_| StopReason::CountMismatch)?
    } else {
        0
    };
    let size = take_varint(&mut tail).map_err(|_| StopReason::CountMismatch)?;
    let mtime = get_delta(&mut tail, base_time)?;
    let mtime_nanos = take_nanos(&mut tail)?;
    let btime = if btime_present {
        Some((get_delta(&mut tail, base_time)?, take_nanos(&mut tail)?))
    } else {
        None
    };
    let observed_at = get_delta(&mut tail, base_time)?;
    let digest = match kind {
        EvidenceKind::Sample1 => {
            Digest::Sample(take_array::<16>(&mut tail).ok_or(StopReason::UnknownKind)?)
        }
        EvidenceKind::Full1 => {
            Digest::Full(take_array::<32>(&mut tail).ok_or(StopReason::UnknownKind)?)
        }
    };
    let file_id = FileId { low, high };
    validate_identity(scheme, file_id, mtime_nanos, btime, size, kind)
        .map_err(|_| StopReason::UnknownKind)?;
    Ok((
        original.len() - tail.len(),
        EntryFields {
            volume_index,
            scheme,
            scope,
            file_id,
            size,
            mtime,
            mtime_nanos,
            precision,
            btime,
            observed_at,
            resolves_conflict,
            kind,
            digest,
        },
    ))
}

fn volume_at(mut rows: &[u8], volume_count: usize, index: usize) -> Result<VolumeKey, StopReason> {
    if index >= volume_count {
        return Err(StopReason::InvalidVolumeIndex);
    }
    for current in 0..=index {
        let bytes = take_slice_strict(&mut rows).map_err(|_| StopReason::ImpossibleLength)?;
        if current == index {
            return Ok(VolumeKey(bytes.to_vec()));
        }
    }
    unreachable!("checked volume index is reachable")
}

fn get_delta(buf: &mut &[u8], base_time: i64) -> Result<i64, StopReason> {
    let delta = unzigzag(take_varint(buf).map_err(|_| StopReason::CountMismatch)?);
    base_time.checked_add(delta).ok_or(StopReason::UnknownKind)
}

fn take_nanos(buf: &mut &[u8]) -> Result<u32, StopReason> {
    let nanos = u32::try_from(take_varint(buf).map_err(|_| StopReason::CountMismatch)?)
        .map_err(|_| StopReason::UnknownKind)?;
    (nanos < 1_000_000_000)
        .then_some(nanos)
        .ok_or(StopReason::UnknownKind)
}

fn take_u8(buf: &mut &[u8]) -> Option<u8> {
    let byte = buf.first().copied()?;
    *buf = &buf[1..];
    Some(byte)
}

fn take_array<const N: usize>(buf: &mut &[u8]) -> Option<[u8; N]> {
    let bytes = buf.get(..N)?.try_into().ok()?;
    *buf = &buf[N..];
    Some(bytes)
}

fn take_varint(buf: &mut &[u8]) -> Result<u64, ()> {
    let mut value = 0u64;
    for index in 0..10 {
        let byte = *buf.get(index).ok_or(())?;
        if index == 9 && (byte & 0x80 != 0 || byte > 1) {
            return Err(());
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            if index > 0 && byte == 0 {
                return Err(());
            }
            *buf = &buf[index + 1..];
            return Ok(value);
        }
    }
    Err(())
}

fn take_bytes_strict(buf: &mut &[u8]) -> Result<Vec<u8>, ()> {
    Ok(take_slice_strict(buf)?.to_vec())
}

fn take_slice_strict<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8], ()> {
    let len = usize::try_from(take_varint(buf)?).map_err(|_| ())?;
    let bytes = buf.get(..len).ok_or(())?;
    *buf = &buf[len..];
    Ok(bytes)
}

fn precision_code(precision: TimestampResolution) -> Option<u8> {
    Some(match precision {
        TimestampResolution::Unknown => 0,
        TimestampResolution::Seconds => 1,
        TimestampResolution::Milliseconds => 2,
        TimestampResolution::Microseconds => 3,
        TimestampResolution::Nanoseconds => 4,
    })
}

fn decode_precision(code: u8) -> Option<TimestampResolution> {
    Some(match code {
        0 => TimestampResolution::Unknown,
        1 => TimestampResolution::Seconds,
        2 => TimestampResolution::Milliseconds,
        3 => TimestampResolution::Microseconds,
        4 => TimestampResolution::Nanoseconds,
        _ => return None,
    })
}

fn scheme_scope(scheme: FileIdScheme, scope: FileIdScope) -> Option<u8> {
    let scheme = match scheme {
        FileIdScheme::PosixInode64 => 0,
        FileIdScheme::WindowsFileId128 => 1,
        FileIdScheme::Unavailable => return None,
    };
    let scope = match scope {
        FileIdScope::Volume => 0,
        FileIdScope::Filesystem => 1,
        FileIdScope::Global => 2,
    };
    Some(scheme | (scope << 4))
}

fn decode_scheme_scope(byte: u8) -> Option<(FileIdScheme, FileIdScope)> {
    if byte & 0b1100_0000 != 0 {
        return None;
    }
    let scheme = match byte & 0x0f {
        0 => FileIdScheme::PosixInode64,
        1 => FileIdScheme::WindowsFileId128,
        _ => return None,
    };
    let scope = match (byte >> 4) & 0b11 {
        0 => FileIdScope::Volume,
        1 => FileIdScope::Filesystem,
        2 => FileIdScope::Global,
        _ => return None,
    };
    Some((scheme, scope))
}

pub struct BlockReader<R> {
    reader: R,
    offset: u64,
    pub valid_end: u64,
}

impl<R: Read + Seek> BlockReader<R> {
    pub fn new(reader: R, start: u64) -> Self {
        Self {
            reader,
            offset: start,
            valid_end: start,
        }
    }

    pub fn next_block<E>(
        &mut self,
        mut entry: impl FnMut(u64, EntryLocator, EvidenceEntry) -> Result<(), E>,
    ) -> Result<bool, BlockReaderError<E>> {
        if self.offset >= MAX_BLOCK_OFFSET {
            return Err(StopReason::LogTooLarge.into());
        }
        self.reader.seek(SeekFrom::Start(self.offset))?;
        let mut prefix = [0u8; 14];
        if self.reader.read(&mut prefix[..1])? == 0 {
            return Ok(false);
        }
        read_exact_or_truncated(&mut self.reader, &mut prefix[1..6])?;
        if &prefix[..4] != BLOCK_MAGIC {
            return Err(StopReason::BadTrailer.into());
        }
        if u16::from_le_bytes(prefix[4..6].try_into().unwrap()) != VERSION {
            return Err(StopReason::UnknownVersion.into());
        }
        read_exact_or_truncated(&mut self.reader, &mut prefix[6..])?;
        let header_len = u32::from_le_bytes(prefix[6..10].try_into().unwrap()) as usize;
        let payload_len = u32::from_le_bytes(prefix[10..14].try_into().unwrap()) as usize;
        let total_len = header_len
            .checked_add(payload_len)
            .and_then(|len| len.checked_add(8))
            .ok_or(StopReason::ImpossibleLength)?;
        if header_len < BLOCK_HEADER_MIN
            || payload_len >= MAX_PAYLOAD_OFFSET as usize
            || total_len > MAX_BLOCK_LEN
        {
            return Err(StopReason::ImpossibleLength.into());
        }
        let block_end = self
            .offset
            .checked_add(total_len as u64)
            .filter(|end| *end < MAX_BLOCK_OFFSET)
            .ok_or(StopReason::LogTooLarge)?;
        self.reader.seek(SeekFrom::Start(self.offset))?;
        let mut block = vec![0; total_len];
        read_exact_or_truncated(&mut self.reader, &mut block)?;
        let parsed = parse_block(&block)?;
        validate_entries(&parsed)?;
        let mut tail = parsed.payload;
        for _ in 0..parsed.count {
            if tail.is_empty() {
                return Err(StopReason::CountMismatch.into());
            }
            let payload_offset = parsed.payload.len() - tail.len();
            let locator = EntryLocator::new(
                self.offset,
                u32::try_from(payload_offset).map_err(|_| StopReason::ImpossibleLength)?,
            )
            .map_err(|_| StopReason::LogTooLarge)?;
            let (used, evidence) = decode_entry_from_payload(
                tail,
                parsed.volume_rows,
                parsed.volume_count,
                parsed.base_time,
            )?;
            tail = &tail[used..];
            entry(evidence.key.bucket(), locator, evidence).map_err(BlockReaderError::Callback)?;
        }
        if !tail.is_empty() {
            return Err(StopReason::CountMismatch.into());
        }
        self.offset = block_end;
        self.valid_end = block_end;
        Ok(true)
    }

    pub fn into_inner(self) -> R {
        self.reader
    }
}

fn read_exact_or_truncated<E>(
    reader: &mut impl Read,
    buf: &mut [u8],
) -> Result<(), BlockReaderError<E>> {
    match reader.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(StopReason::Truncated.into())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockReaderError, BlockTooLarge, EntryError, EntryLocator, HeaderError, StopReason,
        decode_blocks, decode_entry, decode_header, encode_block, encode_header, encoded_block_len,
    };
    use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
    use diskdrift_core::duplicates::sample::SAMPLE_THRESHOLD;
    use diskdrift_core::record::{FileId, FileIdScheme, FileIdScope, TimestampResolution};
    use std::convert::Infallible;
    use std::io::{Cursor, Read, Seek, SeekFrom};

    fn key(high: u64, btime: Option<(i64, u32)>) -> IdentityKey {
        IdentityKey {
            volume: VolumeKey(vec![1, 2, 3]),
            scheme: FileIdScheme::WindowsFileId128,
            scope: FileIdScope::Filesystem,
            file_id: FileId { low: 7, high },
            size: SAMPLE_THRESHOLD + 1,
            mtime: 1_700_000_001,
            mtime_nanos: 456_789_123,
            precision: TimestampResolution::Nanoseconds,
            btime,
        }
    }

    fn entries() -> Vec<super::EvidenceEntry> {
        vec![
            super::EvidenceEntry::sample(key(0, None), 1_700_000_100, [3; 16], false).unwrap(),
            super::EvidenceEntry::full(
                key(8, Some((1_700_000_000, 12))),
                1_700_000_101,
                [4; 32],
                true,
            )
            .unwrap(),
        ]
    }

    #[test]
    fn header_round_trips() {
        let encoded = encode_header("disk-1");
        let (header, used) = decode_header(&encoded).unwrap();
        assert_eq!(header.disk, "disk-1");
        assert_eq!(used, encoded.len());
    }

    #[test]
    fn header_rejects_corruption_and_unknown_version() {
        let mut encoded = encode_header("disk-1");
        *encoded.last_mut().unwrap() ^= 1;
        assert_eq!(decode_header(&encoded), Err(HeaderError::Crc));
        let mut encoded = encode_header("disk-1");
        encoded[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(decode_header(&encoded), Err(HeaderError::Version));
    }

    #[test]
    fn round_trip_full_and_sample_entries() {
        let block = encode_block(&entries()).unwrap();
        let decoded = decode_blocks(&block, 0);

        assert_eq!(decoded.stop, None);
        assert_eq!(decoded.valid_end, block.len() as u64);
        assert_eq!(
            decoded
                .entries
                .into_iter()
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>(),
            entries()
        );
    }

    #[test]
    fn flags_preserve_precision_without_a_standalone_byte() {
        let block = encode_block(&entries()).unwrap();
        // DDHB + version + header/payload lengths + count + base time + volume table + CRC.
        let header_len = u32::from_le_bytes(block[6..10].try_into().unwrap()) as usize;
        let payload = &block[header_len..block.len() - 8];
        assert_eq!(payload[0] & 0b0011_1000, 4 << 3);
        assert_eq!(
            decode_blocks(&block, 0).entries[0].1.key().precision,
            TimestampResolution::Nanoseconds
        );
    }

    #[test]
    fn recovery_stops_at_the_prior_block_for_each_framing_fault() {
        let first = encode_block(&entries()).unwrap();
        let second = encode_block(&entries()).unwrap();
        for (offset, expected) in [
            (0, StopReason::BadTrailer),
            (4, StopReason::UnknownVersion),
            (6, StopReason::Truncated),
            (first.len() - 8, StopReason::BadPayloadCrc),
            (first.len() - 4, StopReason::BadTrailer),
        ] {
            let mut bytes = first.clone();
            bytes.extend_from_slice(&second);
            bytes[first.len() + offset] ^= 1;
            let decoded = decode_blocks(&bytes, 0);
            assert_eq!(decoded.valid_end, first.len() as u64, "offset {offset}");
            assert_eq!(decoded.stop, Some(expected), "offset {offset}");
        }
    }

    #[test]
    fn block_limits_reject_empty_too_many_entries_and_oversize_headers() {
        assert_eq!(encode_block(&[]), Err(BlockTooLarge));
        let too_many = std::iter::repeat_with(|| entries()[0].clone())
            .take(16_385)
            .collect::<Vec<_>>();
        assert_eq!(encode_block(&too_many), Err(BlockTooLarge));

        let block = encode_block(&entries()).unwrap();
        let mut oversized = block;
        oversized[10..14].copy_from_slice(&(1_048_577u32).to_le_bytes());
        let decoded = decode_blocks(&oversized, 0);
        assert_eq!(decoded.stop, Some(StopReason::ImpossibleLength));
    }

    #[test]
    fn locator_decodes_one_entry_and_rejects_16_tib_offsets() {
        let block = encode_block(&entries()).unwrap();
        let decoded = decode_blocks(&block, 0);
        let (locator, entry) = &decoded.entries[1];
        assert_eq!(decode_entry(&block, *locator).unwrap(), *entry);
        assert!(EntryLocator::new(1 << 44, 0).is_err());
    }

    #[test]
    fn constructors_reject_unusable_identity_keys() {
        let mut unavailable = key(0, None);
        unavailable.scheme = FileIdScheme::Unavailable;
        assert!(super::EvidenceEntry::sample(unavailable, 1, [0; 16], false).is_err());

        let mut invalid_nanos = key(0, None);
        invalid_nanos.mtime_nanos = 1_000_000_000;
        assert!(super::EvidenceEntry::full(invalid_nanos, 1, [0; 32], false).is_err());
    }

    #[test]
    fn sample_constructor_rejects_files_at_or_below_the_sample_threshold() {
        for size in [0, SAMPLE_THRESHOLD - 1, SAMPLE_THRESHOLD] {
            let mut too_small = key(0, None);
            too_small.size = size;
            assert_eq!(
                super::EvidenceEntry::sample(too_small, 1, [0; 16], false),
                Err(EntryError::SampleTooSmall)
            );
        }
    }

    #[test]
    fn invalid_volume_index_and_header_crc_keep_the_prior_block() {
        let first = encode_block(&entries()).unwrap();
        let mut invalid_volume = first.clone();
        let header_len = u32::from_le_bytes(invalid_volume[6..10].try_into().unwrap()) as usize;
        let payload_len = u32::from_le_bytes(invalid_volume[10..14].try_into().unwrap()) as usize;
        invalid_volume[header_len + 1] = 1;
        let crc = crc32fast::hash(&invalid_volume[header_len..header_len + payload_len]);
        invalid_volume[header_len + payload_len..header_len + payload_len + 4]
            .copy_from_slice(&crc.to_le_bytes());
        let mut log = first.clone();
        log.extend_from_slice(&invalid_volume);
        assert_eq!(
            decode_blocks(&log, 0).stop,
            Some(StopReason::InvalidVolumeIndex)
        );

        let mut bad_header = first.clone();
        bad_header[16] ^= 1;
        let mut log = first.clone();
        log.extend_from_slice(&bad_header);
        let decoded = decode_blocks(&log, 0);
        assert_eq!(decoded.valid_end, first.len() as u64);
        assert_eq!(decoded.stop, Some(StopReason::BadHeaderCrc));
    }

    #[test]
    fn count_mismatch_and_unknown_kind_stop_before_the_damaged_block() {
        let first = encode_block(&entries()).unwrap();
        let header_len = u32::from_le_bytes(first[6..10].try_into().unwrap()) as usize;

        let mut bad_count = first.clone();
        bad_count[14..16].copy_from_slice(&3u16.to_le_bytes());
        let crc = crc32fast::hash(&bad_count[..header_len - 4]);
        bad_count[header_len - 4..header_len].copy_from_slice(&crc.to_le_bytes());
        let mut log = first.clone();
        log.extend_from_slice(&bad_count);
        let decoded = decode_blocks(&log, 0);
        assert_eq!(decoded.valid_end, first.len() as u64);
        assert_eq!(decoded.stop, Some(StopReason::CountMismatch));

        let mut bad_kind = first.clone();
        let payload_len = u32::from_le_bytes(bad_kind[10..14].try_into().unwrap()) as usize;
        bad_kind[header_len] = (bad_kind[header_len] & !0b11) | 3;
        let crc = crc32fast::hash(&bad_kind[header_len..header_len + payload_len]);
        bad_kind[header_len + payload_len..header_len + payload_len + 4]
            .copy_from_slice(&crc.to_le_bytes());
        let mut log = first.clone();
        log.extend_from_slice(&bad_kind);
        let decoded = decode_blocks(&log, 0);
        assert_eq!(decoded.valid_end, first.len() as u64);
        assert_eq!(decoded.stop, Some(StopReason::UnknownKind));
    }

    #[test]
    fn streaming_reader_emits_each_block_without_accumulating_entries() {
        let first = encode_block(&entries()).unwrap();
        let second = encode_block(&entries()).unwrap();
        let mut bytes = first.clone();
        bytes.extend_from_slice(&second);
        let mut reader = super::BlockReader::new(Cursor::new(bytes), 0);
        let mut seen = Vec::new();
        assert!(
            reader
                .next_block(|bucket, locator, entry| {
                    seen.push((bucket, locator, entry));
                    Ok::<(), Infallible>(())
                })
                .unwrap()
        );
        assert_eq!(seen.len(), 2);
        assert!(
            reader
                .next_block(|bucket, locator, entry| {
                    seen.push((bucket, locator, entry));
                    Ok::<(), Infallible>(())
                })
                .unwrap()
        );
        assert_eq!(seen.len(), 4);
        assert!(
            !reader
                .next_block(|_, _, _| -> Result<(), Infallible> { unreachable!() })
                .unwrap()
        );
        assert_eq!(reader.valid_end, (first.len() + second.len()) as u64);
    }

    #[test]
    fn streaming_reader_never_emits_a_prefix_of_an_invalid_block() {
        let mut block = encode_block(&entries()).unwrap();
        let header_len = u32::from_le_bytes(block[6..10].try_into().unwrap()) as usize;
        let payload_len = u32::from_le_bytes(block[10..14].try_into().unwrap()) as usize;
        let second = decode_blocks(&block, 0).entries[1].0.payload_offset() as usize;
        block[header_len + second] = (block[header_len + second] & !0b11) | 3;
        let crc = crc32fast::hash(&block[header_len..header_len + payload_len]);
        block[header_len + payload_len..header_len + payload_len + 4]
            .copy_from_slice(&crc.to_le_bytes());

        let mut reader = super::BlockReader::new(Cursor::new(block), 0);
        let mut emitted = 0;
        assert!(
            reader
                .next_block(|_, _, _| {
                    emitted += 1;
                    Ok::<(), Infallible>(())
                })
                .is_err()
        );
        assert_eq!(emitted, 0);
    }

    #[test]
    fn streaming_reader_propagates_callback_errors_without_advancing_valid_end() {
        #[derive(Debug, PartialEq, Eq)]
        struct CallbackFailure;

        let block = encode_block(&entries()).unwrap();
        let mut reader = super::BlockReader::new(Cursor::new(block), 0);
        assert!(matches!(
            reader.next_block(|_, _, _| Err::<(), _>(CallbackFailure)),
            Err(BlockReaderError::Callback(CallbackFailure))
        ));
        assert_eq!(reader.valid_end, 0);
    }

    #[test]
    fn streaming_reader_rejects_a_block_ending_at_16_tib_before_emitting_entries() {
        let block = encode_block(&entries()).unwrap();
        let start = (1 << 44) - block.len() as u64;
        let mut reader = super::BlockReader::new(SparseBlock::at(start, block), start);
        let mut emitted = false;

        assert!(matches!(
            reader.next_block(|_, _, _| {
                emitted = true;
                Ok::<(), Infallible>(())
            }),
            Err(BlockReaderError::Stop(StopReason::LogTooLarge))
        ));
        assert!(!emitted);
        assert_eq!(reader.valid_end, start);
    }

    #[test]
    fn streaming_reader_preserves_underlying_io_errors() {
        let mut reader = super::BlockReader::new(FailingReader, 0);
        let error = reader
            .next_block(|_, _, _| Ok::<(), Infallible>(()))
            .unwrap_err();
        assert!(matches!(
            error,
            BlockReaderError::Io(ref error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn encoded_length_matches_the_block_and_rejects_the_same_bounds() {
        let entries = entries();
        assert_eq!(
            encoded_block_len(&entries).unwrap(),
            encode_block(&entries).unwrap().len()
        );
        assert_eq!(encoded_block_len(&[]), Err(BlockTooLarge));
    }

    #[test]
    fn parsed_volume_rows_borrow_the_framed_block() {
        let block = encode_block(&entries()).unwrap();
        let header_len = u32::from_le_bytes(block[6..10].try_into().unwrap()) as usize;
        let parsed = super::parse_block(&block).unwrap();

        assert_eq!(
            parsed.volume_rows.as_ptr(),
            block[26..header_len - 4].as_ptr()
        );
        assert_eq!(parsed.volume_rows.len(), header_len - 30);
    }

    #[test]
    fn realistic_blocks_stay_within_entry_and_byte_limits() {
        let samples = std::iter::repeat_with(|| entries()[0].clone())
            .take(16_384)
            .collect::<Vec<_>>();
        let block = encode_block(&samples).unwrap();
        assert!(block.len() <= 1 << 20);

        let full = std::iter::repeat_with(|| entries()[1].clone())
            .take(10_000)
            .collect::<Vec<_>>();
        let sample = std::iter::repeat_with(|| entries()[0].clone())
            .take(10_000)
            .collect::<Vec<_>>();
        assert!(encode_block(&full).unwrap().len() / full.len() <= 96);
        assert!(encode_block(&sample).unwrap().len() / sample.len() <= 80);
    }

    struct SparseBlock {
        start: u64,
        position: u64,
        bytes: Vec<u8>,
    }

    impl SparseBlock {
        fn at(start: u64, bytes: Vec<u8>) -> Self {
            Self {
                start,
                position: 0,
                bytes,
            }
        }
    }

    impl Read for SparseBlock {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(offset) = self.position.checked_sub(self.start) else {
                return Ok(0);
            };
            let offset = usize::try_from(offset).unwrap();
            let Some(source) = self.bytes.get(offset..) else {
                return Ok(0);
            };
            let len = source.len().min(buf.len());
            buf[..len].copy_from_slice(&source[..len]);
            self.position += len as u64;
            Ok(len)
        }
    }

    impl Seek for SparseBlock {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.position = match position {
                SeekFrom::Start(position) => position,
                _ => panic!("test reader only supports absolute seeks"),
            };
            Ok(self.position)
        }
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        }
    }

    impl Seek for FailingReader {
        fn seek(&mut self, _position: SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }
}
