//! The parent/helper protocol for elevated read-only scan passes.

use diskdrift_core::measurement::Quality;
use diskdrift_core::native::{NativeName, NativePath, NativeRoot};
use diskdrift_core::paths::{PathStack, compare_paths};
use diskdrift_core::record::{EntryFields, FileId, Record};
use diskdrift_core::walk::{self, ExcludeRules, WalkError, WalkOptions, WalkReport};
use diskdrift_platform::ListerKind;
use diskdrift_storage::Store;
use diskdrift_storage::meta::{ScanOptions, SnapshotMeta, Status, VolumeDescriptor};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub mod frames;

pub use frames::{Validated, publish_pass, validate_pass};

pub const HELPER_PROTOCOL_VERSION: u32 = 4;

const SESSION_SUFFIX: &str = ".session.json";
const RESULT_SUFFIX: &str = ".result.json";

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("invalid elevated helper protocol: {0}")]
    Invalid(String),
    #[error(
        "elevated helper protocol version {found} is not supported (expected {HELPER_PROTOCOL_VERSION})"
    )]
    Version { found: u32 },
    #[error("{what} limit {limit} reached")]
    Limit { what: &'static str, limit: u64 },
    #[error("elevated helper failed: {0}")]
    HelperFailed(String),
    /// The result's volume table or device list differs from the session's.
    /// `extra`: only devices the session does not have were added (a volume
    /// was mounted meanwhile); otherwise a session volume is missing or changed.
    #[error("{}", volume_mismatch_text(*extra))]
    VolumeMismatch { extra: bool },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

fn volume_mismatch_text(extra: bool) -> &'static str {
    if extra {
        "the helper saw a volume that is not in the session"
    } else {
        "the helper's volumes differ from the session's"
    }
}

impl ProtocolError {
    /// The parent's error for a helper's `failed` line; a volume mismatch
    /// keeps its type across the process boundary.
    pub(crate) fn from_failed_reason(reason: String) -> Self {
        for extra in [true, false] {
            if reason == volume_mismatch_text(extra) {
                return ProtocolError::VolumeMismatch { extra };
            }
        }
        ProtocolError::HelperFailed(reason)
    }
}

/// What an elevated helper session walks.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum HelperOperation {
    /// The whole original root, as the one requested root.
    FullScan,
    /// Inaccessible subroots of a saved partial snapshot.
    InaccessibleRoots,
}

/// Per-operation bounds on a helper result, enforced by the helper before it
/// writes and by the parent before it allocates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperLimits {
    pub header_bytes: u64,
    pub footer_bytes: u64,
    pub frame_bytes: u64,
    /// A requested root's own record carries its full absolute path.
    pub root_frame_bytes: u64,
    pub records: u64,
    pub file_bytes: u64,
    pub footer_issues: usize,
    pub unresolved_roots: usize,
}

impl HelperLimits {
    /// Average frame budget per record for the result-file byte limit.
    pub const BYTES_PER_RECORD: u64 = 512;

