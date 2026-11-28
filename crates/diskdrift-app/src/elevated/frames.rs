//! Line-framed result protocol (version 4) between the elevated helper and
//! its parent.
//!
//! A result file is one JSON object per `\n`-terminated line: a header, one
//! record frame per canonical record, and a terminal footer (`complete: true`)
//! or `failed` line. The parent reads it twice over the same open file:
//! [`validate_pass`] checks everything while holding only bounded state, and
//! [`publish_pass`] streams the records again and proves the file is unchanged.

use super::{
    FileIdentity, HELPER_PROTOCOL_VERSION, HelperFooter, HelperLimits, HelperOperation,
    HelperSession, ProtocolError, identity_of_file, native_subtree_contains, owner_of_file,
    validate_session_binding,
};
use diskdrift_core::native::{NativeName, NativePath};
use diskdrift_core::paths::{PathStack, compare_paths};
use diskdrift_core::record::{
    EntryFields, FileId, FileIdScheme, FileIdScope, Record, TimestampResolution,
};
use diskdrift_platform::elevation::{
    RESULT_COMPLETE_SUFFIX, RESULT_FAILED_PREFIX, RESULT_FOOTER_PREFIX,
};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::SystemTime;

const HEADER_PREFIX: &[u8] = br#"{"kind":"header","#;
const RECORD_PREFIX: &[u8] = br#"{"kind":"record","#;
/// Version 3 results were one JSON object starting with the version field.
const V3_PREFIX: &[u8] = br#"{"protocolVersion":"#;
/// Failure reasons are short; this keeps a `failed` line far below any limit.
const MAX_REASON_BYTES: usize = 4096;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
enum FrameKind {
    Header,
    Record,
    Footer,
    Failed,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeaderFrame {
    kind: FrameKind,
    protocol_version: u32,
    operation: HelperOperation,
    session_id: String,
    store_path: PathBuf,
    result_path: PathBuf,
    requested_roots_digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersionProbe {
    protocol_version: u32,
}

/// One record frame. `kind` is the frame discriminator, so the record's own
/// kind travels as `entryKind`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordWire {
    kind: FrameKind,
    depth: u16,
    name: NativeName,
    entry_kind: diskdrift_core::record::Kind,
    flags: u8,
    size: u64,
    alloc: u64,
    mtime: i64,
    mtime_nanos: u32,
    btime: i64,
    btime_nanos: u32,
    file_id_low: u64,
    file_id_high: u64,
    ino: u64,
    nlink: u32,
    available: EntryFields,
    vol: u16,
    timestamp_resolution: TimestampResolution,
    file_id_scheme: FileIdScheme,
    file_id_scope: FileIdScope,
}

impl From<&Record> for RecordWire {
    fn from(record: &Record) -> Self {
        Self {
            kind: FrameKind::Record,
            depth: record.depth,
            name: record.name.clone(),
            entry_kind: record.kind,
            flags: record.flags,
            size: record.size,
            alloc: record.alloc,
            mtime: record.mtime,
            mtime_nanos: record.mtime_nanos,
            btime: record.btime,
            btime_nanos: record.btime_nanos,
            file_id_low: record.file_id.low,
            file_id_high: record.file_id.high,
            ino: record.ino,
            nlink: record.nlink,
            available: record.available,
            vol: record.vol,
            timestamp_resolution: record.timestamp_resolution,
            file_id_scheme: record.file_id_scheme,
            file_id_scope: record.file_id_scope,
        }
    }
}

impl From<RecordWire> for Record {
    fn from(record: RecordWire) -> Self {
        Self {
            depth: record.depth,
            name: record.name,
            kind: record.entry_kind,
            flags: record.flags,
            size: record.size,
            alloc: record.alloc,
            mtime: record.mtime,
            mtime_nanos: record.mtime_nanos,
            btime: record.btime,
            btime_nanos: record.btime_nanos,
            file_id: FileId {
                low: record.file_id_low,
                high: record.file_id_high,
            },
            ino: record.ino,
            nlink: record.nlink,
            available: record.available,
            vol: record.vol,
            timestamp_resolution: record.timestamp_resolution,
            file_id_scheme: record.file_id_scheme,
            file_id_scope: record.file_id_scope,
        }
    }
}

#[derive(Serialize)]
struct FooterFrameOut<'a> {
    kind: FrameKind,
    #[serde(flatten)]
    footer: &'a HelperFooter,
}

#[derive(Deserialize)]
struct FooterFrameIn {
    kind: FrameKind,
    #[serde(flatten)]
    footer: HelperFooter,
}

#[derive(Serialize, Deserialize)]
struct FailedFrame {
    kind: FrameKind,
    reason: String,
}

fn invalid(message: impl Into<String>) -> ProtocolError {
    ProtocolError::Invalid(message.into())
}

fn format_crc(crc: u32) -> String {
    format!("crc32:{crc:08x}")
}

/// CRC32 of the session's requested roots, binding a result to them.
pub(crate) fn requested_roots_digest(session: &HelperSession) -> Result<String, ProtocolError> {
    let bytes = serde_json::to_vec(&session.requested_roots)?;
    Ok(format_crc(crc32fast::hash(&bytes)))
}