    pub fn for_operation(op: HelperOperation) -> Self {
        let records = match op {
            HelperOperation::InaccessibleRoots => 10_000_000,
            HelperOperation::FullScan => 100_000_000,
        };
        Self {
            header_bytes: 1 << 20,
            footer_bytes: 64 << 20,
            frame_bytes: 4 << 10,
            root_frame_bytes: 128 << 10,
            records,
            file_bytes: records * Self::BYTES_PER_RECORD,
            footer_issues: 1000,
            unresolved_roots: 100_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedVolume {
    pub device: u64,
    pub key: Option<NativePath>,
    pub descriptor: VolumeDescriptor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperSession {
    pub protocol_version: u32,
    pub operation: HelperOperation,
    pub session_id: String,
    pub store_path: PathBuf,
    pub invoking_uid: u64,
    pub original_root: NativeRoot,
    pub requested_roots: Vec<NativePath>,
    pub result_path: PathBuf,
    pub result_identity: Option<FileIdentity>,
    pub expected_volumes: Vec<ExpectedVolume>,
    pub options: ScanOptions,
}

#[derive(Debug, Clone)]
pub struct PreparedHelperSession {
    pub session: HelperSession,
    pub session_path: PathBuf,
    pub result_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HelperResult {
    pub protocol_version: u32,
    pub session_id: String,
    pub store_path: PathBuf,
    pub result_path: PathBuf,
    pub records: Vec<Record>,
    pub volumes: Vec<ExpectedVolume>,
    pub counts: WalkReport,
    pub allocated_known: u64,
    pub issues: Vec<diskdrift_core::walk::WalkIssue>,
    pub unresolved_roots: Vec<diskdrift_core::walk::WalkIssue>,
    pub quality: Quality,
    pub provenance: String,
    pub content_hash: String,
    pub complete: bool,
}

/// The integrity footer that ends a complete helper result.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HelperFooter {
    pub volumes: Vec<ExpectedVolume>,
    pub counts: WalkReport,
    pub allocated_known: u64,
    pub issues: Vec<diskdrift_core::walk::WalkIssue>,
    pub unresolved_roots: Vec<diskdrift_core::walk::WalkIssue>,
    pub quality: Quality,
    pub provenance: String,
    pub content_hash: String,
    pub complete: bool,
}

impl HelperFooter {
    /// A footer for `counts`; [`frames::FrameWriter::finish`] fills in the
    /// content hash and completion marker.
    pub fn from_counts(
        volumes: Vec<ExpectedVolume>,
        counts: WalkReport,
        quality: Quality,
        provenance: String,
    ) -> Self {
        Self {
            issues: counts.issues.clone(),
            unresolved_roots: counts.inaccessible_roots.clone(),
            allocated_known: counts.allocated_known,
            volumes,
            counts,
            quality,
            provenance,
            content_hash: String::new(),
            complete: false,
        }
    }

    /// Restores what `WalkReport`'s wire form leaves out: unknown-quality
    /// reports omit their entry count, and `allocated_known` is never
    /// serialized inside the report.
    fn normalize(&mut self, records: u64) {
        if self.counts.entries == 0 && records > 0 {
            self.counts.entries = records;
        }
        self.counts.allocated_known = self.allocated_known;
    }
}

impl HelperResult {
    pub fn new(
        session: &HelperSession,
        records: Vec<Record>,
        volumes: Vec<ExpectedVolume>,
        counts: WalkReport,
        quality: Quality,
        provenance: impl Into<String>,
    ) -> Self {
        let mut footer = HelperFooter::from_counts(volumes, counts, quality, provenance.into());
        footer.content_hash = content_hash(&records);
        footer.complete = true;
        Self::from_footer(session, footer, records)
    }

    /// Builds a result from a validated footer and its records.
    pub fn from_footer(
        session: &HelperSession,
        footer: HelperFooter,
        records: Vec<Record>,
    ) -> Self {
        Self {
            protocol_version: HELPER_PROTOCOL_VERSION,
            session_id: session.session_id.clone(),
            store_path: session.store_path.clone(),
            result_path: session.result_path.clone(),
            records,
            volumes: footer.volumes,
            counts: footer.counts,
            allocated_known: footer.allocated_known,
            issues: footer.issues,
            unresolved_roots: footer.unresolved_roots,
            quality: footer.quality,
            provenance: footer.provenance,
            content_hash: footer.content_hash,
            complete: footer.complete,
        }
    }

    fn footer(&self) -> HelperFooter {
        HelperFooter {
            volumes: self.volumes.clone(),
            counts: self.counts.clone(),
            allocated_known: self.allocated_known,
            issues: self.issues.clone(),
            unresolved_roots: self.unresolved_roots.clone(),
            quality: self.quality,
            provenance: self.provenance.clone(),
            content_hash: self.content_hash.clone(),
            complete: self.complete,
        }
    }
}

/// The v4 content hash: CRC32 over the records' frame lines.
pub fn content_hash(records: &[Record]) -> String {
    frames::records_content_hash(records)
}

/// Replaces exact inaccessible subtrees in a partial canonical stream with the
/// validated helper stream. The caller owns aggregate/report recomputation and
/// store publication; this function only enforces stream shape and ordering.
pub fn merge_records(
    partial: &[Record],
    helper: &[Record],
    requested_roots: &[NativePath],
) -> Result<Vec<Record>, ProtocolError> {
    let mut merged = Vec::<(Vec<NativeName>, Record)>::new();
    for (components, record) in record_components(partial)? {
        let path = diskdrift_core::paths::join_components(&components)
            .map_err(|e| ProtocolError::Invalid(format!("merge record path: {e}")))?;
        if requested_roots
            .iter()
            .any(|root| native_subtree_contains(root, &path))
        {
            continue;
        }
        merged.push((components, record));
    }
    for (components, record) in record_components(helper)? {
        merged.push((components, record));
    }
    merged.sort_by(|left, right| {
        compare_paths(&left.0, &right.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    if merged
        .windows(2)
        .any(|pair| compare_paths(&pair[0].0, &pair[1].0).ok() == Some(std::cmp::Ordering::Equal))
    {
        return Err(ProtocolError::Invalid(
            "merged records contain duplicate paths".into(),
        ));
    }
    Ok(merged.into_iter().map(|(_, record)| record).collect())
}

#[derive(Debug, Clone, PartialEq)]
pub struct SupersedeOutcome {
    pub source_id: u64,
    pub snapshot: SnapshotMeta,
    pub source_removed: bool,
}

#[derive(Debug)]
pub struct ElevatedLaunch {
    pub prepared: PreparedHelperSession,
    /// Removes the session and result files when dropped; keep it until the
    /// result has been merged.
    pub files: SessionFiles,
    pub outcome: diskdrift_platform::elevation::ElevationLaunch,
}

/// Creates the parent-owned helper session for a saved partial snapshot and
/// delegates authorization/launching to the platform boundary.
pub fn start_rescan(
    store_path: &Path,
    partial_id: u64,
    executable: PathBuf,
    consent: diskdrift_platform::elevation::ElevationConsent,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ElevatedLaunch, ProtocolError> {
    let store = Store::open(store_path).map_err(storage_protocol_error)?;
    let source = store.get(partial_id).map_err(storage_protocol_error)?;
    if source.status != Status::Partial {
        return Err(ProtocolError::Invalid(
            "elevated re-scan source is not partial".into(),
        ));
    }
    let counts = source
        .counts
        .as_ref()
        .ok_or_else(|| ProtocolError::Invalid("partial snapshot has no walk counts".into()))?;
    let original_root = source
        .root_native
        .clone()
        .ok_or_else(|| ProtocolError::Invalid("partial snapshot has no native root".into()))?;
    let requested_roots = counts
        .inaccessible_roots
        .iter()
        .map(|issue| issue.native_path.clone())
        .collect::<Vec<_>>();
    let expected_volumes = counts
        .devices
        .iter()
        .copied()
        .zip(&source.volumes)
        .map(|(device, descriptor)| ExpectedVolume {
            device,
            key: Some(descriptor.identity.clone()),
            descriptor: descriptor.clone(),
        })
        .collect::<Vec<_>>();
    let (prepared, files) = prepare_session(
        store_path,
        HelperOperation::InaccessibleRoots,
        current_uid(),
        original_root,
        requested_roots,
        expected_volumes,
        source.options.clone(),
    )?;
    let request = diskdrift_platform::elevation::ElevationRequest {
        executable,
        store_path: prepared.session.store_path.clone(),
        session_id: prepared.session.session_id.clone(),
        session_path: prepared.session_path.clone(),
        result_path: prepared.result_path.clone(),
    };
    let launcher = diskdrift_platform::elevation::default_elevation_launcher();
    let outcome = launcher
        .launch(&request, consent, is_cancelled)
        .map_err(|error| ProtocolError::Invalid(error.to_string()))?;
    Ok(ElevatedLaunch {
        prepared,
        files,
        outcome,
    })
}

/// Publishes a merged full snapshot through the ordinary immutable writer and
/// removes the source partial only after publication succeeds.
pub fn supersede_partial(
    store_path: &Path,
    partial_id: u64,
    session: &HelperSession,
    result: &HelperResult,
    finished_at: String,
) -> Result<SupersedeOutcome, ProtocolError> {
    validate_result(session, result, &session.result_path)?;
    let store = Store::open(store_path).map_err(storage_protocol_error)?;
    let (lock, _) = store.lock().map_err(storage_protocol_error)?;
    let source = store.get(partial_id).map_err(storage_protocol_error)?;
    if source.status != Status::Partial {
        return Err(ProtocolError::Invalid(
            "elevated re-scan source is not partial".into(),
        ));
    }
    if source.volumes
        != result
            .volumes
            .iter()
            .map(|volume| volume.descriptor.clone())
            .collect::<Vec<_>>()
    {
        return Err(ProtocolError::Invalid(
            "helper volume table does not match the source snapshot".into(),
        ));
    }
    if source.root_native.as_ref() != Some(&session.original_root)
        || source.options != session.options
    {
        return Err(ProtocolError::Invalid(
            "helper session does not match the source snapshot".into(),
        ));
    }
    let source_roots = source
        .counts
        .as_ref()
        .map(|counts| {
            counts
                .inaccessible_roots
                .iter()
                .map(|issue| &issue.native_path)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if session.requested_roots.iter().any(|requested| {
        !source_roots
            .iter()
            .any(|root| native_subtree_contains(root, requested))
    }) {
        return Err(ProtocolError::Invalid(
            "helper requested a root absent from the source snapshot".into(),
        ));
    }
    let partial = store
        .records(source.id)
        .map_err(storage_protocol_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage_protocol_error)?;
    let mut merged = merge_records(&partial, &result.records, &session.requested_roots)?;
    normalize_hardlinks(&mut merged);
    let counts = merged_report(&merged, &source, result, &session.requested_roots);

    let mut template = source.clone();
    template.id = 0;
    template.name = unique_supersede_name(&store, &source.name)?;
    template.status = Status::InProgress;
    template.counts = None;
    template.storage = Default::default();
    template.error = None;
    let mut writer = store
        .begin(lock, template, None)
        .map_err(storage_protocol_error)?;
    for record in &merged {
        writer.push(record).map_err(storage_protocol_error)?;
    }
    let (snapshot, _) = writer
        .commit_and_rebase(counts, None, finished_at)
        .map_err(storage_protocol_error)?;

    let (lock, _) = store.lock().map_err(storage_protocol_error)?;
    let source_removed = store.remove(&lock, source.id).is_ok();
    Ok(SupersedeOutcome {
        source_id: source.id,
        snapshot,
        source_removed,
    })
}

fn storage_protocol_error(error: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::Invalid(format!("storage: {error}"))
}

fn unique_supersede_name(store: &Store, source: &str) -> Result<String, ProtocolError> {
    let base = format!("{source}-elevated");
    let names = store
        .list()
        .map_err(storage_protocol_error)?
        .into_iter()
        .map(|meta| meta.name)
        .collect::<std::collections::HashSet<_>>();
    if !names.contains(&base) {
        return Ok(base);
    }
    for suffix in 2..=1000 {
        let candidate = format!("{base}-{suffix}");
        if !names.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Err(ProtocolError::Invalid(
        "could not allocate a superseding snapshot name".into(),
    ))
}

fn merged_report(
    records: &[Record],
    source: &SnapshotMeta,
    helper: &HelperResult,
    requested_roots: &[NativePath],
) -> WalkReport {
    let source_issue_count = source
        .counts
        .as_ref()
        .map(|counts| counts.issue_count)
        .unwrap_or_default();
    let mut report = WalkReport {
        evidence_version: Some(diskdrift_core::walk::WALK_EVIDENCE_VERSION),
        devices: source
            .counts
            .as_ref()
            .map(|counts| counts.devices.clone())
            .unwrap_or_default(),
        ..Default::default()
    };
    let mut hardlinks = std::collections::HashSet::new();
    for record in records {
        report.entries += 1;
        match record.kind {
            diskdrift_core::record::Kind::File => report.files += 1,
            diskdrift_core::record::Kind::Dir => report.dirs += 1,
            diskdrift_core::record::Kind::Symlink => report.symlinks += 1,
            diskdrift_core::record::Kind::Other => report.others += 1,
        }
        report.logical_bytes += record.counted_size();
        report.allocated_bytes += record.counted_alloc();
        report.allocated_known += u64::from(record.available.contains(EntryFields::ALLOCATED_SIZE));
        report.hardlink_duplicates +=
            u64::from(record.has(diskdrift_core::record::flags::HARDLINK_DUP));
        report.inaccessible_dirs +=
            u64::from(record.has(diskdrift_core::record::flags::INACCESSIBLE));
        report.stat_errors += u64::from(record.has(diskdrift_core::record::flags::STAT_ERROR));
        if record.kind != diskdrift_core::record::Kind::Dir
            && record.nlink > 1
            && record.file_id != FileId::ZERO
        {
            hardlinks.insert((record.vol, record.file_id));
        }
    }
    report.hardlink_inodes = hardlinks.len() as u64;
    report.issues = source
        .counts
        .as_ref()
        .map(|counts| counts.issues.clone())
        .unwrap_or_default();
    report
        .issues
        .retain(|issue| !issue_in_roots(issue, requested_roots));
    let removed_source_issues = source
        .counts
        .as_ref()
        .map(|counts| {
            counts
                .issues
                .iter()
                .filter(|issue| issue_in_roots(issue, requested_roots))
                .count() as u64
        })
        .unwrap_or_default();
    report.inaccessible_roots = source
        .counts
        .as_ref()
        .map(|counts| counts.inaccessible_roots.clone())
        .unwrap_or_default();
    report
        .inaccessible_roots
        .retain(|issue| !issue_in_roots(issue, requested_roots));
    report.issues.extend(helper.issues.clone());
    report
        .inaccessible_roots
        .extend(helper.unresolved_roots.clone());
    report.issue_count = source_issue_count
        .saturating_sub(removed_source_issues)
        .saturating_add(helper.counts.issue_count);
    report.measurement = Some(diskdrift_core::measurement::Envelope::with_quality(
        "filesystem",
        "scan_root",
        helper.quality,
        helper.provenance.clone(),
    ));
    report
}

fn normalize_hardlinks(records: &mut [Record]) {
    let mut seen = std::collections::HashSet::new();
    for record in records {
        if record.kind == diskdrift_core::record::Kind::Dir
            || record.nlink <= 1
            || record.file_id == FileId::ZERO
        {
            continue;
        }
        record.flags &= !diskdrift_core::record::flags::HARDLINK_DUP;
        if !seen.insert((record.vol, record.file_id)) {
            record.flags |= diskdrift_core::record::flags::HARDLINK_DUP;
        }
    }
}

fn issue_in_roots(issue: &diskdrift_core::walk::WalkIssue, roots: &[NativePath]) -> bool {
    roots
        .iter()
        .any(|root| native_subtree_contains(root, &issue.native_path))
}

fn record_components(records: &[Record]) -> Result<Vec<(Vec<NativeName>, Record)>, ProtocolError> {
    let mut stack = PathStack::new();
    let mut out = Vec::with_capacity(records.len());
    for record in records {
        stack
            .set(record.depth, &record.name)
            .map_err(|e| ProtocolError::Invalid(format!("merge record order: {e}")))?;
        out.push((stack.components().to_vec(), record.clone()));
    }
    Ok(out)
}

pub fn current_uid() -> u64 {
    #[cfg(unix)]
    {
        // The helper may run as root, but the session is always bound to the
        // unprivileged process that created its files.
        unsafe { libc::geteuid() as u64 }
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        {
            current_windows_user().unwrap_or(u64::MAX)
        }
        #[cfg(not(windows))]
        {
            u64::MAX
        }
    }
}

pub fn file_owner(path: &Path) -> io::Result<u64> {
    let file = open_control_for_helper(path)?;
    owner_of_file(&file)
}

fn owner_of_file(file: &File) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.uid() as u64)
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
            use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
            use windows_sys::Win32::Security::{
                OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            };

            let mut owner: PSID = std::ptr::null_mut();
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let error = unsafe {
                GetSecurityInfo(
                    file.as_raw_handle() as HANDLE,
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    &mut owner,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut descriptor,
                )
            };
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let result = windows_sid_hash(owner);
            unsafe {
                let _ = LocalFree(descriptor as HLOCAL);
            }
            result
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file ownership is not implemented on this platform",
            ))
        }
    }
}

fn identity_of_file(file: &File) -> io::Result<Option<FileIdentity>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok(Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }))
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            let mut metadata = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut metadata) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Some(FileIdentity {
                device: u64::from(metadata.dwVolumeSerialNumber),
                inode: u64::from(metadata.nFileIndexHigh) << 32 | u64::from(metadata.nFileIndexLow),
            }))
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file identity is not implemented on this platform",
            ))
        }
    }
}

#[cfg(windows)]
fn current_windows_user() -> io::Result<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        let mut required = 0;
        unsafe {
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut required);
        }
        if required == 0 {
            return Err(io::Error::last_os_error());
        }
        let words = (required as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buffer = vec![0u64; words];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        windows_sid_hash(token_user.User.Sid)
    })();
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

#[cfg(windows)]
fn windows_sid_hash(sid: windows_sys::Win32::Security::PSID) -> io::Result<u64> {
    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

    if sid.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows owner SID is null",
        ));
    }
    let mut text = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = unsafe {
        let mut length = 0;
        while *text.add(length) != 0 {
            length += 1;
        }
        let mut hash = 0xcbf29ce484222325u64;
        for unit in std::slice::from_raw_parts(text, length) {
            hash ^= u64::from(*unit);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    };
    unsafe {
        let _ = LocalFree(text as HLOCAL);
    }
    Ok(result)
}

fn session_path(store_path: &Path, session_id: &str) -> PathBuf {
    store_path
        .join("helper")
        .join(format!("{session_id}{SESSION_SUFFIX}"))
}

fn result_path(store_path: &Path, session_id: &str) -> PathBuf {
    store_path
        .join("helper")
        .join(format!("{session_id}{RESULT_SUFFIX}"))
}

fn valid_session_id(session_id: &str) -> bool {
    session_id.len() == 32 && session_id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Owns one attempt's `<store>/helper/<id>.*` files and removes them when
/// dropped, on success, error and unwind alike.
#[derive(Debug)]
pub struct SessionFiles {
    store_path: PathBuf,
    id: String,
}

impl SessionFiles {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Removes the session file and keeps the result being read: a re-run of
    /// the helper command then fails with "invalid or expired session"
    /// instead of truncating the result. The result goes on drop.
    pub fn expire_session(&self) -> io::Result<()> {
        match std::fs::remove_file(session_path(&self.store_path, &self.id)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Drop for SessionFiles {
    fn drop(&mut self) {
        if let Err(error) = remove_session(&self.store_path, &self.id) {
            tracing::warn!(session = %self.id, %error, "could not remove elevated helper session files");
        }
    }
}

/// Removes a session's session and result files; missing files are fine.
pub fn remove_session(store_path: &Path, session_id: &str) -> io::Result<()> {
    if !valid_session_id(session_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid helper session id",
        ));
    }
    for path in [
        session_path(store_path, session_id),
        result_path(store_path, session_id),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Checks the operation's root shape: a `full_scan` requests exactly its
/// original root.
pub(crate) fn validate_operation_roots(session: &HelperSession) -> Result<(), ProtocolError> {
    if session.operation == HelperOperation::FullScan
        && session.requested_roots != [session.original_root.path.clone()]
    {
        return Err(ProtocolError::Invalid(
            "a full_scan session must request exactly its original root".into(),
        ));
    }
    Ok(())
}

pub fn prepare_session(
    store_path: &Path,
    operation: HelperOperation,
    invoking_uid: u64,
    original_root: NativeRoot,
    requested_roots: Vec<NativePath>,
    expected_volumes: Vec<ExpectedVolume>,
    options: ScanOptions,
) -> Result<(PreparedHelperSession, SessionFiles), ProtocolError> {
    let store_path = store_path
        .canonicalize()
        .map_err(|e| ProtocolError::Invalid(format!("store path: {e}")))?;
    if !store_path.is_dir() {
        return Err(ProtocolError::Invalid(
            "store path is not a directory".into(),
        ));
    }
    original_root
        .validate()
        .map_err(|e| ProtocolError::Invalid(format!("original root: {e}")))?;
    let requested_roots = normalize_requested_roots(&original_root.path, requested_roots)?;
    validate_volumes(&expected_volumes)?;

    let helper_dir = store_path.join("helper");
    std::fs::create_dir_all(&helper_dir)?;
    if !std::fs::symlink_metadata(&helper_dir)?.file_type().is_dir() {
        return Err(ProtocolError::Invalid(
            "helper path is not a directory".into(),
        ));
    }

    for _ in 0..16 {
        let session_id = format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..));
        let session_path = session_path(&store_path, &session_id);
        let result_path = result_path(&store_path, &session_id);
        let result_file = match OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&result_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        // Until the session file exists, only the result file is ours to remove.
        let session = (|| {
            result_file.sync_all()?;
            if owner_of_file(&result_file)? != invoking_uid {
                return Err(ProtocolError::Invalid(
                    "pre-created result file is not parent-owned".into(),
                ));
            }
            let session = HelperSession {
                protocol_version: HELPER_PROTOCOL_VERSION,
                operation,
                session_id: session_id.clone(),
                store_path: store_path.clone(),
                invoking_uid,
                original_root: original_root.clone(),
                requested_roots: requested_roots.clone(),
                result_path: result_path.clone(),
                result_identity: identity_of_file(&result_file)?,
                expected_volumes: expected_volumes.clone(),
                options: options.clone(),
            };
            validate_operation_roots(&session)?;
            Ok(session)
        })();
        let session = match session {
            Ok(session) => session,
            Err(error) => {
                let _ = std::fs::remove_file(&result_path);
                return Err(error);
            }
        };
        let mut session_file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&session_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&result_path);
                continue;
            }
            Err(error) => {
                let _ = std::fs::remove_file(&result_path);
                return Err(error.into());
            }
        };
        let files = SessionFiles {
            store_path: store_path.clone(),
            id: session_id,
        };
        let session_bytes = serde_json::to_vec_pretty(&session)?;
        session_file.write_all(&session_bytes)?;
        session_file.sync_all()?;
        return Ok((
            PreparedHelperSession {
                session,
                session_path,
                result_path,
            },
            files,
        ));
    }
    Err(ProtocolError::Invalid(
        "could not allocate a session id".into(),
    ))
}