pub(crate) fn header_frame_line(session: &HelperSession) -> Result<Vec<u8>, ProtocolError> {
    let mut line = serde_json::to_vec(&HeaderFrame {
        kind: FrameKind::Header,
        protocol_version: HELPER_PROTOCOL_VERSION,
        operation: session.operation,
        session_id: session.session_id.clone(),
        store_path: session.store_path.clone(),
        result_path: session.result_path.clone(),
        requested_roots_digest: requested_roots_digest(session)?,
    })?;
    line.push(b'\n');
    Ok(line)
}

/// The exact bytes of one record frame, newline included.
pub(crate) fn record_frame_line(record: &Record) -> Vec<u8> {
    let mut line =
        serde_json::to_vec(&RecordWire::from(record)).expect("record wire is serializable");
    line.push(b'\n');
    line
}

pub(crate) fn footer_frame_line(footer: &HelperFooter) -> Result<Vec<u8>, ProtocolError> {
    let mut line = serde_json::to_vec(&FooterFrameOut {
        kind: FrameKind::Footer,
        footer,
    })?;
    line.push(b'\n');
    Ok(line)
}

fn failed_frame_line(reason: &str) -> Vec<u8> {
    let mut end = reason.len().min(MAX_REASON_BYTES);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    let mut line = serde_json::to_vec(&FailedFrame {
        kind: FrameKind::Failed,
        reason: reason[..end].to_string(),
    })
    .expect("failed frame is serializable");
    line.push(b'\n');
    line
}

/// CRC32 over the record frames' bytes, newlines included.
pub(crate) fn records_content_hash(records: &[Record]) -> String {
    let mut hasher = crc32fast::Hasher::new();
    for record in records {
        hasher.update(&record_frame_line(record));
    }
    format_crc(hasher.finalize())
}

fn record_frame_limit(
    record: &Record,
    line_len: u64,
    limits: &HelperLimits,
) -> Result<(), ProtocolError> {
    if record.depth == 0 {
        if line_len > limits.root_frame_bytes {
            return Err(ProtocolError::Limit {
                what: "root record frame",
                limit: limits.root_frame_bytes,
            });
        }
    } else if line_len > limits.frame_bytes {
        return Err(ProtocolError::Limit {
            what: "record frame",
            limit: limits.frame_bytes,
        });
    }
    Ok(())
}

fn footer_count_limits(footer: &HelperFooter, limits: &HelperLimits) -> Result<(), ProtocolError> {
    if footer.issues.len() > limits.footer_issues
        || footer.counts.issues.len() > limits.footer_issues
    {
        return Err(ProtocolError::Limit {
            what: "footer issues",
            limit: limits.footer_issues as u64,
        });
    }
    if footer.unresolved_roots.len() > limits.unresolved_roots
        || footer.counts.inaccessible_roots.len() > limits.unresolved_roots
    {
        return Err(ProtocolError::Limit {
            what: "unresolved roots",
            limit: limits.unresolved_roots as u64,
        });
    }
    Ok(())
}

/// Helper-side writer of one result file. Every limit the parent enforces is
/// checked here first, so a helper that hits one ends with a `failed` line
/// naming it instead of a result the parent would reject.
pub struct FrameWriter<'a> {
    output: BufWriter<&'a mut File>,
    limits: HelperLimits,
    hasher: crc32fast::Hasher,
    records: u64,
    written: u64,
}

impl<'a> FrameWriter<'a> {
    /// Truncates `file` and writes the header bound to `session`.
    pub fn start(file: &'a mut File, session: &HelperSession) -> Result<Self, ProtocolError> {
        Self::start_with_limits(
            file,
            session,
            HelperLimits::for_operation(session.operation),
        )
    }

    pub(crate) fn start_with_limits(
        file: &'a mut File,
        session: &HelperSession,
        limits: HelperLimits,
    ) -> Result<Self, ProtocolError> {
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        let header = header_frame_line(session)?;
        if header.len() as u64 - 1 > limits.header_bytes {
            return Err(ProtocolError::Limit {
                what: "header",
                limit: limits.header_bytes,
            });
        }
        let mut output = BufWriter::with_capacity(1 << 16, file);
        output.write_all(&header)?;
        Ok(Self {
            output,
            limits,
            hasher: crc32fast::Hasher::new(),
            records: 0,
            written: header.len() as u64,
        })
    }

    pub fn push(&mut self, record: &Record) -> Result<(), ProtocolError> {
        if self.records >= self.limits.records {
            return Err(ProtocolError::Limit {
                what: "record",
                limit: self.limits.records,
            });
        }
        let line = record_frame_line(record);
        record_frame_limit(record, line.len() as u64 - 1, &self.limits)?;
        self.check_file_bytes(line.len())?;
        self.output.write_all(&line)?;
        self.hasher.update(&line);
        self.written += line.len() as u64;
        self.records += 1;
        Ok(())
    }

    /// Writes the integrity footer. `content_hash` and `complete` are filled
    /// in here. A footer over its limits becomes a `failed` line instead.
    pub fn finish(mut self, mut footer: HelperFooter) -> Result<(), ProtocolError> {
        footer.content_hash = format_crc(self.hasher.clone().finalize());
        footer.complete = true;
        let line = match footer_count_limits(&footer, &self.limits)
            .and_then(|()| footer_frame_line(&footer))
            .and_then(|line| {
                if line.len() as u64 - 1 > self.limits.footer_bytes {
                    Err(ProtocolError::Limit {
                        what: "footer",
                        limit: self.limits.footer_bytes,
                    })
                } else {
                    self.check_file_bytes(line.len()).map(|()| line)
                }
            }) {
            Ok(line) => line,
            Err(error) => {
                self.fail(&error.to_string())?;
                return Err(error);
            }
        };
        self.output.write_all(&line)?;
        self.output.flush()?;
        Ok(())
    }