fn normalize_requested_roots(
    original_root: &NativePath,
    mut roots: Vec<NativePath>,
) -> Result<Vec<NativePath>, ProtocolError> {
    if roots.is_empty() {
        return Err(ProtocolError::Invalid("no requested roots".into()));
    }
    if roots
        .iter()
        .any(|root| !native_subtree_contains(original_root, root))
    {
        return Err(ProtocolError::Invalid(
            "requested root is outside the original root".into(),
        ));
    }
    // The walker and record validator use exact native component ordering. Case
    // folding is only for containment and alias handling, never for ordering.
    roots.sort();
    let mut result: Vec<_> = roots
        .iter()
        .enumerate()
        .filter(|(index, root)| {
            !roots.iter().enumerate().any(|(other_index, parent)| {
                other_index != *index
                    && native_subtree_contains(parent, root)
                    && (!native_identity_equal(parent, root) || other_index < *index)
            })
        })
        .map(|(_, root)| root.clone())
        .collect();
    result.sort();
    Ok(result)
}

pub fn native_subtree_contains(original: &NativePath, requested: &NativePath) -> bool {
    if !native_is_absolute(original)
        || !native_is_absolute(requested)
        || native_has_navigation(original)
        || native_has_navigation(requested)
    {
        return false;
    }
    match (original, requested) {
        (NativePath::Unix(original), NativePath::Unix(requested)) => {
            path_parts_unix(original)
                .iter()
                .zip(path_parts_unix(requested).iter())
                .all(|(left, right)| left == right)
                && path_parts_unix(original).len() <= path_parts_unix(requested).len()
        }
        (NativePath::Windows(original), NativePath::Windows(requested)) => {
            let original = windows_parts(original);
            let requested = windows_parts(requested);
            original.len() <= requested.len()
                && original
                    .iter()
                    .zip(&requested)
                    .all(|(left, right)| left == right)
        }
        _ => false,
    }
}

fn native_is_absolute(path: &NativePath) -> bool {
    match path {
        NativePath::Unix(path) => path.first() == Some(&b'/'),
        NativePath::Windows(path) => {
            let path = normalize_windows(path);
            path.starts_with(&[b'\\' as u16, b'\\' as u16])
                || (path.len() >= 3
                    && path[1] == b':' as u16
                    && path[2] == b'\\' as u16
                    && (b'A' as u16..=b'Z' as u16).contains(&windows_upper(path[0])))
        }
    }
}

fn native_has_navigation(path: &NativePath) -> bool {
    match path {
        NativePath::Unix(path) => path_parts_unix(path)
            .iter()
            .any(|part| matches!(*part, b"." | b"..")),
        NativePath::Windows(path) => windows_parts(path).iter().any(|part| {
            (part.len() == 1 && part[0] == b'.' as u16)
                || (part.len() == 2 && part[0] == b'.' as u16 && part[1] == b'.' as u16)
        }),
    }
}

fn path_parts_unix(path: &[u8]) -> Vec<&[u8]> {
    path.split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
        .collect()
}

fn normalize_windows(path: &[u16]) -> Vec<u16> {
    let mut path: Vec<u16> = path
        .iter()
        .map(|unit| {
            if *unit == b'/' as u16 {
                b'\\' as u16
            } else {
                *unit
            }
        })
        .collect();
    let verbatim = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let unc = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if starts_windows(&path, &unc) {
        path = [vec![b'\\' as u16, b'\\' as u16], path[unc.len()..].to_vec()].concat();
    } else if starts_windows(&path, &verbatim) {
        path = path[verbatim.len()..].to_vec();
    }
    path.into_iter().map(windows_lower).collect()
}

fn starts_windows(path: &[u16], prefix: &[u16]) -> bool {
    path.get(..prefix.len()).is_some_and(|head| {
        head.iter()
            .zip(prefix)
            .all(|(left, right)| windows_lower(*left) == windows_lower(*right))
    })
}

fn windows_lower(unit: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&unit) {
        unit + b'a' as u16 - b'A' as u16
    } else {
        unit
    }
}

fn windows_upper(unit: u16) -> u16 {
    if (b'a' as u16..=b'z' as u16).contains(&unit) {
        unit - b'a' as u16 + b'A' as u16
    } else {
        unit
    }
}

fn windows_parts(path: &[u16]) -> Vec<Vec<u16>> {
    let mut normalized = normalize_windows(path);
    while normalized.last() == Some(&(b'\\' as u16)) {
        normalized.pop();
    }
    normalized
        .split(|unit| *unit == b'\\' as u16)
        .filter(|part| !part.is_empty())
        .map(<[u16]>::to_vec)
        .collect()
}

fn validate_volumes(volumes: &[ExpectedVolume]) -> Result<(), ProtocolError> {
    for (index, volume) in volumes.iter().enumerate() {
        if volume.descriptor.index as usize != index {
            return Err(ProtocolError::Invalid(
                "volume descriptors are not ordered".into(),
            ));
        }
        volume
            .descriptor
            .validate()
            .map_err(|e| ProtocolError::Invalid(format!("volume descriptor: {e}")))?;
    }
    Ok(())
}

fn validate_observed_layout(
    layout: &diskdrift_platform::ScanLayout,
    device: u64,
    expected: &[ExpectedVolume],
) -> Result<(), ProtocolError> {
    let Some(observed_identity) = layout
        .root_volume_identity
        .as_ref()
        .or(layout.windows_identity.as_ref())
    else {
        return Ok(());
    };
    let expected = expected
        .iter()
        .find(|volume| volume.device == device)
        .ok_or_else(|| ProtocolError::Invalid("helper root is on an unexpected volume".into()))?;
    if !native_identity_equal(observed_identity, &expected.descriptor.identity) {
        return Err(ProtocolError::Invalid(
            "helper observed a different Windows volume identity".into(),
        ));
    }
    if let Some(observed_mount) = &layout.windows_mount_key
        && !native_identity_equal(observed_mount, &expected.descriptor.mount_key)
    {
        return Err(ProtocolError::Invalid(
            "helper observed a different Windows mount identity".into(),
        ));
    }
    Ok(())
}

fn validate_runtime_paths(
    session: &HelperSession,
) -> Result<Vec<(NativePath, PathBuf)>, ProtocolError> {
    let original = diskdrift_platform::path_from_native(&session.original_root.path)
        .map_err(|e| ProtocolError::Invalid(format!("original root: {e}")))?;
    let original_canonical = original
        .canonicalize()
        .map_err(|e| ProtocolError::Invalid(format!("original root changed: {e}")))?;
    let original_native = diskdrift_platform::native_path(original_canonical.as_os_str());
    if !native_identity_equal(&original_native, &session.original_root.path) {
        return Err(ProtocolError::Invalid(
            "original root resolves through a different path".into(),
        ));
    }
    let mut roots = Vec::with_capacity(session.requested_roots.len());
    for requested in &session.requested_roots {
        let path = diskdrift_platform::path_from_native(requested)
            .map_err(|e| ProtocolError::Invalid(format!("requested root: {e}")))?;
        let canonical = path
            .canonicalize()
            .map_err(|e| ProtocolError::Invalid(format!("requested root changed: {e}")))?;
        let canonical_native = diskdrift_platform::native_path(canonical.as_os_str());
        if !native_identity_equal(&canonical_native, requested)
            || !native_subtree_contains(&original_native, &canonical_native)
        {
            return Err(ProtocolError::Invalid(
                "requested root resolves outside the original root".into(),
            ));
        }
        roots.push((requested.clone(), canonical));
    }
    Ok(roots)
}

fn native_identity_equal(left: &NativePath, right: &NativePath) -> bool {
    match (left, right) {
        (NativePath::Unix(left), NativePath::Unix(right)) => left == right,
        (NativePath::Windows(left), NativePath::Windows(right)) => {
            normalize_windows(left) == normalize_windows(right)
        }
        _ => false,
    }
}

pub fn validate_session_binding(
    session: &HelperSession,
    session_id: &str,
    store_path: &Path,
    invoking_uid: u64,
) -> Result<(), ProtocolError> {
    if session.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(ProtocolError::Version {
            found: session.protocol_version,
        });
    }
    if !valid_session_id(session_id) || session.session_id != session_id {
        return Err(ProtocolError::Invalid("session id mismatch".into()));
    }
    let store_path = store_path
        .canonicalize()
        .map_err(|e| ProtocolError::Invalid(format!("store path: {e}")))?;
    if session.store_path != store_path {
        return Err(ProtocolError::Invalid("store path mismatch".into()));
    }
    if session.invoking_uid != invoking_uid {
        return Err(ProtocolError::Invalid("invoking uid mismatch".into()));
    }
    let expected_result = result_path(&store_path, session_id);
    if session.result_path != expected_result {
        return Err(ProtocolError::Invalid(
            "result path is not session-owned".into(),
        ));
    }
    if session.result_identity.is_none() {
        return Err(ProtocolError::Invalid(
            "session has no result file identity".into(),
        ));
    }
    session
        .original_root
        .validate()
        .map_err(|e| ProtocolError::Invalid(format!("original root: {e}")))?;
    let roots =
        normalize_requested_roots(&session.original_root.path, session.requested_roots.clone())?;
    if roots != session.requested_roots {
        return Err(ProtocolError::Invalid(
            "requested roots are not canonical".into(),
        ));
    }
    validate_operation_roots(session)?;
    validate_volumes(&session.expected_volumes)
}

/// Reads a parent-owned session without following a replacement or symlink.
pub fn read_session(store_path: &Path, session_id: &str) -> Result<HelperSession, ProtocolError> {
    if !valid_session_id(session_id) {
        return Err(ProtocolError::Invalid("invalid session id".into()));
    }
    let store_path = store_path
        .canonicalize()
        .map_err(|e| ProtocolError::Invalid(format!("store path: {e}")))?;
    let session_path = session_path(&store_path, session_id);
    let mut file = open_control_for_helper(&session_path).map_err(expired_session)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // A v3 session has no operation field; report its version, not a parse error.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct VersionProbe {
        protocol_version: u32,
    }
    let probe: VersionProbe = serde_json::from_slice(&bytes)?;
    if probe.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(ProtocolError::Version {
            found: probe.protocol_version,
        });
    }
    let session: HelperSession = serde_json::from_slice(&bytes)?;
    validate_session_binding(&session, session_id, &store_path, session.invoking_uid)?;
    if owner_of_file(&file)? != session.invoking_uid {
        return Err(ProtocolError::Invalid(
            "session is not owned by the invoking uid".into(),
        ));
    }
    Ok(session)
}

/// A session whose files are gone was cleaned by its parent (or never existed):
/// typically a stale manual command after Retry or Esc.
fn expired_session(error: io::Error) -> ProtocolError {
    if error.kind() == io::ErrorKind::NotFound {
        ProtocolError::Invalid("invalid or expired session".into())
    } else {
        ProtocolError::Io(error)
    }
}

pub fn validate_output_ownership(path: &Path, invoking_uid: u64) -> Result<(), ProtocolError> {
    let file = open_control_for_helper(path)?;
    validate_output_file(&file, invoking_uid, None)
}

fn validate_output_file(
    file: &File,
    invoking_uid: u64,
    expected_identity: Option<&FileIdentity>,
) -> Result<(), ProtocolError> {
    if owner_of_file(file)? != invoking_uid {
        return Err(ProtocolError::Invalid(
            "helper result is not owned by the invoking uid".into(),
        ));
    }
    if let Some(expected_identity) = expected_identity
        && identity_of_file(file)?.as_ref() != Some(expected_identity)
    {
        return Err(ProtocolError::Invalid(
            "helper result file identity changed".into(),
        ));
    }
    Ok(())
}

/// Footer checks shared by [`frames::validate_pass`] and [`validate_result`].
pub(crate) fn check_footer(
    session: &HelperSession,
    footer: &HelperFooter,
    records: u64,
) -> Result<(), ProtocolError> {
    if !footer.complete {
        return Err(ProtocolError::Invalid(
            "helper result is not complete".into(),
        ));
    }
    let expected_devices: Vec<u64> = session.expected_volumes.iter().map(|v| v.device).collect();
    if footer.volumes != session.expected_volumes || footer.counts.devices != expected_devices {
        // Extra only: every session volume is there unchanged, in order, and
        // the rest are devices the session does not know.
        let unknown = |device: &u64| !expected_devices.contains(device);
        let extra = footer.volumes.starts_with(&session.expected_volumes)
            && footer.counts.devices.starts_with(&expected_devices)
            && footer.volumes[session.expected_volumes.len()..]
                .iter()
                .all(|v| unknown(&v.device))
            && footer.counts.devices[expected_devices.len()..]
                .iter()
                .all(unknown);
        return Err(ProtocolError::VolumeMismatch { extra });
    }
    if footer.issues != footer.counts.issues
        || footer.unresolved_roots != footer.counts.inaccessible_roots
        || footer.allocated_known != footer.counts.allocated_known
        || footer.counts.entries != records
    {
        return Err(ProtocolError::Invalid(
            "helper counts or issue evidence mismatch".into(),
        ));
    }
    if footer.provenance.is_empty()
        || (footer.counts.is_partial() || footer.counts.cancelled)
            && footer.quality == Quality::Observed
    {
        return Err(ProtocolError::Invalid(
            "helper measurement quality is invalid".into(),
        ));
    }
    Ok(())
}

/// Re-checks an in-memory result against its session and result file.
pub fn validate_result(
    session: &HelperSession,
    result: &HelperResult,
    result_path: &Path,
) -> Result<(), ProtocolError> {
    validate_session_binding(
        session,
        &session.session_id,
        &session.store_path,
        session.invoking_uid,
    )?;
    if result_path != session.result_path {
        return Err(ProtocolError::Invalid("result path mismatch".into()));
    }
    let result_file = open_result_for_helper(result_path)?;
    validate_output_file(
        &result_file,
        session.invoking_uid,
        session.result_identity.as_ref(),
    )?;
    if result.protocol_version != HELPER_PROTOCOL_VERSION {
        return Err(ProtocolError::Version {
            found: result.protocol_version,
        });
    }
    if result.session_id != session.session_id
        || result.store_path != session.store_path
        || result.result_path != session.result_path
    {
        return Err(ProtocolError::Invalid(
            "result session binding mismatch".into(),
        ));
    }
    let limits = HelperLimits::for_operation(session.operation);
    if result.records.len() as u64 > limits.records {
        return Err(ProtocolError::Limit {
            what: "record",
            limit: limits.records,
        });
    }
    check_footer(session, &result.footer(), result.records.len() as u64)?;
    if result.content_hash != content_hash(&result.records) {
        return Err(ProtocolError::Invalid(
            "helper result content hash mismatch".into(),
        ));
    }
    let mut validator = frames::RecordValidator::new(session);
    for record in &result.records {
        validator.push(record)?;
    }
    validator.finish()
}

/// Loads an `inaccessible_roots` result for the in-memory merge: both
/// streaming passes, collected into a vector bounded by that operation's
/// record limit.
pub fn read_result(
    session: &HelperSession,
    result_path: &Path,
) -> Result<HelperResult, ProtocolError> {
    if session.operation != HelperOperation::InaccessibleRoots {
        return Err(ProtocolError::Invalid(
            "only inaccessible_roots results are loaded into memory".into(),
        ));
    }
    if result_path != session.result_path {
        return Err(ProtocolError::Invalid("result path mismatch".into()));
    }
    let mut file = open_result_for_helper(result_path)?;
    validate_output_file(
        &file,
        session.invoking_uid,
        session.result_identity.as_ref(),
    )?;
    let validated = validate_pass(&mut file, session)?;
    let mut records = Vec::with_capacity(
        usize::try_from(validated.footer.counts.entries)
            .unwrap_or(0)
            .min(1 << 20),
    );
    publish_pass(&mut file, session, &validated, &mut |record| {
        records.push(record.clone());
        Ok(())
    })?;
    let result = HelperResult::from_footer(session, validated.footer, records);
    validate_result(session, &result, result_path)?;
    Ok(result)
}

pub fn run_helper(store_path: &Path, session_id: &str) -> Result<(), ProtocolError> {
    run_helper_inner(store_path, session_id, None)
}