    /// Ends the result with a `failed` line carrying `reason`.
    pub fn fail(mut self, reason: &str) -> Result<(), ProtocolError> {
        self.output.write_all(&failed_frame_line(reason))?;
        self.output.flush()?;
        Ok(())
    }

    fn check_file_bytes(&self, next: usize) -> Result<(), ProtocolError> {
        if self.written + next as u64 > self.limits.file_bytes {
            return Err(ProtocolError::Limit {
                what: "result file bytes",
                limit: self.limits.file_bytes,
            });
        }
        Ok(())
    }
}

/// Incremental ordering, containment and root checks over a record stream.
pub struct RecordValidator<'a> {
    session: &'a HelperSession,
    stack: PathStack,
    previous: Vec<NativeName>,
    has_previous: bool,
    seen_roots: Vec<NativePath>,
}

impl<'a> RecordValidator<'a> {
    pub fn new(session: &'a HelperSession) -> Self {
        Self {
            session,
            stack: PathStack::new(),
            previous: Vec::new(),
            has_previous: false,
            seen_roots: Vec::new(),
        }
    }

    pub fn push(&mut self, record: &Record) -> Result<(), ProtocolError> {
        if usize::from(record.vol) >= self.session.expected_volumes.len() {
            return Err(invalid("record has a foreign volume index"));
        }
        self.stack
            .set(record.depth, &record.name)
            .map_err(|e| invalid(format!("record order: {e}")))?;
        let components = self.stack.components();
        if self.has_previous
            && compare_paths(&self.previous, components)
                .map_err(|e| invalid(format!("record order: {e}")))?
                != std::cmp::Ordering::Less
        {
            return Err(invalid("records are not canonical"));
        }
        let path = self
            .stack
            .path()
            .map_err(|e| invalid(format!("record path: {e}")))?;
        if !self
            .session
            .requested_roots
            .iter()
            .any(|root| native_subtree_contains(root, &path))
        {
            return Err(invalid("record escaped requested roots"));
        }
        if record.depth == 0 {
            if !self.session.requested_roots.contains(&path) {
                return Err(invalid("record root does not match request"));
            }
            if self.seen_roots.contains(&path) {
                return Err(invalid("duplicate requested root"));
            }
            self.seen_roots.push(path);
        }
        self.previous.clear();
        self.previous.extend_from_slice(components);
        self.has_previous = true;
        Ok(())
    }

    pub fn finish(self) -> Result<(), ProtocolError> {
        if self.seen_roots.len() != self.session.requested_roots.len() {
            return Err(invalid("helper omitted a requested root"));
        }
        Ok(())
    }
}

/// The outcome of [`validate_pass`]: the checked footer and the file state
/// that [`publish_pass`] must find unchanged.
#[derive(Debug, Clone)]
pub struct Validated {
    pub footer: HelperFooter,
    file_len: u64,
    modified: SystemTime,
    identity: FileIdentity,
    records: u64,
    file_crc: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileState {
    len: u64,
    modified: SystemTime,
    identity: FileIdentity,
}

fn file_state(file: &File) -> Result<FileState, ProtocolError> {
    let metadata = file.metadata()?;
    let identity =
        identity_of_file(file)?.ok_or_else(|| invalid("helper result has no file identity"))?;
    Ok(FileState {
        len: metadata.len(),
        modified: metadata.modified()?,
        identity,
    })
}

enum LineRead {
    Line,
    Eof,
    TooLong,
    Truncated,
}

/// Reads lines without ever buffering more than the caller's limit + 1 bytes.
struct LineReader<R> {
    inner: R,
    buf: Vec<u8>,
    consumed: u64,
    hasher: crc32fast::Hasher,
}

impl<R: BufRead> LineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            consumed: 0,
            hasher: crc32fast::Hasher::new(),
        }
    }

    /// Reads the next line, newline stripped, holding at most `limit` bytes.
    fn read_line(&mut self, limit: u64) -> io::Result<LineRead> {
        self.buf.clear();
        self.read_more(limit)
    }

    /// Continues the current over-long line up to `limit` bytes in total.
    fn extend_line(&mut self, limit: u64) -> io::Result<LineRead> {
        self.read_more(limit)
    }

    fn read_more(&mut self, limit: u64) -> io::Result<LineRead> {
        let start = self.buf.len();
        let budget = (limit + 1).saturating_sub(start as u64);
        let read = (&mut self.inner)
            .take(budget)
            .read_until(b'\n', &mut self.buf)?;
        self.hasher.update(&self.buf[start..]);
        self.consumed += read as u64;
        if self.buf.is_empty() {
            return Ok(LineRead::Eof);
        }
        if self.buf.last() == Some(&b'\n') {
            self.buf.pop();
            return Ok(LineRead::Line);
        }
        if self.buf.len() as u64 > limit {
            Ok(LineRead::TooLong)
        } else {
            Ok(LineRead::Truncated)
        }
    }

    fn at_eof(&mut self) -> io::Result<bool> {
        Ok(self.inner.fill_buf()?.is_empty())
    }
}

fn parse_version(line: &[u8]) -> Option<u32> {
    let digits = line.strip_prefix(V3_PREFIX)?;
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    std::str::from_utf8(&digits[..end]).ok()?.parse().ok()
}