#[cfg(test)]
#[cfg_attr(all(test, windows), allow(dead_code))]
pub(crate) fn run_helper_with_limits(
    store_path: &Path,
    session_id: &str,
    limits: HelperLimits,
) -> Result<(), ProtocolError> {
    run_helper_inner(store_path, session_id, Some(limits))
}

fn run_helper_inner(
    store_path: &Path,
    session_id: &str,
    limits: Option<HelperLimits>,
) -> Result<(), ProtocolError> {
    if !valid_session_id(session_id) {
        return Err(ProtocolError::Invalid("invalid session id".into()));
    }
    let store_path = store_path
        .canonicalize()
        .map_err(|e| ProtocolError::Invalid(format!("store path: {e}")))?;
    let session_path = session_path(&store_path, session_id);
    let session = read_session(&store_path, session_id)?;
    if current_uid() != session.invoking_uid && current_uid() != 0 {
        return Err(ProtocolError::Invalid(
            "helper uid is not authorized".into(),
        ));
    }
    validate_output_ownership(&session_path, session.invoking_uid).map_err(
        |error| match error {
            ProtocolError::Io(error) => expired_session(error),
            other => other,
        },
    )?;
    let mut output = open_result_for_helper(&session.result_path).map_err(expired_session)?;
    validate_output_file(
        &output,
        session.invoking_uid,
        session.result_identity.as_ref(),
    )?;
    let limits = limits.unwrap_or_else(|| HelperLimits::for_operation(session.operation));
    let mut writer = frames::FrameWriter::start_with_limits(&mut output, &session, limits)?;
    // From here on every failure ends the result with a `failed` line, so the
    // parent learns the reason at once instead of waiting out its poll.
    match helper_walk(&session, &store_path, &mut writer) {
        Ok(footer) => writer.finish(footer)?,
        Err(error) => {
            let _ = writer.fail(&error.to_string());
            return Err(error);
        }
    }
    output.sync_all()?;
    Ok(())
}

fn helper_walk(
    session: &HelperSession,
    store_path: &Path,
    writer: &mut frames::FrameWriter<'_>,
) -> Result<HelperFooter, ProtocolError> {
    let runtime_roots = validate_runtime_paths(session)?;
    let lister = helper_lister(&session.options.lister)?;
    let expected_devices: Vec<u64> = session.expected_volumes.iter().map(|v| v.device).collect();
    let volume_keys: std::collections::HashMap<u64, Option<NativePath>> = session
        .expected_volumes
        .iter()
        .map(|volume| (volume.device, volume.key.clone()))
        .collect();
    let mut counts = WalkReport {
        evidence_version: Some(diskdrift_core::walk::WALK_EVIDENCE_VERSION),
        devices: expected_devices.clone(),
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let mut hardlinks = std::collections::HashSet::<(u64, FileId)>::new();
    let mut duplicate_logical = 0u64;
    let mut duplicate_allocated = 0u64;
    let mut duplicate_count = 0u64;
    for (_requested_root, root) in runtime_roots {
        let layout = diskdrift_platform::scan_layout(&root)?;
        let mount = diskdrift_platform::statfs_path(&root)?;
        validate_observed_layout(&layout, mount.dev, &session.expected_volumes)?;
        let mut opts = WalkOptions {
            threads: session.options.threads,
            stay_on_filesystem: session.options.stay_on_filesystem,
            same_filesystem_devs: layout.same_filesystem_devs,
            alias_paths: layout.alias_paths,
            exclude: ExcludeRules::from_patterns(&session.options.exclude),
            known_devices: expected_devices.clone(),
            volume_keys: volume_keys.clone(),
            ..WalkOptions::default()
        };
        // Never walk our own store (as the normal scan does): it holds this
        // growing result file and any parked writer's temporary files.
        if store_path.starts_with(&root) {
            opts.alias_paths.insert(store_path.to_path_buf());
        }
        let mut push_error = None;
        let mut sink = |record: &Record, _: &Path| -> io::Result<()> {
            let mut record = record.clone();
            if record.kind != diskdrift_core::record::Kind::Dir
                && record.nlink > 1
                && record.available.contains(EntryFields::FILE_ID)
                && record.file_id != FileId::ZERO
            {
                let device = expected_devices
                    .get(usize::from(record.vol))
                    .copied()
                    .unwrap_or_default();
                if !hardlinks.insert((device, record.file_id)) {
                    if !record.has(diskdrift_core::record::flags::HARDLINK_DUP) {
                        duplicate_logical += record.counted_size();
                        duplicate_allocated += record.counted_alloc();
                        duplicate_count += 1;
                    }
                    record.flags |= diskdrift_core::record::flags::HARDLINK_DUP;
                }
            }
            writer.push(&record).map_err(|error| {
                let message = error.to_string();
                push_error = Some(error);
                io::Error::other(message)
            })
        };
        let walked = walk::walk(&root, lister.as_ref(), &opts, &mut sink, &cancel, None);
        if let Some(error) = push_error {
            return Err(error);
        }
        let report = walked.map_err(|error| match error {
            WalkError::Root { path, source } => ProtocolError::Invalid(format!("{path}: {source}")),
            WalkError::Sink(error) => ProtocolError::Io(error),
        })?;
        append_report(&mut counts, report);
        counts.logical_bytes = counts.logical_bytes.saturating_sub(duplicate_logical);
        counts.allocated_bytes = counts.allocated_bytes.saturating_sub(duplicate_allocated);
        counts.hardlink_duplicates += duplicate_count;
        duplicate_logical = 0;
        duplicate_allocated = 0;
        duplicate_count = 0;
    }
    if counts
        .devices
        .iter()
        .any(|device| !expected_devices.contains(device))
    {
        return Err(ProtocolError::VolumeMismatch { extra: true });
    }
    let quality = if counts.allocated_known == 0 {
        Quality::Unknown
    } else if counts.is_partial() || counts.cancelled {
        Quality::LowerBound
    } else {
        Quality::Observed
    };
    Ok(HelperFooter::from_counts(
        session.expected_volumes.clone(),
        counts,
        quality,
        "elevated helper read-only walk".into(),
    ))
}

fn append_report(target: &mut WalkReport, source: WalkReport) {
    target.entries += source.entries;
    for device in source.devices {
        if !target.devices.contains(&device) {
            target.devices.push(device);
        }
    }
    target.files += source.files;
    target.dirs += source.dirs;
    target.symlinks += source.symlinks;
    target.others += source.others;
    target.logical_bytes += source.logical_bytes;
    target.allocated_bytes += source.allocated_bytes;
    target.allocated_known += source.allocated_known;
    target.hardlink_duplicates += source.hardlink_duplicates;
    target.inaccessible_dirs += source.inaccessible_dirs;
    target.stat_errors += source.stat_errors;
    target.skipped_mounts += source.skipped_mounts;
    target.excluded += source.excluded;
    target.issue_count += source.issue_count;
    // Like the walker, keep a bounded sample of issues; all are counted.
    let max_issues = WalkOptions::default().max_issues;
    target.issues.extend(
        source
            .issues
            .into_iter()
            .take(max_issues.saturating_sub(target.issues.len())),
    );
    target.inaccessible_roots.extend(source.inaccessible_roots);
    target.cancelled |= source.cancelled;
    target.elapsed_ms += source.elapsed_ms;
    target.peak_pending_dirs = target.peak_pending_dirs.max(source.peak_pending_dirs);
    target.peak_buffered_entries = target
        .peak_buffered_entries
        .max(source.peak_buffered_entries);
    target.hardlink_inodes += source.hardlink_inodes;
    target.measurement = match (target.measurement.take(), source.measurement) {
        (Some(current), Some(next))
            if measurement_rank(next.quality) > measurement_rank(current.quality) =>
        {
            Some(next)
        }
        (Some(current), _) => Some(current),
        (None, next) => next,
    };
}

fn measurement_rank(quality: Option<Quality>) -> u8 {
    match quality.unwrap_or(Quality::Unknown) {
        Quality::Observed => 0,
        Quality::Estimated => 1,
        Quality::LowerBound => 2,
        Quality::NotApplicable => 3,
        Quality::Unsupported => 4,
        Quality::Unknown => 5,
    }
}

fn helper_lister(name: &str) -> Result<Box<dyn diskdrift_core::walk::DirLister>, ProtocolError> {
    let kind = match name {
        "auto" => ListerKind::Auto,
        "readdir" | "read_dir" => ListerKind::ReadDir,
        "getattrlistbulk" | "bulk" => ListerKind::Bulk,
        "FindFirstFileExW" => ListerKind::Auto,
        _ => return Err(ProtocolError::Invalid(format!("unknown lister {name}"))),
    };
    Ok(diskdrift_platform::lister(kind))
}

pub(crate) fn open_result_for_helper(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper output is not a regular file",
            ));
        }
        if metadata.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper output must not be a hard link",
            ));
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper output is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper output is not a regular file",
            ));
        }
        Ok(file)
    }
}