/// The full session binding (version, operation shape, store, uid, result
/// path, canonical roots), checked before any frame is read.
fn check_session(session: &HelperSession) -> Result<(), ProtocolError> {
    validate_session_binding(
        session,
        &session.session_id,
        &session.store_path,
        session.invoking_uid,
    )
}

fn read_header<R: BufRead>(
    reader: &mut LineReader<R>,
    session: &HelperSession,
    limits: &HelperLimits,
) -> Result<(), ProtocolError> {
    let read = reader.read_line(limits.header_bytes)?;
    if let Some(found) = parse_version(&reader.buf) {
        return Err(ProtocolError::Version { found });
    }
    match read {
        LineRead::Line => {}
        LineRead::Eof => return Err(invalid("helper result is empty")),
        LineRead::TooLong => {
            return Err(ProtocolError::Limit {
                what: "header",
                limit: limits.header_bytes,
            });
        }
        LineRead::Truncated => return Err(invalid("helper result header is incomplete")),
    }
    if !reader.buf.starts_with(HEADER_PREFIX) {
        return Err(invalid("helper result does not start with a header"));
    }
    let header: HeaderFrame = match serde_json::from_slice(&reader.buf) {
        Ok(header) => header,
        Err(error) => {
            if let Ok(probe) = serde_json::from_slice::<VersionProbe>(&reader.buf)
                && probe.protocol_version != HELPER_PROTOCOL_VERSION
            {
                return Err(ProtocolError::Version {
                    found: probe.protocol_version,
                });
            }
            return Err(error.into());
        }
    };
    if header.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(ProtocolError::Version {
            found: header.protocol_version,
        });
    }
    if header.kind != FrameKind::Header {
        return Err(invalid("helper result header has the wrong kind"));
    }
    if header.operation != session.operation {
        return Err(invalid("result operation does not match the session"));
    }
    if header.session_id != session.session_id
        || header.store_path != session.store_path
        || header.result_path != session.result_path
    {
        return Err(invalid("result session binding mismatch"));
    }
    if header.requested_roots_digest != requested_roots_digest(session)? {
        return Err(invalid(
            "result requested roots digest does not match the session",
        ));
    }
    Ok(())
}

struct FrameSummary {
    footer: Option<HelperFooter>,
    records: u64,
    record_crc: u32,
    file_crc: u32,
    consumed: u64,
}

/// Reads every frame of `file` from the start. Records are validated and
/// handed to `on_record`; the terminal line ends the scan.
fn scan_frames(
    file: &mut File,
    session: &HelperSession,
    limits: &HelperLimits,
    parse_footer: bool,
    on_record: &mut dyn FnMut(&Record) -> Result<(), ProtocolError>,
) -> Result<FrameSummary, ProtocolError> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = LineReader::new(BufReader::with_capacity(1 << 16, &mut *file));
    read_header(&mut reader, session, limits)?;
    let record_cap = limits.frame_bytes.max(limits.root_frame_bytes);
    let mut validator = RecordValidator::new(session);
    let mut record_crc = crc32fast::Hasher::new();
    let mut records = 0u64;
    loop {
        let mut read = reader.read_line(record_cap)?;
        let terminal = reader.buf.starts_with(RESULT_FOOTER_PREFIX)
            || reader.buf.starts_with(RESULT_FAILED_PREFIX);
        if matches!(read, LineRead::TooLong) && terminal {
            read = reader.extend_line(limits.footer_bytes)?;
        }
        match read {
            LineRead::Line => {}
            LineRead::Eof => return Err(invalid("helper result ended without a footer")),
            LineRead::Truncated => {
                return Err(invalid("helper result ends in an incomplete frame"));
            }
            LineRead::TooLong if terminal => {
                if reader.buf.starts_with(RESULT_FAILED_PREFIX) {
                    return Err(ProtocolError::HelperFailed(
                        "helper failure reason exceeds the footer limit".into(),
                    ));
                }
                return Err(ProtocolError::Limit {
                    what: "footer",
                    limit: limits.footer_bytes,
                });
            }
            LineRead::TooLong => {
                return Err(ProtocolError::Limit {
                    what: "root record frame",
                    limit: limits.root_frame_bytes,
                });
            }
        }
        let line_len = reader.buf.len() as u64;
        if reader.buf.starts_with(RESULT_FAILED_PREFIX) {
            let failed: FailedFrame = serde_json::from_slice(&reader.buf)?;
            return Err(ProtocolError::from_failed_reason(failed.reason));
        }
        if reader.consumed > limits.file_bytes {
            return Err(ProtocolError::Limit {
                what: "result file bytes",
                limit: limits.file_bytes,
            });
        }
        if reader.buf.starts_with(RECORD_PREFIX) {
            if records >= limits.records {
                return Err(ProtocolError::Limit {
                    what: "record",
                    limit: limits.records,
                });
            }
            let wire: RecordWire = serde_json::from_slice(&reader.buf)?;
            if wire.kind != FrameKind::Record {
                return Err(invalid("record frame has the wrong kind"));
            }
            let record = Record::from(wire);
            record_frame_limit(&record, line_len, limits)?;
            validator.push(&record)?;
            record_crc.update(&reader.buf);
            record_crc.update(b"\n");
            records += 1;
            on_record(&record)?;
            continue;
        }
        if !reader.buf.starts_with(RESULT_FOOTER_PREFIX) {
            return Err(invalid("unknown helper result frame"));
        }
        if line_len > limits.footer_bytes {
            return Err(ProtocolError::Limit {
                what: "footer",
                limit: limits.footer_bytes,
            });
        }
        if !reader.buf.ends_with(RESULT_COMPLETE_SUFFIX) {
            return Err(invalid("helper result footer is not complete"));
        }
        let footer = if parse_footer {
            let frame: FooterFrameIn = serde_json::from_slice(&reader.buf)?;
            if frame.kind != FrameKind::Footer {
                return Err(invalid("footer frame has the wrong kind"));
            }
            Some(frame.footer)
        } else {
            None
        };
        if !reader.at_eof()? {
            return Err(invalid("helper result has data after its footer"));
        }
        validator.finish()?;
        return Ok(FrameSummary {
            footer,
            records,
            record_crc: record_crc.finalize(),
            file_crc: reader.hasher.clone().finalize(),
            consumed: reader.consumed,
        });
    }
}