fn open_control_for_helper(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper control file is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper control file is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let file = OpenOptions::new().read(true).open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper control file is not a regular file",
            ));
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::frames::FrameWriter;
    use super::*;
    use crate::test_support::unix_volume_descriptor;
    use diskdrift_core::measurement::Quality;
    use diskdrift_core::native::{NativeName, NativePath, NativeRoot};
    use diskdrift_core::record::{Kind, Record};
    use diskdrift_core::testutil::TestDir;
    use diskdrift_core::walk::WalkReport;
    use diskdrift_storage::meta::ScanOptions;

    fn session_inputs(
        dir: &TestDir,
    ) -> (
        NativeRoot,
        Vec<NativePath>,
        Vec<ExpectedVolume>,
        ScanOptions,
    ) {
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let root_native = diskdrift_platform::native_root(root.as_os_str()).unwrap();
        let mount = diskdrift_platform::statfs_path(&root).unwrap();
        let identity = diskdrift_platform::scan_layout(&root)
            .unwrap()
            .root_volume_identity
            .unwrap();
        let mount_key = diskdrift_platform::native_path(mount.mount_point.as_os_str());
        let descriptor = unix_volume_descriptor(&identity.display(), &mount_key.display());
        let device = mount.dev;
        (
            root_native.clone(),
            vec![root_native.path],
            vec![ExpectedVolume {
                device,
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
    }

    #[test]
    #[cfg(unix)]
    fn parent_precreates_user_owned_session_and_result_files() {
        let dir = TestDir::new("elevated-session");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);

        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();

        assert!(prepared.session_path.is_file());
        assert!(prepared.result_path.is_file());
        assert!(prepared.result_path.starts_with(store.join("helper")));
        assert_eq!(prepared.session.store_path, store.canonicalize().unwrap());
        assert_eq!(file_owner(&prepared.result_path).unwrap(), current_uid());
        assert_eq!(
            read_session(&store, &prepared.session.session_id).unwrap(),
            prepared.session
        );
    }

    #[test]
    fn session_binding_rejects_wrong_id_store_and_uid() {
        let dir = TestDir::new("elevated-binding");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();

        assert!(
            validate_session_binding(
                &prepared.session,
                &prepared.session.session_id,
                &store,
                current_uid(),
            )
            .is_ok()
        );
        assert!(
            validate_session_binding(
                &prepared.session,
                "00000000000000000000000000000000",
                &store,
                current_uid(),
            )
            .is_err()
        );
        assert!(
            validate_session_binding(
                &prepared.session,
                &prepared.session.session_id,
                &dir.path().join("other-store"),
                current_uid(),
            )
            .is_err()
        );
        assert!(
            validate_session_binding(
                &prepared.session,
                &prepared.session.session_id,
                &store,
                current_uid().saturating_add(1),
            )
            .is_err()
        );
    }

    #[test]
    fn native_subtree_containment_handles_windows_case_and_verbatim_prefixes() {
        let root = NativePath::windows(r"C:\Users\Mars".encode_utf16().collect());
        assert!(native_subtree_contains(
            &root,
            &NativePath::windows(r"c:/users/mars/Documents".encode_utf16().collect()),
        ));
        assert!(!native_subtree_contains(
            &root,
            &NativePath::windows(r"C:\Users\Mars-old".encode_utf16().collect()),
        ));

        let verbatim = NativePath::windows(r"\\?\C:\Users\Mars".encode_utf16().collect());
        assert!(native_subtree_contains(
            &verbatim,
            &NativePath::windows(r"c:\users\mars\Documents".encode_utf16().collect()),
        ));
    }

    #[test]
    fn requested_root_containment_rejects_dot_and_parent_components() {
        let root = NativePath::unix(b"/safe/root".to_vec());
        assert!(!native_subtree_contains(
            &root,
            &NativePath::unix(b"/safe/root/../outside".to_vec()),
        ));
        assert!(!native_subtree_contains(
            &root,
            &NativePath::unix(b"/safe/root/./child".to_vec()),
        ));
        assert!(!native_subtree_contains(
            &root,
            &NativePath::unix(b"safe/root/child".to_vec()),
        ));

        let windows_root = NativePath::windows(r"C:\safe\root".encode_utf16().collect());
        assert!(!native_subtree_contains(
            &windows_root,
            &NativePath::windows(r"C:\safe\root\..\outside".encode_utf16().collect()),
        ));
    }

    #[test]
    fn helper_result_round_trip_preserves_allocated_known_count() {
        let dir = TestDir::new("elevated-counts");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();
        let root_name = match &prepared.session.requested_roots[0] {
            NativePath::Unix(path) => NativeName::unix(path.clone()),
            NativePath::Windows(path) => NativeName::windows(path.clone()),
        };
        let counts = WalkReport {
            entries: 1,
            allocated_known: 7,
            devices: vec![prepared.session.expected_volumes[0].device],
            measurement: Some(diskdrift_core::measurement::Envelope::with_quality(
                "filesystem",
                "scan_root",
                Quality::Observed,
                "helper walk",
            )),
            ..Default::default()
        };
        let mut output = open_result_for_helper(&prepared.result_path).unwrap();
        let mut writer = FrameWriter::start(&mut output, &prepared.session).unwrap();
        writer
            .push(&Record {
                depth: 0,
                name: root_name,
                kind: Kind::Dir,
                ..Default::default()
            })
            .unwrap();
        writer
            .finish(HelperFooter::from_counts(
                prepared.session.expected_volumes.clone(),
                counts,
                Quality::Observed,
                "helper walk".into(),
            ))
            .unwrap();

        let decoded = read_result(&prepared.session, &prepared.result_path).unwrap();
        assert_eq!(decoded.counts.allocated_known, 7);
        assert_eq!(decoded.allocated_known, 7);
        assert_eq!(decoded.records.len(), 1);
    }

    #[test]
    fn observed_windows_volume_must_match_the_expected_descriptor() {
        let descriptor = unix_volume_descriptor("expected", "/");
        let expected = [ExpectedVolume {
            device: 42,
            key: Some(descriptor.identity.clone()),
            descriptor: descriptor.clone(),
        }];
        let layout = diskdrift_platform::ScanLayout {
            windows_identity: Some(descriptor.identity.clone()),
            windows_mount_key: Some(descriptor.mount_key.clone()),
            ..Default::default()
        };
        assert!(validate_observed_layout(&layout, 42, &expected).is_ok());

        let mut wrong = layout;
        wrong.windows_identity = Some(NativePath::unix(b"other".to_vec()));
        assert!(validate_observed_layout(&wrong, 42, &expected).is_err());
    }

    #[test]
    fn merge_records_replaces_only_requested_inaccessible_subtrees() {
        let root = NativePath::unix(b"/scan".to_vec());
        let requested = NativePath::unix(b"/scan/secret".to_vec());
        let partial = vec![
            Record {
                depth: 0,
                name: NativeName::unix(b"/scan".to_vec()),
                kind: Kind::Dir,
                ..Default::default()
            },
            Record {
                depth: 1,
                name: NativeName::unix(b"keep".to_vec()),
                kind: Kind::File,
                ..Default::default()
            },
            Record {
                depth: 1,
                name: NativeName::unix(b"secret".to_vec()),
                kind: Kind::Dir,
                flags: diskdrift_core::record::flags::INACCESSIBLE,
                ..Default::default()
            },
        ];
        let helper = vec![Record {
            depth: 0,
            name: NativeName::unix(b"/scan/secret".to_vec()),
            kind: Kind::Dir,
            ..Default::default()
        }];

        let merged = merge_records(&partial, &helper, &[requested]).unwrap();
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[1].name, NativeName::unix(b"keep".to_vec()));
        assert_eq!(merged[2].name, NativeName::unix(b"/scan/secret".to_vec()));
        assert!(
            !merged
                .iter()
                .any(|record| { record.flags & diskdrift_core::record::flags::INACCESSIBLE != 0 })
        );
        assert!(native_subtree_contains(
            &root,
            &NativePath::unix(b"/scan/secret".to_vec())
        ));
    }

    #[test]
    fn result_validation_rejects_hash_order_and_foreign_volume_mismatches() {
        let dir = TestDir::new("elevated-result");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();
        let root_name = match &prepared.session.original_root.path {
            NativePath::Unix(path) => NativeName::unix(path.clone()),
            NativePath::Windows(path) => NativeName::windows(path.clone()),
        };
        let records = vec![Record {
            depth: 0,
            name: root_name.clone(),
            kind: Kind::Dir,
            ..Default::default()
        }];
        let mut result = HelperResult::new(
            &prepared.session,
            records.clone(),
            prepared.session.expected_volumes.clone(),
            WalkReport {
                entries: 1,
                devices: vec![prepared.session.expected_volumes[0].device],
                ..Default::default()
            },
            Quality::Observed,
            "helper walk",
        );
        validate_result(&prepared.session, &result, &prepared.result_path).unwrap();

        result.content_hash = "bad".into();
        assert!(validate_result(&prepared.session, &result, &prepared.result_path).is_err());

        let mut out_of_order = HelperResult::new(
            &prepared.session,
            records,
            prepared.session.expected_volumes.clone(),
            WalkReport {
                entries: 1,
                devices: vec![prepared.session.expected_volumes[0].device],
                ..Default::default()
            },
            Quality::Observed,
            "helper walk",
        );
        out_of_order.records[0].depth = 1;
        out_of_order.content_hash = content_hash(&out_of_order.records);
        assert!(validate_result(&prepared.session, &out_of_order, &prepared.result_path).is_err());

        let mut foreign = HelperResult::new(
            &prepared.session,
            vec![Record {
                depth: 0,
                name: root_name,
                kind: Kind::Dir,
                ..Default::default()
            }],
            vec![ExpectedVolume {
                device: prepared.session.expected_volumes[0].device,
                key: Some(NativePath::unix(b"foreign".to_vec())),
                descriptor: unix_volume_descriptor("foreign", "/"),
            }],
            WalkReport {
                entries: 1,
                devices: vec![prepared.session.expected_volumes[0].device],
                ..Default::default()
            },
            Quality::Observed,
            "helper walk",
        );
        foreign.content_hash = content_hash(&foreign.records);
        assert!(validate_result(&prepared.session, &foreign, &prepared.result_path).is_err());
    }

    #[test]
    fn output_ownership_and_symlink_replacement_are_rejected() {
        let dir = TestDir::new("elevated-output");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();

        assert!(validate_output_ownership(&prepared.result_path, current_uid()).is_ok());
        assert!(
            validate_output_ownership(&prepared.result_path, current_uid().saturating_add(1),)
                .is_err()
        );

        let replacement = dir.path().join("replacement");
        std::fs::rename(&prepared.result_path, &replacement).unwrap();
        #[cfg(unix)]
        {
            std::fs::write(&prepared.result_path, b"replacement").unwrap();
            assert!(run_helper(&store, &prepared.session.session_id).is_err());
            std::fs::remove_file(&prepared.result_path).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&replacement, &prepared.result_path).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&replacement, &prepared.result_path).unwrap();
        assert!(open_result_for_helper(&prepared.result_path).is_err());
    }

    fn helper_records(session: &HelperSession) -> Result<Vec<Record>, ProtocolError> {
        let mut file = open_result_for_helper(&session.result_path)?;
        let validated = validate_pass(&mut file, session)?;
        let mut records = Vec::new();
        publish_pass(&mut file, session, &validated, &mut |record| {
            records.push(record.clone());
            Ok(())
        })?;
        Ok(records)
    }

    fn last_line(path: &Path) -> String {
        let text = String::from_utf8(std::fs::read(path).unwrap()).unwrap();
        text.trim_end_matches('\n')
            .rsplit('\n')
            .next()
            .unwrap()
            .to_string()
    }

    fn helper_dir_entries(store: &Path) -> Vec<std::ffi::OsString> {
        let mut entries = std::fs::read_dir(store.join("helper"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    #[test]
    #[cfg(unix)]
    fn helper_full_scan_excludes_the_store() {
        let dir = TestDir::new("elevated-full-store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let root_path = diskdrift_platform::path_from_native(&requested[0]).unwrap();
        std::fs::write(root_path.join("file"), b"data").unwrap();
        let store = root_path.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::FullScan,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();

        run_helper(&store, &prepared.session.session_id).unwrap();
        let records = helper_records(&prepared.session).unwrap();
        let canonical_store = store.canonicalize().unwrap();
        let mut stack = PathStack::new();
        let mut paths = Vec::new();
        for record in &records {
            stack.set(record.depth, &record.name).unwrap();
            paths.push(diskdrift_platform::path_from_native(&stack.path().unwrap()).unwrap());
        }
        assert!(paths.iter().any(|path| path.ends_with("file")), "{paths:?}");
        assert!(
            !paths.iter().any(|path| path.starts_with(&canonical_store)),
            "{paths:?}"
        );
    }

    #[test]
    fn helper_rejects_a_cleaned_session() {
        let dir = TestDir::new("elevated-cleaned");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let (prepared, files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();
        std::fs::remove_file(&prepared.session_path).unwrap();
        std::fs::remove_file(&prepared.result_path).unwrap();

        let error = run_helper(&store, &prepared.session.session_id).unwrap_err();
        assert!(
            error.to_string().contains("invalid or expired session"),
            "{error}"
        );
        assert!(helper_dir_entries(&store).is_empty());
        drop(files);
    }

    #[test]
    #[cfg(unix)]
    fn helper_writes_failed_line_on_limit() {
        let dir = TestDir::new("elevated-limit");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let root_path = diskdrift_platform::path_from_native(&requested[0]).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(root_path.join(name), b"data").unwrap();
        }
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::FullScan,
            current_uid(),
            root.clone(),
            requested.clone(),
            volumes.clone(),
            options.clone(),
        )
        .unwrap();
        let limits = HelperLimits {
            records: 2,
            ..HelperLimits::for_operation(HelperOperation::FullScan)
        };
        assert!(run_helper_with_limits(&store, &prepared.session.session_id, limits).is_err());
        let last = last_line(&prepared.result_path);
        assert!(last.starts_with(r#"{"kind":"failed""#), "{last}");
        assert!(last.contains("record limit 2 reached"), "{last}");
        assert!(matches!(
            helper_records(&prepared.session),
            Err(ProtocolError::HelperFailed(_))
        ));

        #[cfg(unix)]
        if current_uid() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let denied = ["d1", "d2"].map(|name| {
                let path = root_path.join(name);
                std::fs::create_dir_all(&path).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
                path
            });
            let (prepared, _files) = prepare_session(
                &store,
                HelperOperation::FullScan,
                current_uid(),
                root,
                requested,
                volumes,
                options,
            )
            .unwrap();
            let limits = HelperLimits {
                unresolved_roots: 1,
                ..HelperLimits::for_operation(HelperOperation::FullScan)
            };
            let outcome = run_helper_with_limits(&store, &prepared.session.session_id, limits);
            for path in &denied {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            assert!(outcome.is_err());
            let last = last_line(&prepared.result_path);
            assert!(last.starts_with(r#"{"kind":"failed""#), "{last}");
            assert!(last.contains("unresolved roots limit 1 reached"), "{last}");
        }
    }

    #[test]
    fn session_files_guard_removes_both_files() {
        let dir = TestDir::new("elevated-guard");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let (prepared, files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();
        assert_eq!(files.id(), prepared.session.session_id);
        assert_eq!(helper_dir_entries(&store).len(), 2);
        drop(files);
        assert!(helper_dir_entries(&store).is_empty());
        // Removing an already-removed session is not an error.
        remove_session(&store, &prepared.session.session_id).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn helper_writes_only_the_precreated_result_file() {
        let dir = TestDir::new("elevated-run");
        let store = dir.dir("store");
        let (root, requested, volumes, options) = session_inputs(&dir);
        let root_path = diskdrift_platform::path_from_native(&requested[0]).unwrap();
        std::fs::write(root_path.join("file"), b"data").unwrap();
        let (prepared, _files) = prepare_session(
            &store,
            HelperOperation::InaccessibleRoots,
            current_uid(),
            root,
            requested,
            volumes,
            options,
        )
        .unwrap();
        let before = std::fs::read_dir(store.join("helper"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        let session_before = std::fs::read(&prepared.session_path).unwrap();

        run_helper(&store, &prepared.session.session_id).unwrap();

        let after = std::fs::read_dir(store.join("helper"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(before, after);
        assert_eq!(
            session_before,
            std::fs::read(&prepared.session_path).unwrap()
        );
        let result = read_result(&prepared.session, &prepared.result_path).unwrap();
        validate_result(&prepared.session, &result, &prepared.result_path).unwrap();
        assert_eq!(result.records.len(), 2);
        assert_eq!(file_owner(&prepared.result_path).unwrap(), current_uid());
    }
}