/// Pass 1: checks the session, file identity and ownership, header, every
/// record frame, limits, footer and CRC32, holding only bounded state.
pub fn validate_pass(file: &mut File, session: &HelperSession) -> Result<Validated, ProtocolError> {
    validate_pass_with_limits(
        file,
        session,
        &HelperLimits::for_operation(session.operation),
    )
}

pub(crate) fn validate_pass_with_limits(
    file: &mut File,
    session: &HelperSession,
    limits: &HelperLimits,
) -> Result<Validated, ProtocolError> {
    check_session(session)?;
    let before = file_state(file)?;
    if session.result_identity.as_ref() != Some(&before.identity) {
        return Err(invalid("helper result file identity changed"));
    }
    if owner_of_file(file)? != session.invoking_uid {
        return Err(invalid("helper result is not owned by the invoking uid"));
    }
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid("helper result is not a regular file"));
    }
    let summary = scan_frames(file, session, limits, true, &mut |_| Ok(()))?;
    let mut footer = summary.footer.expect("pass 1 parses the footer");
    footer_count_limits(&footer, limits)?;
    footer.normalize(summary.records);
    super::check_footer(session, &footer, summary.records)?;
    if footer.content_hash != format_crc(summary.record_crc) {
        return Err(invalid("helper result content hash mismatch"));
    }
    let after = file_state(file)?;
    if after != before || summary.consumed != after.len {
        return Err(invalid("helper result changed while it was validated"));
    }
    Ok(Validated {
        footer,
        file_len: after.len,
        modified: after.modified,
        identity: after.identity,
        records: summary.records,
        file_crc: summary.file_crc,
    })
}

/// Pass 2: streams the records validated by [`validate_pass`] into `push`.
/// It recomputes the CRC32 and count and checks the file's length,
/// modification time and identity before and after; any difference is an
/// error, which the caller must treat as "discard everything pushed".
pub fn publish_pass(
    file: &mut File,
    session: &HelperSession,
    validated: &Validated,
    push: &mut dyn FnMut(&Record) -> Result<(), ProtocolError>,
) -> Result<(), ProtocolError> {
    check_session(session)?;
    let unchanged = |file: &File| -> Result<(), ProtocolError> {
        let state = file_state(file)?;
        if state.len != validated.file_len
            || state.modified != validated.modified
            || state.identity != validated.identity
        {
            return Err(invalid("helper result changed after validation"));
        }
        Ok(())
    };
    unchanged(file)?;
    let limits = HelperLimits::for_operation(session.operation);
    let mut published = 0u64;
    let summary = scan_frames(file, session, &limits, false, &mut |record| {
        published += 1;
        if published > validated.records {
            return Err(invalid("helper result changed after validation"));
        }
        push(record)
    })?;
    if summary.records != validated.records
        || format_crc(summary.record_crc) != validated.footer.content_hash
        || summary.file_crc != validated.file_crc
        || summary.consumed != validated.file_len
    {
        return Err(invalid("helper result changed after validation"));
    }
    unchanged(file)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::elevated::{
        ExpectedVolume, HelperFooter, HelperLimits, HelperOperation, HelperSession, ProtocolError,
        SessionFiles, current_uid, prepare_session,
    };
    use crate::test_support::unix_volume_descriptor;
    use diskdrift_core::measurement::{Envelope, Quality};
    use diskdrift_core::native::{NativeName, NativePath, NativeRoot, RootKind};
    use diskdrift_core::record::{Kind, Record};
    use diskdrift_core::testutil::TestDir;
    use diskdrift_core::walk::{IssueKind, WalkIssue, WalkReport};
    use diskdrift_storage::meta::ScanOptions;
    use std::fs::File;
    use std::io::Write;

    struct Fixture {
        _dir: TestDir,
        session: HelperSession,
        _files: SessionFiles,
    }

    fn fixture(name: &str, operation: HelperOperation, root: &str, roots: &[&str]) -> Fixture {
        let dir = TestDir::new(name);
        let store = dir.dir("store");
        let descriptor = unix_volume_descriptor("volume", "/");
        let (prepared, files) = prepare_session(
            &store,
            operation,
            current_uid(),
            NativeRoot {
                path: NativePath::unix(root.as_bytes().to_vec()),
                root_kind: RootKind::Posix,
                verbatim: false,
            },
            roots
                .iter()
                .map(|root| NativePath::unix(root.as_bytes().to_vec()))
                .collect(),
            vec![ExpectedVolume {
                device: 7,
                key: Some(descriptor.identity.clone()),
                descriptor,
            }],
            ScanOptions {
                stay_on_filesystem: true,
                exclude: Vec::new(),
                lister: "read_dir".into(),
                threads: 1,
                careful: false,
            },
        )
        .unwrap();
        Fixture {
            _dir: dir,
            session: prepared.session,
            _files: files,
        }
    }

    fn record(depth: u16, name: &str, kind: Kind, size: u64) -> Record {
        Record {
            depth,
            name: NativeName::unix(name.as_bytes().to_vec()),
            kind,
            size,
            ..Default::default()
        }
    }

    fn tree(root: &str) -> Vec<Record> {
        vec![
            record(0, root, Kind::Dir, 0),
            record(1, "a", Kind::File, 12345),
            record(1, "b", Kind::Dir, 0),
            record(2, "c", Kind::File, 3),
        ]
    }

    fn footer(session: &HelperSession, records: u64) -> HelperFooter {
        let counts = WalkReport {
            entries: records,
            devices: session.expected_volumes.iter().map(|v| v.device).collect(),
            measurement: Some(Envelope::with_quality(
                "filesystem",
                "scan_root",
                Quality::Observed,
                "test",
            )),
            ..Default::default()
        };
        HelperFooter {
            volumes: session.expected_volumes.clone(),
            allocated_known: counts.allocated_known,
            issues: counts.issues.clone(),
            unresolved_roots: counts.inaccessible_roots.clone(),
            counts,
            quality: Quality::Observed,
            provenance: "test".into(),
            content_hash: String::new(),
            complete: true,
        }
    }

    fn open(session: &HelperSession) -> File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&session.result_path)
            .unwrap()
    }

    fn write_result(session: &HelperSession, records: &[Record]) {
        let mut file = open(session);
        let mut writer = FrameWriter::start(&mut file, session).unwrap();
        for record in records {
            writer.push(record).unwrap();
        }
        writer
            .finish(footer(session, records.len() as u64))
            .unwrap();
    }

    fn write_raw(session: &HelperSession, lines: &[Vec<u8>]) {
        let mut file = open(session);
        file.set_len(0).unwrap();
        for line in lines {
            file.write_all(line).unwrap();
        }
    }

    fn footer_line(session: &HelperSession, records: &[Record]) -> Vec<u8> {
        let mut footer = footer(session, records.len() as u64);
        footer.content_hash = crate::elevated::content_hash(records);
        footer_frame_line(&footer).unwrap()
    }

    fn collect(session: &HelperSession) -> Result<Vec<Record>, ProtocolError> {
        let mut file = open(session);
        let validated = validate_pass(&mut file, session)?;
        let mut records = Vec::new();
        publish_pass(&mut file, session, &validated, &mut |record| {
            records.push(record.clone());
            Ok(())
        })?;
        Ok(records)
    }

    fn validate_with(session: &HelperSession, limits: HelperLimits) -> ProtocolError {
        let mut file = open(session);
        validate_pass_with_limits(&mut file, session, &limits).unwrap_err()
    }

    #[test]
    fn round_trip_full_scan_and_inaccessible_roots() {
        let full = fixture(
            "frames-full",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let records = tree("/scan");
        write_result(&full.session, &records);
        assert_eq!(collect(&full.session).unwrap(), records);

        let partial = fixture(
            "frames-partial",
            HelperOperation::InaccessibleRoots,
            "/scan",
            &["/scan/x", "/scan/y"],
        );
        let mut records = tree("/scan/x");
        records.extend(tree("/scan/y"));
        write_result(&partial.session, &records);
        assert_eq!(collect(&partial.session).unwrap(), records);
    }

    #[test]
    fn v3_artifact_is_a_version_error() {
        let f = fixture("frames-v3", HelperOperation::FullScan, "/scan", &["/scan"]);
        write_raw(
            &f.session,
            &[br#"{"protocolVersion":3,"sessionId":"x","records":[]}"#.to_vec()],
        );
        let error = collect(&f.session).unwrap_err();
        assert!(
            matches!(error, ProtocolError::Version { found: 3 }),
            "{error}"
        );
    }

    #[test]
    fn header_frame_and_footer_limits_reject_before_allocation() {
        let f = fixture(
            "frames-limits",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let session = &f.session;
        let defaults = HelperLimits::for_operation(HelperOperation::FullScan);
        assert_eq!(defaults.frame_bytes, 4096);
        assert_eq!(defaults.header_bytes, 1 << 20);
        assert_eq!(defaults.footer_bytes, 64 << 20);

        // A non-root record line of exactly 4 KiB + 1 byte.
        let root = record(0, "/scan", Kind::Dir, 0);
        let mut child = record(1, "", Kind::File, 1);
        let base = record_frame_line(&child).len() - 1;
        child.name = NativeName::unix(vec![b'n'; 4097 - base]);
        let line = record_frame_line(&child);
        assert_eq!(line.len(), 4097 + 1);
        write_raw(
            session,
            &[
                header_frame_line(session).unwrap(),
                record_frame_line(&root),
                line,
            ],
        );
        let error = collect(session).unwrap_err();
        assert!(
            matches!(
                error,
                ProtocolError::Limit {
                    what: "record frame",
                    limit: 4096
                }
            ),
            "{error}"
        );

        let header = header_frame_line(session).unwrap();
        write_raw(session, std::slice::from_ref(&header));
        let limits = HelperLimits {
            header_bytes: header.len() as u64 - 2,
            ..defaults
        };
        assert!(matches!(
            validate_with(session, limits),
            ProtocolError::Limit { what: "header", .. }
        ));

        let records = vec![root];
        let footer = footer_line(session, &records);
        write_raw(
            session,
            &[header, record_frame_line(&records[0]), footer.clone()],
        );
        let limits = HelperLimits {
            footer_bytes: footer.len() as u64 - 2,
            ..defaults
        };
        assert!(matches!(
            validate_with(session, limits),
            ProtocolError::Limit { what: "footer", .. }
        ));
        // A footer longer than any record frame is still read up to its own limit.
        let root_line = record_frame_line(&records[0]).len() as u64 - 1;
        assert!(footer.len() as u64 - 1 > root_line);
        let limits = HelperLimits {
            frame_bytes: 16,
            root_frame_bytes: root_line,
            ..defaults
        };
        let mut file = open(session);
        validate_pass_with_limits(&mut file, session, &limits).unwrap();
    }

    #[test]
    fn deep_root_path_fits_the_root_frame() {
        // Quotes double under JSON escaping, so this frame exceeds 4 KiB.
        let mut root = String::from("/scan");
        while root.len() < 3000 {
            root.push_str("/q\"q\"q\"");
        }
        root.truncate(3000);
        while root.ends_with('/') {
            root.pop();
        }
        let f = fixture("frames-deep", HelperOperation::FullScan, &root, &[&root]);
        let records = tree(&root);
        assert!(record_frame_line(&records[0]).len() > 4096);
        write_result(&f.session, &records);
        assert_eq!(collect(&f.session).unwrap(), records);

        let limits = HelperLimits {
            root_frame_bytes: 4096,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        assert!(matches!(
            validate_with(&f.session, limits),
            ProtocolError::Limit {
                what: "root record frame",
                ..
            }
        ));
    }

    #[test]
    fn footer_issue_and_unresolved_root_counts_are_limited() {
        let f = fixture(
            "frames-issues",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let session = &f.session;
        let records = vec![record(0, "/scan", Kind::Dir, 0)];
        let issue = WalkIssue {
            kind: IssueKind::PermissionDenied,
            path: "/scan/x".into(),
            message: "denied".into(),
            native_path: NativePath::unix(b"/scan/x".to_vec()),
            os_error_kind: None,
            os_error_code: None,
            volume_key: None,
        };
        let mut many = footer(session, 1);
        many.counts.issues = vec![issue.clone(); 1001];
        many.issues = many.counts.issues.clone();
        many.content_hash = crate::elevated::content_hash(&records);
        write_raw(
            session,
            &[
                header_frame_line(session).unwrap(),
                record_frame_line(&records[0]),
                footer_frame_line(&many).unwrap(),
            ],
        );
        let error = collect(session).unwrap_err();
        assert!(
            matches!(
                error,
                ProtocolError::Limit {
                    what: "footer issues",
                    limit: 1000
                }
            ),
            "{error}"
        );

        let mut unresolved = footer(session, 1);
        unresolved.counts.inaccessible_roots = vec![issue; 3];
        unresolved.unresolved_roots = unresolved.counts.inaccessible_roots.clone();
        unresolved.content_hash = crate::elevated::content_hash(&records);
        write_raw(
            session,
            &[
                header_frame_line(session).unwrap(),
                record_frame_line(&records[0]),
                footer_frame_line(&unresolved).unwrap(),
            ],
        );
        let limits = HelperLimits {
            unresolved_roots: 2,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        assert!(matches!(
            validate_with(session, limits),
            ProtocolError::Limit {
                what: "unresolved roots",
                limit: 2
            }
        ));

        // The helper refuses to write such a footer and fails instead.
        let mut file = open(session);
        let mut writer = FrameWriter::start_with_limits(&mut file, session, limits).unwrap();
        writer.push(&records[0]).unwrap();
        assert!(writer.finish(unresolved).is_err());
        assert!(matches!(
            collect(session).unwrap_err(),
            ProtocolError::HelperFailed(reason) if reason == "unresolved roots limit 2 reached"
        ));
    }

    #[test]
    fn record_count_and_file_limits() {
        let f = fixture(
            "frames-count",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let session = &f.session;
        let mut records = vec![record(0, "/scan", Kind::Dir, 0)];
        for index in 0..5 {
            records.push(record(1, &format!("f{index}"), Kind::File, 1));
        }
        write_result(session, &records);
        let limits = HelperLimits {
            records: 3,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        assert!(matches!(
            validate_with(session, limits),
            ProtocolError::Limit {
                what: "record",
                limit: 3
            }
        ));
        let limits = HelperLimits {
            file_bytes: 1024,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        assert!(matches!(
            validate_with(session, limits),
            ProtocolError::Limit {
                what: "result file bytes",
                limit: 1024
            }
        ));

        let mut file = open(session);
        let limits = HelperLimits {
            records: 3,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        let mut writer = FrameWriter::start_with_limits(&mut file, session, limits).unwrap();
        for record in &records[..3] {
            writer.push(record).unwrap();
        }
        assert!(matches!(
            writer.push(&records[3]),
            Err(ProtocolError::Limit {
                what: "record",
                limit: 3
            })
        ));
        let mut file = open(session);
        let limits = HelperLimits {
            file_bytes: 1024,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        let mut writer = FrameWriter::start_with_limits(&mut file, session, limits).unwrap();
        let overflow = records
            .iter()
            .map(|record| writer.push(record))
            .find_map(Result::err)
            .expect("byte limit reached");
        assert!(matches!(
            overflow,
            ProtocolError::Limit {
                what: "result file bytes",
                limit: 1024
            }
        ));
    }

    #[test]
    fn operation_and_root_binding() {
        // A record frame that would fail to parse proves the binding check runs first.
        let garbage = b"{\"kind\":\"record\",garbage\n".to_vec();

        let f = fixture(
            "frames-binding",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let mut two_roots = f.session.clone();
        two_roots.requested_roots = vec![
            NativePath::unix(b"/scan/a".to_vec()),
            NativePath::unix(b"/scan/b".to_vec()),
        ];
        let header = header_frame_line(&two_roots).unwrap();
        write_raw(&f.session, &[header, garbage.clone()]);
        let error = collect(&two_roots).unwrap_err();
        assert!(error.to_string().contains("full_scan"), "{error}");

        let mut other = f.session.clone();
        other.operation = HelperOperation::InaccessibleRoots;
        let header = header_frame_line(&other).unwrap();
        write_raw(&f.session, &[header, garbage.clone()]);
        let error = collect(&f.session).unwrap_err();
        assert!(error.to_string().contains("operation"), "{error}");

        let mut wrong_digest = f.session.clone();
        wrong_digest.requested_roots = vec![NativePath::unix(b"/elsewhere".to_vec())];
        let header = header_frame_line(&wrong_digest).unwrap();
        write_raw(&f.session, &[header, garbage.clone()]);
        let error = collect(&f.session).unwrap_err();
        assert!(error.to_string().contains("requested roots"), "{error}");

        // Sanity: a matching header is accepted and the garbage frame is reached.
        write_raw(
            &f.session,
            &[header_frame_line(&f.session).unwrap(), garbage],
        );
        let error = collect(&f.session).unwrap_err();
        assert!(matches!(error, ProtocolError::Json(_)), "{error}");
    }

    #[test]
    fn failed_terminal_line_surfaces_the_reason() {
        let f = fixture(
            "frames-failed",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let mut file = open(&f.session);
        let mut writer = FrameWriter::start(&mut file, &f.session).unwrap();
        writer.push(&record(0, "/scan", Kind::Dir, 0)).unwrap();
        writer.fail("record limit 100000000 reached").unwrap();
        assert!(matches!(
            collect(&f.session).unwrap_err(),
            ProtocolError::HelperFailed(reason) if reason == "record limit 100000000 reached"
        ));
    }

    #[test]
    fn pass_two_detects_a_changed_file() {
        let f = fixture(
            "frames-changed",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        let session = &f.session;
        let records = tree("/scan");

        // Appending a byte is caught before any record is published.
        write_result(session, &records);
        let mut file = open(session);
        let validated = validate_pass(&mut file, session).unwrap();
        open(session).write_all_at_end(b"\n");
        let mut pushed = 0;
        assert!(
            publish_pass(&mut file, session, &validated, &mut |_| {
                pushed += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(pushed, 0);

        // A same-length rewrite with the old mtime still fails before Ok.
        write_result(session, &records);
        let mut file = open(session);
        let validated = validate_pass(&mut file, session).unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        let bytes = std::fs::read(&session.result_path).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let changed = text.replacen("12345", "12346", 1);
        assert_ne!(text, changed);
        let mut writer = open(session);
        std::io::Seek::seek(&mut writer, std::io::SeekFrom::Start(0)).unwrap();
        writer.write_all(changed.as_bytes()).unwrap();
        writer.set_modified(modified).unwrap();
        drop(writer);
        let mut seen = Vec::new();
        let result = publish_pass(&mut file, session, &validated, &mut |record| {
            seen.push(record.clone());
            Ok(())
        });
        assert!(result.is_err());
    }

    #[test]
    fn terminal_prefixes_match_platform_constants() {
        use diskdrift_platform::elevation::{
            RESULT_COMPLETE_SUFFIX, RESULT_FAILED_PREFIX, RESULT_FOOTER_PREFIX,
        };
        let f = fixture(
            "frames-prefix",
            HelperOperation::FullScan,
            "/scan",
            &["/scan"],
        );
        write_result(&f.session, &tree("/scan"));
        let bytes = std::fs::read(&f.session.result_path).unwrap();
        let last = bytes[..bytes.len() - 1]
            .rsplit(|byte| *byte == b'\n')
            .next()
            .unwrap();
        assert!(last.starts_with(RESULT_FOOTER_PREFIX));
        assert!(last.ends_with(RESULT_COMPLETE_SUFFIX));
        assert_eq!(bytes.last(), Some(&b'\n'));

        let mut file = open(&f.session);
        let writer = FrameWriter::start(&mut file, &f.session).unwrap();
        writer.fail("stop").unwrap();
        let bytes = std::fs::read(&f.session.result_path).unwrap();
        let last = bytes[..bytes.len() - 1]
            .rsplit(|byte| *byte == b'\n')
            .next()
            .unwrap();
        assert!(last.starts_with(RESULT_FAILED_PREFIX));
    }

    trait AppendExt {
        fn write_all_at_end(self, bytes: &[u8]);
    }

    impl AppendExt for File {
        fn write_all_at_end(mut self, bytes: &[u8]) {
            std::io::Seek::seek(&mut self, std::io::SeekFrom::End(0)).unwrap();
            self.write_all(bytes).unwrap();
        }
    }
}
