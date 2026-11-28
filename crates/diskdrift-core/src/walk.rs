//! Parallel metadata walker with deterministic, canonical output order.
//!
//! Worker threads list directories concurrently; the calling thread consumes the
//! listings in depth-first pre-order with children sorted by name and emits one
//! [`Record`] per entry. Workers always pick the pending directory that comes first
//! in that order, so they work just ahead of the consumer. Listings that have been
//! read but not consumed yet are bounded by `buffer_budget` entries (spec 2A: peak
//! memory independent of tree size); the directory the consumer is waiting for is
//! always allowed through, so the budget cannot deadlock the walk.

use crate::control::WalkControl;
use crate::measurement::{Envelope, Quality};
use crate::native::{NativeName, NativePath};
use crate::record::{
    EntryFields, FileId, FileIdScheme, FileIdScope, Kind, Record, TimestampResolution, flags,
};
use serde::{Serialize, Serializer};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// One directory entry as returned by a platform lister.
#[derive(Debug, Clone, Default)]
pub struct RawEntry {
    pub name: NativeName,
    pub kind: Kind,
    pub size: u64,
    pub alloc: u64,
    pub mtime: i64,
    pub mtime_nanos: u32,
    pub btime: i64,
    pub btime_nanos: u32,
    pub ino: u64,
    pub file_id: FileId,
    pub available: crate::record::EntryFields,
    pub nlink: u32,
    pub dev: u64,
    /// Precision supplied by the platform adapter.
    pub timestamp_resolution: TimestampResolution,
    /// Identity scheme supplied by the platform adapter.
    pub file_id_scheme: FileIdScheme,
    pub file_id_scope: FileIdScope,
    /// The lister knows this directory is a mount point.
    pub is_mount_point: bool,
    /// Automount trigger (autofs); never entered.
    pub is_trigger: bool,
    /// errno if the entry's own metadata could not be read.
    pub error: Option<i32>,
}

impl RawEntry {
    /// Keep only identity needed to report an unavailable entry. The device is
    /// retained so the walk can still attribute the record to a volume.
    pub fn clear_metadata(&mut self) {
        self.size = 0;
        self.alloc = 0;
        self.mtime = 0;
        self.mtime_nanos = 0;
        self.btime = 0;
        self.btime_nanos = 0;
        self.ino = 0;
        self.file_id = FileId::ZERO;
        self.available = crate::record::EntryFields::empty();
        self.nlink = 0;
    }
}

/// Platform-specific directory listing.
pub trait DirLister: Send + Sync {
    fn name(&self) -> &'static str;
    /// Metadata of `path` itself without following a final symlink. `name` is set to
    /// the full path bytes.
    fn stat(&self, path: &Path) -> io::Result<RawEntry>;
    /// Appends the entries of directory `dir` (excluding `.` and `..`) to `out`.
    fn list(&self, dir: &Path, out: &mut Vec<RawEntry>) -> io::Result<()>;
}

/// Exclusion rules (`scan.exclude` in config).
///
/// An entry is excluded when its absolute path equals or lies below one of the
/// absolute `paths`, or when its own name equals one of `names`.
#[derive(Debug, Clone, Default)]
pub struct ExcludeRules {
    pub paths: Vec<PathBuf>,
    pub names: Vec<OsString>,
}

impl ExcludeRules {
    /// Builds rules from config strings: entries starting with `/` are paths,
    /// anything else is a name.
    pub fn from_patterns(patterns: &[String]) -> Self {
        let mut rules = ExcludeRules::default();
        for p in patterns {
            if p.starts_with('/') {
                rules
                    .paths
                    .push(PathBuf::from(p.trim_end_matches('/').to_string()));
            } else if !p.is_empty() {
                rules.names.push(OsString::from(p));
            }
        }
        rules
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.names.is_empty()
    }

    fn matches(&self, path: &Path, name: &NativeName) -> bool {
        self.names.iter().any(|n| native_name_matches(n, name))
            || self.paths.iter().any(|p| path.starts_with(p))
    }

    /// Patterns in config notation, for snapshot metadata.
    pub fn patterns(&self) -> Vec<String> {
        let mut out: Vec<String> = self.paths.iter().map(|p| p.display().to_string()).collect();
        out.extend(
            self.names
                .iter()
                .map(|n| n.to_str().unwrap_or_default().to_owned()),
        );
        out
    }
}

/// Walk configuration.
#[derive(Debug, Clone)]
pub struct WalkOptions {
    /// Worker threads; 0 selects automatically.
    pub threads: usize,
    /// Do not enter directories on other filesystems.
    pub stay_on_filesystem: bool,
    /// Devices treated as the root's own filesystem (e.g. the macOS System+Data
    /// volume group).
    pub same_filesystem_devs: Vec<u64>,
    /// Paths that are aliases of content reached elsewhere (macOS firmlink targets);
    /// they are omitted entirely so nothing is counted twice.
    pub alias_paths: HashSet<PathBuf>,
    pub exclude: ExcludeRules,
    /// Upper bound on listed-but-unconsumed entries held in memory.
    pub buffer_budget: usize,
    /// Maximum number of individual issues kept in the report (all are counted).
    pub max_issues: usize,
    /// Devices to place first in the volume table, so record volume indexes match
    /// those of a previous snapshot (keeps deltas small).
    pub known_devices: Vec<u64>,
    /// Neutral native identity for each device. `None` explicitly means unknown.
    pub volume_keys: HashMap<u64, Option<NativePath>>,
    /// Called first on every worker thread (e.g. to lower its priority for a
    /// background scan).
    pub on_thread_start: Option<fn()>,
}

impl Default for WalkOptions {
    fn default() -> Self {
        WalkOptions {
            threads: 0,
            stay_on_filesystem: true,
            same_filesystem_devs: Vec::new(),
            alias_paths: HashSet::new(),
            exclude: ExcludeRules::default(),
            buffer_budget: 100_000,
            max_issues: 1000,
            known_devices: Vec::new(),
            volume_keys: HashMap::new(),
            on_thread_start: None,
        }
    }
}

impl WalkOptions {
    pub fn effective_threads(&self) -> usize {
        if self.threads > 0 {
            return self.threads;
        }
        // M1 benchmarks: APFS metadata throughput peaks at 6-8 threads and drops
        // beyond (kernel contention), so more cores do not mean more threads.
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8)
    }
}

/// Live progress counters, readable from another thread.
#[derive(Debug, Default)]
pub struct Progress {
    pub entries: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes_alloc: AtomicU64,
    pub allocated_known: AtomicU64,
    pub allocated_unknown: AtomicU64,
    pub issues: AtomicU64,
    pub current: Mutex<String>,
    first_denial: Mutex<Option<WalkIssue>>,
}

impl Progress {
    /// Returns evidence for the first inaccessible directory observed so far.
    pub fn first_denial(&self) -> Option<WalkIssue> {
        self.first_denial.lock().unwrap().clone()
    }

    fn publish_first_denial(&self, issue: &WalkIssue) {
        let mut first = self.first_denial.lock().unwrap();
        if first.is_none() {
            *first = Some(issue.clone());
        }
    }

    /// Returns the live allocated-byte total and its current measurement quality.
    pub fn allocated_measurement(&self) -> (Option<u64>, Quality) {
        let entries = self.entries.load(AtomicOrdering::Acquire);
        let known = self.allocated_known.load(AtomicOrdering::Relaxed);
        let unknown = self.allocated_unknown.load(AtomicOrdering::Relaxed);
        let quality = if entries == 0 || known == 0 {
            Quality::Unknown
        } else if unknown > 0 {
            Quality::LowerBound
        } else {
            Quality::Observed
        };
        let bytes = matches!(quality, Quality::Observed | Quality::LowerBound)
            .then_some(self.bytes_alloc.load(AtomicOrdering::Relaxed));
        (bytes, quality)
    }
}

/// Receives records in canonical order.
pub trait RecordSink {
    fn record(&mut self, rec: &Record, path: &Path) -> io::Result<()>;
}

impl<F: FnMut(&Record, &Path) -> io::Result<()>> RecordSink for F {
    fn record(&mut self, rec: &Record, path: &Path) -> io::Result<()> {
        self(rec, path)
    }
}

/// Category of a problem met during the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    PermissionDenied,
    ListFailed,
    StatFailed,
}

/// Version of the persisted issue and inaccessible-root evidence shape.
pub const WALK_EVIDENCE_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkIssue {
    pub kind: IssueKind,
    pub path: String,
    pub message: String,
    #[serde(default)]
    pub native_path: NativePath,
    #[serde(default)]
    pub os_error_kind: Option<String>,
    #[serde(default)]
    pub os_error_code: Option<i32>,
    #[serde(default)]
    pub volume_key: Option<NativePath>,
}

/// Summary of a finished (or cancelled) walk.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WalkReport {
    pub entries: u64,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub others: u64,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub hardlink_duplicates: u64,
    pub inaccessible_dirs: u64,
    pub stat_errors: u64,
    pub skipped_mounts: u64,
    pub excluded: u64,
    pub issue_count: u64,
    pub issues: Vec<WalkIssue>,
    /// `None` identifies reports written before inaccessible-root evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_version: Option<u8>,
    #[serde(default)]
    pub inaccessible_roots: Vec<WalkIssue>,
    /// Device numbers in volume-table order (record `vol` indexes into this).
    pub devices: Vec<u64>,
    pub cancelled: bool,
    pub elapsed_ms: u64,
    /// Diagnostics: peak directories queued, peak listed-but-unconsumed entries,
    /// hardlinked inodes tracked.
    #[serde(default)]
    pub peak_pending_dirs: u64,
    #[serde(default)]
    pub peak_buffered_entries: u64,
    #[serde(default)]
    pub hardlink_inodes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<Envelope>,
    #[serde(skip)]
    pub allocated_known: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WalkReportWire<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    entries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dirs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symlinks: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    others: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logical_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allocated_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hardlink_duplicates: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inaccessible_dirs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stat_errors: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped_mounts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    excluded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue_count: Option<u64>,
    issues: &'a [WalkIssue],
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_version: Option<u8>,
    inaccessible_roots: &'a [WalkIssue],
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<&'a [u64]>,
    cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_pending_dirs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peak_buffered_entries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hardlink_inodes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    measurement: Option<Envelope>,
}

/// Counts are written unless the report is labelled `Unknown`: such a report
/// does not present its numbers as observed. A report without an envelope that
/// does hold numbers comes from metadata written before measurement envelopes
/// existed; its counts are what that scan recorded, so they are written back
/// unchanged and no envelope is invented for it. A report without an envelope
/// and without numbers (nothing was measured) is written as unknown.
/// Deserializing and serializing a report never drops a stored field.
impl Serialize for WalkReport {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let legacy_counts = self.measurement.is_none() && self.has_numbers();
        let measured = self.counts_recorded().then_some(());
        let measurement = (!legacy_counts).then(|| self.measurement.clone().unwrap_or_default());
        WalkReportWire {
            entries: measured.map(|_| self.entries),
            files: measured.map(|_| self.files),
            dirs: measured.map(|_| self.dirs),
            symlinks: measured.map(|_| self.symlinks),
            others: measured.map(|_| self.others),
            logical_bytes: measured.map(|_| self.logical_bytes),
            allocated_bytes: measured.map(|_| self.allocated_bytes),
            hardlink_duplicates: measured.map(|_| self.hardlink_duplicates),
            inaccessible_dirs: measured.map(|_| self.inaccessible_dirs),
            stat_errors: measured.map(|_| self.stat_errors),
            skipped_mounts: measured.map(|_| self.skipped_mounts),
            excluded: measured.map(|_| self.excluded),
            issue_count: measured.map(|_| self.issue_count),
            issues: &self.issues,
            evidence_version: self.evidence_version,
            inaccessible_roots: &self.inaccessible_roots,
            devices: measured.map(|_| self.devices.as_slice()),
            cancelled: self.cancelled,
            elapsed_ms: measured.map(|_| self.elapsed_ms),
            peak_pending_dirs: measured.map(|_| self.peak_pending_dirs),
            peak_buffered_entries: measured.map(|_| self.peak_buffered_entries),
            hardlink_inodes: measured.map(|_| self.hardlink_inodes),
            measurement,
        }
        .serialize(serializer)
    }
}

impl WalkReport {
    /// True when the numbers are what a scan recorded (or a repair recomputed),
    /// so they can be shown; false for a report labelled `Unknown` or one that
    /// holds no numbers and no envelope. Such a report's zeros mean "not
    /// recorded", never "measured zero" (a cancelled scan, or counts lost by
    /// an older migration).
    pub fn counts_recorded(&self) -> bool {
        match &self.measurement {
            Some(m) => m.quality != Some(crate::measurement::Quality::Unknown),
            None => self.has_numbers(),
        }
    }

    /// True if any numeric field holds a value.
    fn has_numbers(&self) -> bool {
        [
            self.entries,
            self.files,
            self.dirs,
            self.symlinks,
            self.others,
            self.logical_bytes,
            self.allocated_bytes,
            self.hardlink_duplicates,
            self.inaccessible_dirs,
            self.stat_errors,
            self.skipped_mounts,
            self.excluded,
            self.issue_count,
            self.elapsed_ms,
            self.peak_pending_dirs,
            self.peak_buffered_entries,
            self.hardlink_inodes,
        ]
        .iter()
        .any(|&n| n != 0)
            || !self.devices.is_empty()
    }

    /// True if some part of the tree could not be read.
    pub fn is_partial(&self) -> bool {
        self.inaccessible_dirs > 0 || self.stat_errors > 0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WalkError {
    #[error("scan root {path}: {source}")]
    Root { path: String, source: io::Error },
    #[error("{0}")]
    Sink(io::Error),
}

#[derive(Debug, Clone, Copy)]
enum Descend {
    No,
    /// To be entered; carries the device. Not queued yet.
    Dev(u64),
    /// Queued for listing under this slot.
    Queued(u64),
    Skip(u8),
    Omit,
}

/// Child directories of one directory queued ahead of the consumer. Very wide
/// directories (100k+ subdirectories exist in the wild) would otherwise put every
/// subdirectory in the queue at once.
const QUEUE_WINDOW: usize = 512;

struct Child {
    raw: RawEntry,
    descend: Descend,
}

struct Task {
    key: Vec<u32>,
    slot: u64,
    path: PathBuf,
    dev: u64,
}

impl PartialEq for Task {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for Task {}
impl PartialOrd for Task {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Task {
    // BinaryHeap is a max-heap; invert so the earliest key in DFS order is on top.
    fn cmp(&self, other: &Self) -> Ordering {
        other.key.cmp(&self.key)
    }
}

type Listing = Result<Vec<Child>, io::Error>;

/// A finished listing and the DFS key of the directory it belongs to.
type Done = (Vec<u32>, Listing);

#[derive(Default)]
struct State {
    peak_pending: usize,
    peak_buffered: usize,
    pending: BinaryHeap<Task>,
    results: HashMap<u64, Done>,
    buffered: usize,
    awaited: Option<u64>,
    next_slot: u64,
    shutdown: bool,
}

struct Shared<'a> {
    state: Mutex<State>,
    work: Condvar,
    done: Condvar,
    lister: &'a dyn DirLister,
    opts: &'a WalkOptions,
    aliases: AliasIndex,
    /// Paths built while classifying listings (tests check the per-entry cost).
    #[cfg(test)]
    classify_paths: AtomicU64,
    root_dev: u64,
    control: &'a dyn WalkControl,
}

impl State {
    /// Queues up to `QUEUE_WINDOW` not-yet-queued child directories from `from` on.
    fn enqueue_window(&mut self, key: &[u32], dir: &Path, children: &mut [Child], from: usize) {
        let mut queued = 0;
        for (i, child) in children.iter_mut().enumerate().skip(from) {
            if queued >= QUEUE_WINDOW {
                break;
            }
            if let Descend::Dev(dev) = child.descend {
                let slot = self.next_slot;
                self.next_slot += 1;
                let mut k = Vec::with_capacity(key.len() + 1);
                k.extend_from_slice(key);
                k.push(i as u32);
                self.pending.push(Task {
                    key: k,
                    slot,
                    path: join_native(dir, &child.raw.name),
                    dev,
                });
                child.descend = Descend::Queued(slot);
                queued += 1;
            }
        }
        self.peak_pending = self.peak_pending.max(self.pending.len());
    }
}

/// Errors worth one retry: anything but "no permission" and "gone".
fn transient(e: &io::Error) -> bool {
    !matches!(
        e.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

#[cfg(windows)]
fn alias_path_matches(aliases: &HashSet<PathBuf>, path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    let path_key = normalize_windows_path(&path.as_os_str().encode_wide().collect::<Vec<_>>());
    aliases.iter().any(|alias| {
        normalize_windows_path(&alias.as_os_str().encode_wide().collect::<Vec<_>>()) == path_key
    })
}

/// `Path` equality and hashing compare components, the same as the
/// component-wise comparison this replaces, so a set lookup is exact.
#[cfg(unix)]
fn alias_path_matches(aliases: &HashSet<PathBuf>, path: &Path) -> bool {
    aliases.contains(path)
}

/// The alias list prepared once per walk, so that classifying a listing costs
/// no path and no list scan per child unless a child can be an alias.
///
/// A child's path equals an alias only if the alias's last component is the
/// child's name (on Windows: after case folding, as `normalize_windows_path`
/// does) and, on Unix, the alias's parent is the listed directory. Those two
/// cheap tests are necessary conditions; a child that passes them is checked
/// exactly as before (component equality on Unix, the normalised comparison
/// on Windows).
struct AliasIndex {
    /// Parents of the alias paths (Unix: compared component-wise, like `Path`).
    #[cfg(unix)]
    parents: HashSet<PathBuf>,
    /// Last components of the alias paths.
    #[cfg(unix)]
    names: HashSet<Vec<u8>>,
    /// Case-folded last segments of the normalised alias keys.
    #[cfg(windows)]
    names: HashSet<Vec<u16>>,
}

impl AliasIndex {
    fn new(aliases: &HashSet<PathBuf>) -> Self {
        #[cfg(unix)]
        {
            let mut parents = HashSet::new();
            let mut names = HashSet::new();
            for alias in aliases {
                // An alias without a final normal component (`/`, `..`) can
                // never equal a child's path.
                if let (Some(parent), Some(name)) = (alias.parent(), alias.file_name()) {
                    parents.insert(parent.to_path_buf());
                    names.insert(name.as_bytes().to_vec());
                }
            }
            AliasIndex { parents, names }
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let names = aliases
                .iter()
                .map(|alias| {
                    windows_last_segment(&normalize_windows_path(
                        &alias.as_os_str().encode_wide().collect::<Vec<_>>(),
                    ))
                    .to_vec()
                })
                .collect();
            AliasIndex { names }
        }
    }

    /// Whether any child of `dir` can be an alias at all (checked once per listing).
    fn may_hold_aliases(&self, dir: &Path) -> bool {
        #[cfg(unix)]
        {
            self.parents.contains(dir)
        }
        #[cfg(windows)]
        {
            let _ = dir;
            !self.names.is_empty()
        }
    }

    /// Whether a child of a directory that may hold aliases has an alias's
    /// last component as its name. `scratch` is reused between calls.
    fn may_be_alias(&self, name: &NativeName, scratch: &mut Vec<u16>) -> bool {
        #[cfg(unix)]
        {
            let _ = scratch;
            name.as_unix_bytes()
                .is_some_and(|bytes| self.names.contains(bytes))
        }
        #[cfg(windows)]
        {
            let NativeName::Windows(units) = name else {
                return false;
            };
            scratch.clear();
            scratch.extend(units.iter().map(|unit| ascii_lower(*unit)));
            self.names.contains(scratch.as_slice())
        }
    }
}

/// The part of a normalised Windows key after its last `\\` or `:`: a joined
/// child path's key ends with the case-folded child name right after one of
/// those (or is the name alone).
#[cfg(any(windows, test))]
fn windows_last_segment(key: &[u16]) -> &[u16] {
    let start = key
        .iter()
        .rposition(|unit| *unit == b'\\' as u16 || *unit == b':' as u16)
        .map_or(0, |position| position + 1);
    &key[start..]
}

#[cfg(any(windows, test))]
fn normalize_windows_path(units: &[u16]) -> Vec<u16> {
    let mut key = units
        .iter()
        .map(|unit| {
            if *unit == b'/' as u16 {
                b'\\' as u16
            } else {
                *unit
            }
        })
        .collect::<Vec<_>>();
    const VERBATIM: &[u16] = &[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const VERBATIM_UNC: &[u16] = &[
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if key.len() >= VERBATIM_UNC.len()
        && key[..VERBATIM_UNC.len()]
            .iter()
            .zip(VERBATIM_UNC)
            .all(|(a, b)| ascii_lower(*a) == ascii_lower(*b))
    {
        key = [
            vec![b'\\' as u16, b'\\' as u16],
            key[VERBATIM_UNC.len()..].to_vec(),
        ]
        .concat();
    } else if key.len() >= VERBATIM.len()
        && key[..VERBATIM.len()]
            .iter()
            .zip(VERBATIM)
            .all(|(a, b)| ascii_lower(*a) == ascii_lower(*b))
    {
        key = key[VERBATIM.len()..].to_vec();
    }
    while key.len() > 3 && key.last() == Some(&(b'\\' as u16)) {
        key.pop();
    }
    for unit in &mut key {
        *unit = ascii_lower(*unit);
    }
    key
}

#[cfg(any(windows, test))]
fn ascii_lower(unit: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&unit) {
        unit + b'a' as u16 - b'A' as u16
    } else {
        unit
    }
}

impl Shared<'_> {
    fn same_fs(&self, dev: u64) -> bool {
        dev == self.root_dev || self.opts.same_filesystem_devs.contains(&dev)
    }

    fn worker(&self) {
        let mut buf = Vec::new();
        loop {
            let task = {
                let mut st = self.state.lock().unwrap();
                loop {
                    if st.shutdown {
                        return;
                    }
                    let runnable = match st.pending.peek() {
                        Some(top) => {
                            st.buffered < self.opts.buffer_budget || st.awaited == Some(top.slot)
                        }
                        None => false,
                    };
                    if runnable {
                        break st.pending.pop().unwrap();
                    }
                    st = self.work.wait(st).unwrap();
                }
            };
            let listing = if self.control.is_stopped() {
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
            } else {
                buf.clear();
                let mut r = self.lister.list(&task.path, &mut buf);
                if r.as_ref().is_err_and(transient) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    buf.clear();
                    r = self.lister.list(&task.path, &mut buf);
                }
                r.map(|()| {
                    buf.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                    buf.drain(..)
                        .map(|raw| Child {
                            raw,
                            descend: Descend::No,
                        })
                        .collect::<Vec<_>>()
                })
            };
            if buf.capacity() > 16 * 1024 {
                // Do not keep a huge directory's buffer around for the rest of the walk.
                buf = Vec::new();
            }
            let listing = listing.map(|mut children| {
                self.classify(&task, &mut children);
                children
            });
            let mut st = self.state.lock().unwrap();
            let listing = listing.map(|mut children| {
                st.enqueue_window(&task.key, &task.path, &mut children, 0);
                children
            });
            st.buffered += listing.as_ref().map(|c| c.len()).unwrap_or(0);
            st.peak_buffered = st.peak_buffered.max(st.buffered);
            st.results.insert(task.slot, (task.key, listing));
            drop(st);
            self.done.notify_all();
            self.work.notify_all();
        }
    }

    fn child_path(&self, dir: &Path, name: &NativeName) -> PathBuf {
        #[cfg(test)]
        self.classify_paths.fetch_add(1, AtomicOrdering::Relaxed);
        join_native(dir, name)
    }

    /// Decides for each child directory whether to descend (`Descend::Dev`).
    fn classify(&self, task: &Task, children: &mut [Child]) {
        let opts = self.opts;
        let check_aliases = self.aliases.may_hold_aliases(&task.path);
        let mut scratch = Vec::new();
        for child in children.iter_mut() {
            // Windows mounted-folder aliases are reported as reparse points, so
            // the lister may classify them as symlinks rather than directories:
            // every kind is checked, but a path is only built for a child whose
            // name is an alias's last component.
            if check_aliases
                && self.aliases.may_be_alias(&child.raw.name, &mut scratch)
                && alias_path_matches(
                    &opts.alias_paths,
                    &self.child_path(&task.path, &child.raw.name),
                )
            {
                child.descend = Descend::Omit;
                continue;
            }
            if child.raw.kind != Kind::Dir {
                if !opts.exclude.is_empty()
                    && opts.exclude.matches(
                        &self.child_path(&task.path, &child.raw.name),
                        &child.raw.name,
                    )
                {
                    child.descend = Descend::Omit;
                }
                continue;
            }
            if child.raw.error.is_some() {
                child.descend = Descend::No;
                continue;
            }
            let path = self.child_path(&task.path, &child.raw.name);
            if !opts.exclude.is_empty() && opts.exclude.matches(&path, &child.raw.name) {
                child.descend = Descend::Skip(flags::EXCLUDED);
                continue;
            }
            if child.raw.is_trigger {
                child.descend = Descend::Skip(flags::SKIPPED_MOUNT);
                continue;
            }
            let mut dev = child.raw.dev;
            if child.raw.is_mount_point || dev != task.dev {
                // The listed attributes may belong to the covered directory; look at
                // what is actually mounted there.
                match self.lister.stat(&path) {
                    Ok(st) => {
                        dev = st.dev;
                        child.raw.dev = dev;
                    }
                    Err(_) => {
                        child.descend = Descend::Skip(flags::SKIPPED_MOUNT);
                        continue;
                    }
                }
            }
            if opts.stay_on_filesystem && !self.same_fs(dev) {
                child.descend = Descend::Skip(flags::SKIPPED_MOUNT);
                continue;
            }
            child.descend = Descend::Dev(dev);
        }
    }

    fn wait_for(&self, slot: u64) -> Done {
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(listing) = st.results.remove(&slot) {
                st.buffered -= listing.1.as_ref().map(|c| c.len()).unwrap_or(0);
                st.awaited = None;
                drop(st);
                self.work.notify_all();
                return listing;
            }
            if st.awaited != Some(slot) {
                st.awaited = Some(slot);
                self.work.notify_all();
            }
            st = self.done.wait(st).unwrap();
        }
    }

    fn shutdown(&self) {
        self.state.lock().unwrap().shutdown = true;
        self.work.notify_all();
        self.done.notify_all();
    }
}

struct Frame {
    children: Vec<Child>,
    next: usize,
    key: Vec<u32>,
}

/// Emitting side: converts entries to records, tracks volumes, hardlinks and counts.
struct Emitter<'s> {
    sink: &'s mut dyn RecordSink,
    report: WalkReport,
    dev_index: HashMap<u64, u16>,
    root_dev: u64,
    hardlinks: HashSet<(u64, FileId)>,
    rec: Record,
    max_issues: usize,
    volume_keys: &'s HashMap<u64, Option<NativePath>>,
    progress: Option<&'s Progress>,
    control: &'s dyn WalkControl,
}

impl Emitter<'_> {
    fn issue(
        &mut self,
        kind: IssueKind,
        path: &Path,
        err: &io::Error,
        dev: u64,
        is_inaccessible_root: bool,
    ) {
        self.report.issue_count += 1;
        if let Some(p) = self.progress {
            p.issues.fetch_add(1, AtomicOrdering::Relaxed);
        }
        let issue = WalkIssue {
            kind,
            path: path.display().to_string(),
            message: err.to_string(),
            native_path: native_path_from_path(path),
            os_error_kind: Some(format!("{:?}", err.kind())),
            os_error_code: err.raw_os_error(),
            volume_key: (dev != 0)
                .then(|| self.volume_keys.get(&dev).cloned().flatten())
                .flatten(),
        };
        if is_inaccessible_root {
            self.report.inaccessible_roots.push(issue.clone());
            if let Some(p) = self.progress {
                p.publish_first_denial(&issue);
            }
            self.control.on_inaccessible_root(&issue);
        }
        if self.report.issues.len() < self.max_issues {
            self.report.issues.push(issue);
        }
    }

    fn emit(&mut self, depth: u16, raw: &RawEntry, extra_flags: u8, path: &Path) -> io::Result<()> {
        // A zero device is not an identity. Attribute such an entry to the
        // scanned root rather than adding an undeclared volume table slot.
        let dev = if raw.dev != 0 { raw.dev } else { self.root_dev };
        let next_index = self.dev_index.len() as u16;
        let vol = *self.dev_index.entry(dev).or_insert_with(|| {
            self.report.devices.push(dev);
            next_index
        });
        let mut fl = extra_flags;
        if raw.error.is_some() {
            fl |= flags::STAT_ERROR;
        }
        let unavailable = fl & flags::STAT_ERROR != 0;
        if !unavailable
            && raw.kind != Kind::Dir
            && raw.nlink > 1
            && raw.available.contains(crate::record::EntryFields::FILE_ID)
            && !self.hardlinks.insert((dev, raw.file_id))
        {
            fl |= flags::HARDLINK_DUP;
        }
        let rec = &mut self.rec;
        rec.depth = depth;
        rec.name = raw.name.clone();
        rec.kind = raw.kind;
        rec.flags = fl;
        rec.size = if unavailable { 0 } else { raw.size };
        rec.alloc = if unavailable { 0 } else { raw.alloc };
        rec.mtime = if unavailable { 0 } else { raw.mtime };
        rec.mtime_nanos = if unavailable { 0 } else { raw.mtime_nanos };
        rec.btime = if unavailable { 0 } else { raw.btime };
        rec.btime_nanos = if unavailable { 0 } else { raw.btime_nanos };
        rec.ino = if unavailable { 0 } else { raw.ino };
        rec.file_id = if unavailable {
            FileId::ZERO
        } else {
            raw.file_id
        };
        rec.available = if unavailable {
            crate::record::EntryFields::empty()
        } else {
            raw.available
        };
        rec.nlink = if unavailable { 0 } else { raw.nlink };
        rec.vol = vol;
        rec.timestamp_resolution = if unavailable {
            TimestampResolution::Unknown
        } else {
            raw.timestamp_resolution
        };
        rec.file_id_scheme = if unavailable || !raw.available.contains(EntryFields::FILE_ID) {
            FileIdScheme::Unavailable
        } else {
            raw.file_id_scheme
        };
        rec.file_id_scope = raw.file_id_scope;

        let r = &mut self.report;
        r.entries += 1;
        match raw.kind {
            Kind::File => r.files += 1,
            Kind::Dir => r.dirs += 1,
            Kind::Symlink => r.symlinks += 1,
            Kind::Other => r.others += 1,
        }
        if fl & flags::HARDLINK_DUP != 0 {
            r.hardlink_duplicates += 1;
        } else {
            r.logical_bytes += rec.counted_size();
            r.allocated_bytes += rec.counted_alloc();
        }
        if !unavailable
            && raw
                .available
                .contains(crate::record::EntryFields::ALLOCATED_SIZE)
        {
            r.allocated_known += 1;
        }
        if fl & flags::INACCESSIBLE != 0 {
            r.inaccessible_dirs += 1;
        }
        if fl & flags::STAT_ERROR != 0 {
            r.stat_errors += 1;
        }
        if fl & flags::SKIPPED_MOUNT != 0 {
            r.skipped_mounts += 1;
        }
        if fl & flags::EXCLUDED != 0 {
            r.excluded += 1;
        }
        if let Some(p) = self.progress {
            if fl & flags::HARDLINK_DUP == 0 {
                p.bytes_alloc
                    .fetch_add(rec.counted_alloc(), AtomicOrdering::Relaxed);
            }
            if !unavailable
                && raw
                    .available
                    .contains(crate::record::EntryFields::ALLOCATED_SIZE)
            {
                p.allocated_known.fetch_add(1, AtomicOrdering::Relaxed);
            } else {
                p.allocated_unknown.fetch_add(1, AtomicOrdering::Relaxed);
            }
            let n = p.entries.fetch_add(1, AtomicOrdering::Release);
            if raw.kind == Kind::Dir {
                p.dirs.fetch_add(1, AtomicOrdering::Relaxed);
            }
            if n % 4096 == 0
                && let Ok(mut cur) = p.current.try_lock()
            {
                cur.clear();
                cur.push_str(&path.display().to_string());
            }
        }
        self.sink.record(&self.rec, path)
    }
}

/// Walks `root` and streams records to `sink` in canonical order.
///
/// Per-entry problems (permission denied, vanished files) are recorded in the
/// report and never abort the walk. Once `control` reports stopped the walk ends
/// promptly; the returned report then has `cancelled = true`. `control` may also
/// park the walk at an inaccessible root until it is resumed or stopped. An error
/// from the sink aborts.
pub fn walk(
    root: &Path,
    lister: &dyn DirLister,
    opts: &WalkOptions,
    sink: &mut dyn RecordSink,
    control: &dyn WalkControl,
    progress: Option<&Progress>,
) -> Result<WalkReport, WalkError> {
    let started = Instant::now();
    let mut root_raw = lister.stat(root).map_err(|source| WalkError::Root {
        path: root.display().to_string(),
        source,
    })?;
    root_raw.name = native_from_path(root);

    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        work: Condvar::new(),
        done: Condvar::new(),
        lister,
        opts,
        aliases: AliasIndex::new(&opts.alias_paths),
        #[cfg(test)]
        classify_paths: AtomicU64::new(0),
        root_dev: root_raw.dev,
        control,
    });

    let mut report = WalkReport {
        evidence_version: Some(WALK_EVIDENCE_VERSION),
        ..Default::default()
    };
    let mut dev_index = HashMap::new();
    for &d in &opts.known_devices {
        if let std::collections::hash_map::Entry::Vacant(e) = dev_index.entry(d) {
            e.insert(report.devices.len() as u16);
            report.devices.push(d);
        }
    }
    let mut emitter = Emitter {
        sink,
        report,
        dev_index,
        root_dev: root_raw.dev,
        hardlinks: HashSet::new(),
        rec: Record::default(),
        max_issues: opts.max_issues,
        volume_keys: &opts.volume_keys,
        progress,
        control,
    };

    let result = std::thread::scope(|scope| {
        for _ in 0..opts.effective_threads() {
            let shared = &shared;
            let start = opts.on_thread_start;
            scope.spawn(move || {
                if let Some(f) = start {
                    f();
                }
                shared.worker()
            });
        }
        let r = consume(&shared, root, root_raw, &mut emitter, control);
        shared.shutdown();
        r
    });

    let mut report = emitter.report;
    report.inaccessible_roots = deduplicate_inaccessible_roots(report.inaccessible_roots);
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report.hardlink_inodes = emitter.hardlinks.len() as u64;
    {
        let st = shared.state.lock().unwrap();
        report.peak_pending_dirs = st.peak_pending as u64;
        report.peak_buffered_entries = st.peak_buffered as u64;
    }
    match result {
        Ok(()) => {}
        Err(ConsumeError::Cancelled) => report.cancelled = true,
        Err(ConsumeError::Sink(e)) => return Err(WalkError::Sink(e)),
    }
    let quality = if report.allocated_known == 0 {
        Quality::Unknown
    } else if report.cancelled || report.is_partial() {
        Quality::LowerBound
    } else {
        Quality::Observed
    };
    report.measurement = Some(Envelope::with_quality(
        "filesystem",
        "scan_root",
        quality,
        "bounded read-only walk",
    ));
    Ok(report)
}

enum ConsumeError {
    Cancelled,
    Sink(io::Error),
}

fn consume(
    shared: &Shared<'_>,
    root: &Path,
    root_raw: RawEntry,
    em: &mut Emitter<'_>,
    control: &dyn WalkControl,
) -> Result<(), ConsumeError> {
    let mut path = root.to_path_buf();
    let mut frames: Vec<Frame> = Vec::new();

    if root_raw.kind == Kind::Dir {
        {
            let mut st = shared.state.lock().unwrap();
            st.next_slot = 1;
            st.pending.push(Task {
                key: Vec::new(),
                slot: 0,
                path: root.to_path_buf(),
                dev: root_raw.dev,
            });
        }
        shared.work.notify_all();
        let (key, listing) = shared.wait_for(0);
        let children = open_listing(em, &root_raw, listing, 0, &path)?;
        frames.push(Frame {
            children,
            next: 0,
            key,
        });
    } else {
        em.emit(0, &root_raw, 0, &path)
            .map_err(ConsumeError::Sink)?;
    }

    while let Some(frame) = frames.last_mut() {
        control.park_if_paused();
        if control.is_stopped() {
            return Err(ConsumeError::Cancelled);
        }
        let i = frame.next;
        if i >= frame.children.len() {
            frames.pop();
            path.pop();
            continue;
        }
        frame.next += 1;
        if let Descend::Dev(_) = frame.children[i].descend {
            // Release the next window of this directory's subdirectories.
            let mut st = shared.state.lock().unwrap();
            st.enqueue_window(&frame.key, &path, &mut frame.children, i);
            drop(st);
            shared.work.notify_all();
        }
        let depth = frames.len() as u16;
        let frame = frames.last_mut().unwrap();
        let child = std::mem::take(&mut frame.children[i].raw);
        let descend = frame.children[i].descend;
        push_native(&mut path, &child.name);
        if let Some(errno) = child.error {
            em.issue(
                IssueKind::StatFailed,
                &path,
                &io::Error::from_raw_os_error(errno),
                child.dev,
                child.kind == Kind::Dir,
            );
        }
        match descend {
            Descend::Queued(slot) => {
                let (key, listing) = shared.wait_for(slot);
                let children = open_listing(em, &child, listing, depth, &path)?;
                frames.push(Frame {
                    children,
                    next: 0,
                    key,
                });
                continue; // path stays pushed while inside this directory
            }
            Descend::Dev(_) => unreachable!("queued above"),
            Descend::No => em
                .emit(depth, &child, 0, &path)
                .map_err(ConsumeError::Sink)?,
            Descend::Skip(flag) => em
                .emit(depth, &child, flag, &path)
                .map_err(ConsumeError::Sink)?,
            Descend::Omit => {}
        }
        path.pop();
    }
    Ok(())
}

/// Emits a directory record once its listing is known, returning its children.
fn open_listing(
    em: &mut Emitter<'_>,
    raw: &RawEntry,
    listing: Listing,
    depth: u16,
    path: &Path,
) -> Result<Vec<Child>, ConsumeError> {
    match listing {
        Ok(children) => {
            em.emit(depth, raw, 0, path).map_err(ConsumeError::Sink)?;
            Ok(children)
        }
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Err(ConsumeError::Cancelled),
        Err(e) => {
            let kind = if e.kind() == io::ErrorKind::PermissionDenied {
                IssueKind::PermissionDenied
            } else {
                IssueKind::ListFailed
            };
            em.issue(kind, path, &e, raw.dev, true);
            em.emit(depth, raw, flags::INACCESSIBLE, path)
                .map_err(ConsumeError::Sink)?;
            Ok(Vec::new())
        }
    }
}

fn deduplicate_inaccessible_roots(mut roots: Vec<WalkIssue>) -> Vec<WalkIssue> {
    let mut keyed = roots
        .drain(..)
        .map(|root| (normalized_native_path(&root.native_path), root))
        .collect::<Vec<_>>();
    keyed.sort_by(|(left_key, left), (right_key, right)| {
        left_key
            .cmp(right_key)
            .then_with(|| left.path.cmp(&right.path))
    });

    let mut deduplicated = Vec::with_capacity(keyed.len());
    let mut last_known_root = None;
    for (key, root) in keyed {
        if last_known_root
            .as_ref()
            .is_some_and(|parent| native_path_is_prefix_normalized(parent, &key))
        {
            continue;
        }
        if !native_path_is_unknown(&root.native_path) {
            last_known_root = Some(key);
        }
        deduplicated.push(root);
    }
    deduplicated
}

fn native_path_is_unknown(path: &NativePath) -> bool {
    match path {
        NativePath::Unix(value) => value.is_empty(),
        NativePath::Windows(value) => value.is_empty(),
    }
}

fn normalized_native_path(path: &NativePath) -> NativePath {
    match path {
        NativePath::Unix(value) => NativePath::unix(value.clone()),
        NativePath::Windows(value) => NativePath::windows(normalize_windows_for_comparison(value)),
    }
}

fn normalize_windows_for_comparison(value: &[u16]) -> Vec<u16> {
    #[cfg(any(windows, test))]
    {
        normalize_windows_path(value)
    }
    #[cfg(not(any(windows, test)))]
    {
        value.to_vec()
    }
}

fn native_path_is_prefix_normalized(parent: &NativePath, path: &NativePath) -> bool {
    match (parent, path) {
        (NativePath::Unix(parent), NativePath::Unix(path)) => {
            units_are_path_prefix(parent, path, b'/')
        }
        (NativePath::Windows(parent), NativePath::Windows(path)) => {
            units_are_path_prefix(parent, path, b'\\' as u16)
        }
        _ => false,
    }
}

fn units_are_path_prefix<T: Copy + Eq>(parent: &[T], path: &[T], separator: T) -> bool {
    let parent = trim_path_separator(parent, separator);
    let path = trim_path_separator(path, separator);
    if parent == path {
        return true;
    }
    if parent.is_empty() {
        return path.first() == Some(&separator);
    }
    path.strip_prefix(parent)
        .is_some_and(|rest| rest.first() == Some(&separator))
}

fn trim_path_separator<T: Copy + Eq>(value: &[T], separator: T) -> &[T] {
    let mut value = value;
    while value.last() == Some(&separator) {
        value = &value[..value.len() - 1];
    }
    value
}

/// Portable lister built on `std::fs::read_dir` + `lstat`.
#[cfg(any(unix, windows))]
pub struct StdLister;

#[cfg(any(unix, windows))]
fn kind_from_file_type(ft: std::fs::FileType) -> Kind {
    if ft.is_dir() {
        Kind::Dir
    } else if ft.is_file() {
        Kind::File
    } else if ft.is_symlink() {
        Kind::Symlink
    } else {
        Kind::Other
    }
}

#[cfg(unix)]
impl StdLister {
    fn raw_from_metadata(name: Vec<u8>, md: &std::fs::Metadata) -> RawEntry {
        use std::os::unix::fs::MetadataExt;
        let kind = kind_from_file_type(md.file_type());
        let btime = md
            .created()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut available = crate::record::EntryFields::KIND
            .union(crate::record::EntryFields::LOGICAL_SIZE)
            .union(crate::record::EntryFields::ALLOCATED_SIZE)
            .union(crate::record::EntryFields::MTIME)
            .union(crate::record::EntryFields::FILE_ID)
            .union(crate::record::EntryFields::LINK_COUNT);
        if md.created().is_ok() {
            available = available
                .union(crate::record::EntryFields::BIRTH_TIME)
                .union(crate::record::EntryFields::BIRTH_TIME_NANOS);
        }
        available = available.union(crate::record::EntryFields::MTIME_NANOS);
        RawEntry {
            name: NativeName::unix(name),
            kind,
            size: if kind == Kind::Dir { 0 } else { md.len() },
            alloc: md.blocks().saturating_mul(512),
            mtime: md.mtime(),
            mtime_nanos: md.mtime_nsec() as u32,
            btime,
            btime_nanos: md
                .created()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.subsec_nanos())
                .unwrap_or(0),
            ino: md.ino(),
            file_id: FileId {
                low: md.ino(),
                high: 0,
            },
            available,
            nlink: md.nlink() as u32,
            dev: md.dev(),
            timestamp_resolution: TimestampResolution::Nanoseconds,
            file_id_scheme: FileIdScheme::PosixInode64,
            file_id_scope: FileIdScope::Volume,
            is_mount_point: false,
            is_trigger: false,
            error: None,
        }
    }

    fn raw_from_error(entry: &std::fs::DirEntry, parent: &Path, error: &io::Error) -> RawEntry {
        use std::os::unix::fs::MetadataExt;
        RawEntry {
            name: NativeName::unix(entry.file_name().as_bytes().to_vec()),
            kind: entry
                .file_type()
                .ok()
                .map(kind_from_file_type)
                .unwrap_or(Kind::Other),
            error: Some(error.raw_os_error().unwrap_or(libc_eio())),
            dev: std::fs::symlink_metadata(parent)
                .map(|metadata| metadata.dev())
                .unwrap_or_default(),
            ..RawEntry::default()
        }
    }
}

#[cfg(unix)]
impl DirLister for StdLister {
    fn name(&self) -> &'static str {
        "readdir"
    }

    fn stat(&self, path: &Path) -> io::Result<RawEntry> {
        let md = std::fs::symlink_metadata(path)?;
        Ok(Self::raw_from_metadata(
            path.as_os_str().as_bytes().to_vec(),
            &md,
        ))
    }

    fn list(&self, dir: &Path, out: &mut Vec<RawEntry>) -> io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().as_bytes().to_vec();
            match entry.metadata() {
                Ok(md) => out.push(Self::raw_from_metadata(name, &md)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // vanished during the scan
                Err(e) => out.push(Self::raw_from_error(&entry, dir, &e)),
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
impl StdLister {
    fn raw_from_metadata(name: Vec<u16>, md: &std::fs::Metadata) -> RawEntry {
        let kind = kind_from_file_type(md.file_type());
        let timestamp = |time: std::io::Result<std::time::SystemTime>| {
            time.ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
                .unwrap_or((0, 0))
        };
        let (mtime, mtime_nanos) = timestamp(md.modified());
        let (btime, btime_nanos) = timestamp(md.created());
        RawEntry {
            name: NativeName::windows(name),
            kind,
            size: if kind == Kind::Dir { 0 } else { md.len() },
            alloc: md.len(),
            mtime,
            mtime_nanos,
            btime,
            btime_nanos,
            available: crate::record::EntryFields::KIND
                .union(crate::record::EntryFields::LOGICAL_SIZE)
                .union(crate::record::EntryFields::ALLOCATED_SIZE)
                .union(crate::record::EntryFields::MTIME)
                .union(crate::record::EntryFields::MTIME_NANOS)
                .union(crate::record::EntryFields::BIRTH_TIME)
                .union(crate::record::EntryFields::BIRTH_TIME_NANOS),
            timestamp_resolution: TimestampResolution::Nanoseconds,
            file_id_scheme: FileIdScheme::Unavailable,
            file_id_scope: FileIdScope::Volume,
            ..RawEntry::default()
        }
    }

    fn raw_from_error(entry: &std::fs::DirEntry, parent: &Path, error: &io::Error) -> RawEntry {
        use std::os::windows::ffi::OsStrExt;
        RawEntry {
            name: NativeName::windows(entry.file_name().encode_wide().collect()),
            kind: entry
                .file_type()
                .ok()
                .map(kind_from_file_type)
                .unwrap_or(Kind::Other),
            error: Some(error.raw_os_error().unwrap_or(5)),
            dev: Self::windows_volume_serial(parent).unwrap_or_default(),
            ..RawEntry::default()
        }
    }

    fn windows_volume_serial(path: &Path) -> io::Result<u64> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        };

        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(u64::from(info.dwVolumeSerialNumber))
        }
    }
}

#[cfg(windows)]
impl DirLister for StdLister {
    fn name(&self) -> &'static str {
        "readdir"
    }

    fn stat(&self, path: &Path) -> io::Result<RawEntry> {
        let md = std::fs::symlink_metadata(path)?;
        use std::os::windows::ffi::OsStrExt;
        Ok(Self::raw_from_metadata(
            path.as_os_str().encode_wide().collect(),
            &md,
        ))
    }

    fn list(&self, dir: &Path, out: &mut Vec<RawEntry>) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name: Vec<u16> = entry.file_name().encode_wide().collect();
            match entry.metadata() {
                Ok(md) => out.push(Self::raw_from_metadata(name, &md)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => out.push(Self::raw_from_error(&entry, dir, &e)),
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn libc_eio() -> i32 {
    5
}

#[cfg(unix)]
fn join_native(path: &Path, name: &NativeName) -> PathBuf {
    match name.as_unix_bytes() {
        Some(bytes) => path.join(OsStr::from_bytes(bytes)),
        None => panic!("Unix walker received a Windows-native name"),
    }
}
/// `join_native` in place: the consumer keeps one path buffer for the walk
/// instead of allocating a new path per entry.
#[cfg(unix)]
fn push_native(path: &mut PathBuf, name: &NativeName) {
    match name.as_unix_bytes() {
        Some(bytes) => path.push(OsStr::from_bytes(bytes)),
        None => panic!("Unix walker received a Windows-native name"),
    }
}
#[cfg(windows)]
fn push_native(path: &mut PathBuf, name: &NativeName) {
    use std::os::windows::ffi::OsStringExt;
    match name {
        NativeName::Windows(units) => path.push(OsString::from_wide(units)),
        NativeName::Unix(_) => panic!("Windows walker received a Unix-native name"),
    }
}
#[cfg(windows)]
fn join_native(path: &Path, name: &NativeName) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    match name {
        NativeName::Windows(units) => path.join(OsString::from_wide(units)),
        NativeName::Unix(_) => panic!("Windows walker received a Unix-native name"),
    }
}
#[cfg(unix)]
fn native_from_path(path: &Path) -> NativeName {
    NativeName::unix(path.as_os_str().as_bytes().to_vec())
}
#[cfg(unix)]
fn native_path_from_path(path: &Path) -> NativePath {
    NativePath::unix(path.as_os_str().as_bytes().to_vec())
}
#[cfg(windows)]
fn native_from_path(path: &Path) -> NativeName {
    use std::os::windows::ffi::OsStrExt;
    NativeName::windows(path.as_os_str().encode_wide().collect())
}
#[cfg(windows)]
fn native_path_from_path(path: &Path) -> NativePath {
    use std::os::windows::ffi::OsStrExt;
    NativePath::windows(path.as_os_str().encode_wide().collect())
}

#[cfg(unix)]
fn native_name_matches(value: &OsString, name: &NativeName) -> bool {
    name.as_unix_bytes()
        .is_some_and(|bytes| value.as_bytes() == bytes)
}

#[cfg(windows)]
fn native_name_matches(value: &OsString, name: &NativeName) -> bool {
    use std::os::windows::ffi::OsStrExt;
    matches!(name, NativeName::Windows(units) if value.encode_wide().eq(units.iter().copied()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::native::NativePath;
    use crate::testutil::TestDir;
    use std::sync::atomic::AtomicBool;

    fn collect(root: &Path, opts: &WalkOptions) -> (Vec<(String, Record)>, WalkReport) {
        let mut out = Vec::new();
        let mut sink = |rec: &Record, path: &Path| {
            out.push((path.display().to_string(), rec.clone()));
            Ok(())
        };
        let cancel = AtomicBool::new(false);
        let report = walk(root, &StdLister, opts, &mut sink, &cancel, None).unwrap();
        (out, report)
    }

    #[test]
    fn emits_canonical_order_and_totals() {
        let t = TestDir::new("walk-order");
        t.file("b.txt", 10);
        t.file("a/z.bin", 3);
        t.file("a/b/c.dat", 5);
        t.file("a-b/x", 1);
        t.dir("empty");
        let (records, report) = collect(
            t.path(),
            &WalkOptions {
                threads: 4,
                ..Default::default()
            },
        );
        let rel: Vec<String> = records
            .iter()
            .map(|(p, _)| {
                p.strip_prefix(&*t.path().display().to_string())
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            rel,
            [
                "",
                "/a",
                "/a/b",
                "/a/b/c.dat",
                "/a/z.bin",
                "/a-b",
                "/a-b/x",
                "/b.txt",
                "/empty"
            ]
        );
        let depths: Vec<u16> = records.iter().map(|(_, r)| r.depth).collect();
        assert_eq!(depths, [0, 1, 2, 3, 2, 1, 2, 1, 1]);
        assert_eq!(report.files, 4);
        assert_eq!(report.dirs, 5);
        assert_eq!(
            report.logical_bytes
                - records
                    .iter()
                    .filter(|(_, r)| r.is_dir())
                    .map(|(_, r)| r.size)
                    .sum::<u64>(),
            19
        );
        assert_eq!(report.evidence_version, Some(WALK_EVIDENCE_VERSION));
        assert!(!report.is_partial());
    }

    #[test]
    fn deterministic_across_thread_counts_and_budgets() {
        let t = TestDir::new("walk-determinism");
        for i in 0..20 {
            for j in 0..15 {
                t.file(&format!("d{i:02}/s{j:02}/f.txt"), (i * j) as usize);
            }
        }
        let base = collect(
            t.path(),
            &WalkOptions {
                threads: 1,
                ..Default::default()
            },
        )
        .0;
        for (threads, budget) in [(2, 1), (8, 10), (16, 100_000)] {
            let opts = WalkOptions {
                threads,
                buffer_budget: budget,
                ..Default::default()
            };
            let other = collect(t.path(), &opts).0;
            assert_eq!(base.len(), other.len());
            for (a, b) in base.iter().zip(other.iter()) {
                assert_eq!(a.0, b.0);
            }
        }
    }

    #[test]
    fn hardlinks_counted_once() {
        let t = TestDir::new("walk-hardlinks");
        t.file("a/original", 5000);
        std::fs::hard_link(t.path().join("a/original"), t.path().join("b-link")).unwrap();
        let (records, report) = collect(t.path(), &WalkOptions::default());
        let dups: Vec<&String> = records
            .iter()
            .filter(|(_, r)| r.has(flags::HARDLINK_DUP))
            .map(|(p, _)| p)
            .collect();
        assert_eq!(dups.len(), 1);
        assert!(
            dups[0].ends_with("/b-link"),
            "first path in canonical order owns the allocation"
        );
        assert_eq!(report.hardlink_duplicates, 1);
    }

    #[test]
    fn symlinks_are_not_followed() {
        let t = TestDir::new("walk-symlinks");
        t.file("real/data", 100);
        std::os::unix::fs::symlink(t.path().join("real"), t.path().join("link")).unwrap();
        let (records, _) = collect(t.path(), &WalkOptions::default());
        let link = records.iter().find(|(p, _)| p.ends_with("/link")).unwrap();
        assert_eq!(link.1.kind, Kind::Symlink);
        assert!(!records.iter().any(|(p, _)| p.ends_with("/link/data")));
    }

    #[test]
    fn excludes_and_aliases() {
        let t = TestDir::new("walk-exclude");
        t.file("keep/a", 1);
        t.file("node_modules/x/y", 1);
        t.file("skipme/z", 1);
        t.file("alias/q", 1);
        let mut opts = WalkOptions {
            exclude: ExcludeRules::from_patterns(&[
                "node_modules".into(),
                t.path().join("skipme").display().to_string(),
            ]),
            ..Default::default()
        };
        opts.alias_paths.insert(t.path().join("alias"));
        let (records, report) = collect(t.path(), &opts);
        let names: Vec<&str> = records
            .iter()
            .map(|(p, _)| p.rsplit('/').next().unwrap())
            .collect();
        assert!(names.contains(&"keep") && names.contains(&"a"));
        assert!(
            names.contains(&"node_modules"),
            "excluded dirs stay visible as markers"
        );
        assert!(!names.contains(&"y") && !names.contains(&"z"));
        assert!(!names.contains(&"alias") && !names.contains(&"q"));
        assert_eq!(report.excluded, 2);
    }

    #[test]
    fn classifying_a_listing_builds_paths_only_for_directories_and_alias_names() {
        let l = FakeLister::new();
        let mut opts = WalkOptions::default();
        // A store path and firmlinks elsewhere, as a real scan has.
        opts.alias_paths
            .insert(PathBuf::from("/elsewhere/.diskdrift"));
        opts.alias_paths.insert(PathBuf::from("/root/sub/alias"));
        opts.alias_paths.insert(PathBuf::from("/root/alias"));
        let control = std::sync::atomic::AtomicBool::new(false);
        let shared = Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            done: Condvar::new(),
            lister: &l,
            opts: &opts,
            aliases: AliasIndex::new(&opts.alias_paths),
            classify_paths: AtomicU64::new(0),
            root_dev: 1,
            control: &control,
        };
        let child = |name: &str, kind: Kind| Child {
            raw: RawEntry {
                name: NativeName::unix(name.as_bytes().to_vec()),
                kind,
                dev: 1,
                ..Default::default()
            },
            descend: Descend::No,
        };
        let mut children: Vec<Child> = (0..1000)
            .map(|i| child(&format!("file-{i}"), Kind::File))
            .collect();
        children.push(child("dir", Kind::Dir));
        children.push(child("alias", Kind::Symlink));
        children.push(child(".diskdrift", Kind::Dir));
        let task = Task {
            key: Vec::new(),
            slot: 0,
            path: PathBuf::from("/root"),
            dev: 1,
        };
        shared.classify(&task, &mut children);

        let descend = |name: &str| {
            children
                .iter()
                .find(|c| c.raw.name.as_unix_bytes() == Some(name.as_bytes()))
                .unwrap()
                .descend
        };
        assert!(matches!(descend("alias"), Descend::Omit));
        assert!(matches!(descend("file-7"), Descend::No));
        assert!(matches!(descend("dir"), Descend::Dev(1)));
        assert!(matches!(descend(".diskdrift"), Descend::Dev(1)));
        // One path per alias-name candidate (`alias`, `.diskdrift`) and one per
        // directory (`dir`, `.diskdrift`); none for the files.
        assert_eq!(shared.classify_paths.load(AtomicOrdering::Relaxed), 4);

        // A directory that holds no alias checks none of its children.
        let task = Task {
            path: PathBuf::from("/root/dir"),
            ..task
        };
        let mut children = vec![child("alias", Kind::Symlink)];
        shared.classify_paths.store(0, AtomicOrdering::Relaxed);
        shared.classify(&task, &mut children);
        assert!(matches!(children[0].descend, Descend::No));
        assert_eq!(shared.classify_paths.load(AtomicOrdering::Relaxed), 0);
    }

    #[test]
    fn windows_alias_keys_end_with_the_folded_child_name() {
        let key = |text: &str| normalize_windows_path(&text.encode_utf16().collect::<Vec<_>>());
        let segment = |text: &str| String::from_utf16(windows_last_segment(&key(text))).unwrap();
        assert_eq!(segment(r"C:\Mount\Alias\"), "alias");
        assert_eq!(segment(r"\\?\C:\Mount\Alias"), "alias");
        assert_eq!(segment(r"\\server\share\Dir"), "dir");
        assert_eq!(segment("C:Alias"), "alias");
        assert_eq!(segment("Alias"), "alias");
    }

    #[test]
    fn reparse_aliases_classified_as_symlinks_are_omitted() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 1, false, false);
        l.add("/root/mounted-folder-alias", Kind::Symlink, 1, false, false);
        let mut opts = WalkOptions::default();
        opts.alias_paths
            .insert(PathBuf::from("/root/mounted-folder-alias"));

        let mut records = Vec::new();
        walk(
            Path::new("/root"),
            &l,
            &opts,
            &mut |_: &Record, path: &Path| {
                records.push((path.display().to_string(), Record::default()));
                Ok(())
            },
            &AtomicBool::new(false),
            None,
        )
        .unwrap();

        assert!(!records.iter().any(|(path, _)| {
            path == "/root/mounted-folder-alias" || path.starts_with("/root/mounted-folder-alias/")
        }));
    }

    #[test]
    fn unreadable_directory_is_partial_not_fatal() {
        use std::os::unix::fs::PermissionsExt;
        let t = TestDir::new("walk-perm");
        t.file("open/a", 1);
        t.file("locked/secret", 1);
        let locked = t.path().join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (records, report) = collect(t.path(), &WalkOptions::default());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if unsafe_is_root() {
            return; // root can read anything; nothing to assert
        }
        let rec = records
            .iter()
            .find(|(p, _)| p.ends_with("/locked"))
            .unwrap();
        assert!(rec.1.has(flags::INACCESSIBLE));
        assert!(report.is_partial());
        assert_eq!(report.issues[0].kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn issue_evidence_preserves_native_path_os_error_and_volume_key() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 7, false, false);
        l.add("/root/protected", Kind::Dir, 7, false, false);
        l.deny("/root/protected", 13);
        let progress = Progress::default();
        let opts = WalkOptions {
            threads: 1,
            volume_keys: HashMap::from([(7, Some(NativePath::unix(b"volume-key".to_vec())))]),
            ..Default::default()
        };
        let (_, report) = collect_with(&l, Path::new("/root"), &opts, Some(&progress));

        let issue = &report.issues[0];
        assert_eq!(issue.path, "/root/protected");
        assert_eq!(
            issue.native_path,
            NativePath::unix(b"/root/protected".to_vec())
        );
        assert_eq!(issue.os_error_kind.as_deref(), Some("PermissionDenied"));
        assert_eq!(issue.os_error_code, Some(13));
        assert_eq!(
            issue.volume_key,
            Some(NativePath::unix(b"volume-key".to_vec()))
        );
        assert_eq!(progress.first_denial(), Some(issue.clone()));
    }

    #[test]
    fn issue_evidence_keeps_unknown_device_unknown() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 7, false, false);
        l.add("/root/protected", Kind::Dir, 0, false, false);
        l.deny("/root/protected", 13);
        let opts = WalkOptions {
            threads: 1,
            stay_on_filesystem: false,
            volume_keys: HashMap::from([(7, Some(NativePath::unix(b"root-volume".to_vec())))]),
            ..Default::default()
        };

        let (_, report) = collect_with(&l, Path::new("/root"), &opts, None);

        assert_eq!(report.issues[0].volume_key, None);
    }

    #[test]
    fn mount_point_issue_uses_resolved_device_volume_key() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 1, false, false);
        l.add("/root/mounted", Kind::Dir, 2, true, false);
        l.deny("/root/mounted", 13);
        let opts = WalkOptions {
            threads: 1,
            same_filesystem_devs: vec![2],
            volume_keys: HashMap::from([
                (1, Some(NativePath::unix(b"root-volume".to_vec()))),
                (2, Some(NativePath::unix(b"mounted-volume".to_vec()))),
            ]),
            ..Default::default()
        };

        let (_, report) = collect_with(&l, Path::new("/root"), &opts, None);

        assert_eq!(
            report.issues[0].volume_key,
            Some(NativePath::unix(b"mounted-volume".to_vec()))
        );
    }

    #[test]
    fn old_issue_json_defaults_new_evidence_fields() {
        let issue: WalkIssue = serde_json::from_str(
            r#"{"kind":"permission_denied","path":"/root/protected","message":"denied"}"#,
        )
        .unwrap();

        assert_eq!(issue.native_path, NativePath::default());
        assert_eq!(issue.os_error_kind, None);
        assert_eq!(issue.os_error_code, None);
        assert_eq!(issue.volume_key, None);
    }

    #[test]
    fn inaccessible_roots_ignore_issue_limit_and_exclude_stat_failed_files() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 7, false, false);
        l.add("/root/first", Kind::Dir, 7, false, false);
        l.add("/root/second", Kind::Dir, 7, false, false);
        l.add("/root/bad", Kind::File, 7, false, false);
        l.deny("/root/first", 13);
        l.deny("/root/second", 13);
        l.entries.get_mut(Path::new("/root/bad")).unwrap().0.error = Some(5);
        let opts = WalkOptions {
            threads: 1,
            max_issues: 1,
            ..Default::default()
        };
        let (_, report) = collect_with(&l, Path::new("/root"), &opts, None);

        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.inaccessible_roots.len(), 2);
        assert!(
            report
                .inaccessible_roots
                .iter()
                .all(|issue| issue.kind != IssueKind::StatFailed)
        );
    }

    #[test]
    fn inaccessible_roots_are_sorted_and_prefix_deduplicated() {
        let issue = |path: &[u8]| WalkIssue {
            kind: IssueKind::PermissionDenied,
            path: String::from_utf8_lossy(path).into_owned(),
            message: "denied".into(),
            native_path: NativePath::unix(path.to_vec()),
            os_error_kind: Some("PermissionDenied".into()),
            os_error_code: Some(13),
            volume_key: None,
        };

        let roots = deduplicate_inaccessible_roots(vec![
            issue(b"/root/z/child"),
            issue(b"/root/a"),
            issue(b"/root/z"),
            issue(b"/root/alpha"),
        ]);

        assert_eq!(
            roots
                .iter()
                .map(|issue| issue.native_path.clone())
                .collect::<Vec<_>>(),
            vec![
                NativePath::unix(b"/root/a".to_vec()),
                NativePath::unix(b"/root/alpha".to_vec()),
                NativePath::unix(b"/root/z".to_vec()),
            ]
        );
    }

    #[test]
    fn windows_inaccessible_roots_normalize_case_and_verbatim_prefixes() {
        let issue = |path: &str| WalkIssue {
            kind: IssueKind::PermissionDenied,
            path: path.into(),
            message: "denied".into(),
            native_path: NativePath::windows(path.encode_utf16().collect()),
            os_error_kind: Some("PermissionDenied".into()),
            os_error_code: Some(5),
            volume_key: None,
        };

        let roots =
            deduplicate_inaccessible_roots(vec![issue(r"C:\Root\Child"), issue(r"\\?\c:\root")]);

        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, r"\\?\c:\root");
    }

    #[test]
    fn stat_failed_real_lister_entries_classify_directories_as_rescan_roots() {
        let fixture = TestDir::new("walk-stat-failed-entry-types");
        fixture.dir("bad-dir");
        fixture.file("bad-file", 1);
        let mut listed = std::fs::read_dir(fixture.path())
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        listed.sort_by_key(|entry| entry.file_name());
        let bad_dir = listed
            .iter()
            .find(|entry| entry.file_name() == "bad-dir")
            .unwrap();
        let bad_file = listed
            .iter()
            .find(|entry| entry.file_name() == "bad-file")
            .unwrap();

        let denied = io::Error::from_raw_os_error(13);
        let bad_dir = StdLister::raw_from_error(bad_dir, fixture.path(), &denied);
        let bad_file = StdLister::raw_from_error(bad_file, fixture.path(), &denied);
        assert_eq!(bad_dir.kind, Kind::Dir);
        assert_eq!(bad_file.kind, Kind::File);
        assert_ne!(bad_dir.dev, 0);
        assert_eq!(bad_file.dev, bad_dir.dev);

        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 7, false, false);
        l.add_raw("/root/bad-dir", bad_dir);
        l.add_raw("/root/bad-file", bad_file);

        let (_, report) = collect_with(&l, Path::new("/root"), &WalkOptions::default(), None);

        assert_eq!(
            report
                .inaccessible_roots
                .iter()
                .map(|issue| issue.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/root/bad-dir"]
        );
    }

    #[test]
    fn walk_report_evidence_version_is_optional_for_old_metadata() {
        let report = WalkReport {
            evidence_version: Some(WALK_EVIDENCE_VERSION),
            ..Default::default()
        };
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["evidenceVersion"], WALK_EVIDENCE_VERSION);

        let old: WalkReport = serde_json::from_str(r#"{"issues":[]}"#).unwrap();
        assert_eq!(old.evidence_version, None);
    }

    /// Metadata written before measurement envelopes has counts but no
    /// `measurement`. Rewriting it (as a store migration does) must keep every
    /// stored field and must not invent an envelope.
    #[test]
    fn legacy_counts_without_measurement_round_trip_unchanged() {
        let legacy = serde_json::json!({
            "entries": 117465, "files": 100000, "dirs": 17000, "symlinks": 400,
            "others": 65, "logicalBytes": 123456789, "allocatedBytes": 120000000,
            "hardlinkDuplicates": 12, "inaccessibleDirs": 3, "statErrors": 1,
            "skippedMounts": 2, "excluded": 0, "issueCount": 4,
            "issues": [{"kind": "permission_denied", "path": "/x", "message": "denied"}],
            "inaccessibleRoots": [], "devices": [16777232, 16777234],
            "cancelled": false, "elapsedMs": 81000, "peakPendingDirs": 10,
            "peakBufferedEntries": 20, "hardlinkInodes": 5
        });
        let report: WalkReport = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(report.measurement, None);
        let written = serde_json::to_value(&report).unwrap();
        for (key, value) in legacy.as_object().unwrap() {
            if key == "issues" {
                continue;
            }
            assert_eq!(written.get(key), Some(value), "field {key} changed");
        }
        assert_eq!(written["issues"][0]["path"], "/x");
        assert!(written.get("measurement").is_none());
        let again: WalkReport = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(again, report);
        assert_eq!(serde_json::to_value(&again).unwrap(), written);
    }

    /// An explicitly unknown report still does not present its numbers, and
    /// that, too, survives a rewrite unchanged.
    #[test]
    fn unknown_quality_reports_omit_counts_stably() {
        let report = WalkReport {
            entries: 7,
            measurement: Some(Envelope::unknown("filesystem", "scan_root", "test")),
            ..Default::default()
        };
        let written = serde_json::to_value(&report).unwrap();
        assert!(written.get("entries").is_none());
        assert_eq!(written["measurement"]["quality"], "unknown");
        let again: WalkReport = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(serde_json::to_value(&again).unwrap(), written);
    }

    fn collect_with(
        lister: &dyn DirLister,
        root: &Path,
        opts: &WalkOptions,
        progress: Option<&Progress>,
    ) -> (Vec<(String, Record)>, WalkReport) {
        let mut out = Vec::new();
        let mut sink = |rec: &Record, path: &Path| {
            out.push((path.display().to_string(), rec.clone()));
            Ok(())
        };
        let cancel = AtomicBool::new(false);
        let report = walk(root, lister, opts, &mut sink, &cancel, progress).unwrap();
        (out, report)
    }

    fn unsafe_is_root() -> bool {
        std::env::var("USER").map(|u| u == "root").unwrap_or(false)
    }

    /// A tree `a/f`, `b/secret` (with `b` mode 000), `c/f`, `d/f`. `b`'s mode is
    /// restored on drop so the scratch dir can be removed.
    #[cfg(unix)]
    struct LockedFixture {
        dir: TestDir,
    }

    #[cfg(unix)]
    impl LockedFixture {
        fn new(name: &str) -> Option<LockedFixture> {
            use std::os::unix::fs::PermissionsExt;
            if unsafe { libc::geteuid() } == 0 {
                return None; // root can read anything; nothing would pause
            }
            let dir = TestDir::new(name);
            dir.file("a/f", 1);
            dir.file("b/secret", 1);
            dir.file("c/f", 1);
            dir.file("d/f", 1);
            let fixture = LockedFixture { dir };
            std::fs::set_permissions(fixture.locked(), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            Some(fixture)
        }

        fn locked(&self) -> PathBuf {
            self.dir.path().join("b")
        }
    }

    #[cfg(unix)]
    impl Drop for LockedFixture {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(self.locked(), std::fs::Permissions::from_mode(0o755));
        }
    }

    /// Runs `walk` on its own thread with `control`, collecting records into a
    /// vector the caller can inspect while the walk is parked.
    #[cfg(unix)]
    fn spawn_controlled_walk<'s>(
        scope: &'s std::thread::Scope<'s, '_>,
        root: &'s Path,
        opts: &'s WalkOptions,
        control: &'s crate::control::ScanControl,
        out: &'s Mutex<Vec<(String, Record)>>,
    ) -> std::thread::ScopedJoinHandle<'s, WalkReport> {
        scope.spawn(move || {
            let _finished = control.finish_guard();
            let mut sink = |rec: &Record, path: &Path| {
                out.lock()
                    .unwrap()
                    .push((path.display().to_string(), rec.clone()));
                Ok(())
            };
            walk(root, &StdLister, opts, &mut sink, control, None).unwrap()
        })
    }

    /// The report without fields that depend on timing.
    #[cfg(unix)]
    fn timeless(mut report: WalkReport) -> WalkReport {
        report.elapsed_ms = 0;
        report.peak_pending_dirs = 0;
        report.peak_buffered_entries = 0;
        if let Some(measurement) = report.measurement.as_mut() {
            measurement.observed_at = None;
        }
        report
    }

    #[cfg(unix)]
    #[test]
    fn walk_parks_at_first_denial_and_resumes_to_the_same_report() {
        use crate::control::{ControlEvent, ControlState, ScanControl};
        let Some(fx) = LockedFixture::new("walk-park") else {
            return;
        };
        let root = fx.dir.path();
        let opts = WalkOptions {
            threads: 2,
            ..Default::default()
        };
        let (expected_records, expected_report) = collect(root, &opts);

        let control = ScanControl::new();
        control.arm_pause_on_first_denial();
        let out = Mutex::new(Vec::new());
        let report = std::thread::scope(|scope| {
            let walker = spawn_controlled_walk(scope, root, &opts, &control, &out);
            assert_eq!(control.wait_for_pause_or_finish(), ControlEvent::Paused);
            assert_eq!(
                control.first_denial().unwrap().path,
                fx.locked().display().to_string()
            );
            // Give the walker time to run on if it were not parked.
            std::thread::sleep(std::time::Duration::from_millis(100));
            let c_prefix = root.join("c").display().to_string();
            let d_prefix = root.join("d").display().to_string();
            assert!(
                !out.lock()
                    .unwrap()
                    .iter()
                    .any(|(p, _)| p.starts_with(&c_prefix) || p.starts_with(&d_prefix)),
                "records past the denied directory were emitted while paused"
            );
            assert_eq!(control.state(), ControlState::Paused);
            control.resume();
            walker.join().unwrap()
        });
        assert_eq!(control.wait_for_pause_or_finish(), ControlEvent::Finished);
        assert!(!report.cancelled);
        assert_eq!(out.into_inner().unwrap(), expected_records);
        assert_eq!(timeless(report), timeless(expected_report));
    }

    #[cfg(unix)]
    #[test]
    fn walk_pause_then_cancel_reports_cancelled() {
        use crate::control::{ControlEvent, ControlState, ScanControl};
        let Some(fx) = LockedFixture::new("walk-pause-cancel") else {
            return;
        };
        let root = fx.dir.path();
        let opts = WalkOptions::default();
        let control = ScanControl::new();
        control.arm_pause_on_first_denial();
        let out = Mutex::new(Vec::new());
        let report = std::thread::scope(|scope| {
            let walker = spawn_controlled_walk(scope, root, &opts, &control, &out);
            assert_eq!(control.wait_for_pause_or_finish(), ControlEvent::Paused);
            control.cancel();
            walker.join().unwrap()
        });
        assert!(report.cancelled);
        assert_eq!(control.state(), ControlState::UserCancelled);
        let c_prefix = root.join("c").display().to_string();
        assert!(
            !out.into_inner()
                .unwrap()
                .iter()
                .any(|(p, _)| p.starts_with(&c_prefix))
        );
    }

    #[test]
    fn cancellation_stops_walk() {
        let t = TestDir::new("walk-cancel");
        for i in 0..50 {
            t.file(&format!("d{i}/f"), 1);
        }
        let cancel = AtomicBool::new(false);
        let mut n = 0;
        let mut sink = |_: &Record, _: &Path| {
            n += 1;
            if n == 5 {
                cancel.store(true, AtomicOrdering::Relaxed);
            }
            Ok(())
        };
        let report = walk(
            t.path(),
            &StdLister,
            &WalkOptions::default(),
            &mut sink,
            &cancel,
            None,
        )
        .unwrap();
        assert!(report.cancelled);
        assert!(report.entries < 100);
    }

    #[test]
    fn sink_error_aborts() {
        let t = TestDir::new("walk-sinkerr");
        t.file("a", 1);
        let cancel = AtomicBool::new(false);
        let mut sink = |_: &Record, _: &Path| Err(io::Error::other("disk full"));
        let err = walk(
            t.path(),
            &StdLister,
            &WalkOptions::default(),
            &mut sink,
            &cancel,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, WalkError::Sink(_)));
    }

    /// In-memory lister: paths map to (entry, children).
    struct FakeLister {
        entries: HashMap<PathBuf, (RawEntry, Vec<String>)>,
        list_errors: HashMap<PathBuf, i32>,
    }

    impl FakeLister {
        fn new() -> Self {
            FakeLister {
                entries: HashMap::new(),
                list_errors: HashMap::new(),
            }
        }
        fn deny(&mut self, path: &str, code: i32) {
            self.list_errors.insert(PathBuf::from(path), code);
        }
        fn add(&mut self, path: &str, kind: Kind, dev: u64, mount: bool, trigger: bool) {
            let p = PathBuf::from(path);
            let name = p
                .file_name()
                .map(|n| n.as_bytes().to_vec())
                .unwrap_or_else(|| path.as_bytes().to_vec());
            let e = RawEntry {
                name: NativeName::unix(name),
                kind,
                dev,
                size: 10,
                alloc: 4096,
                nlink: 1,
                is_mount_point: mount,
                is_trigger: trigger,
                ..Default::default()
            };
            if let Some(parent) = p.parent()
                && let Some(pe) = self.entries.get_mut(parent)
            {
                pe.1.push(p.file_name().unwrap().display().to_string());
            }
            self.entries.insert(p, (e, Vec::new()));
        }
        fn add_raw(&mut self, path: &str, e: RawEntry) {
            let p = PathBuf::from(path);
            if let Some(parent) = p.parent()
                && let Some(pe) = self.entries.get_mut(parent)
            {
                pe.1.push(p.file_name().unwrap().display().to_string());
            }
            self.entries.insert(p, (e, Vec::new()));
        }
    }

    impl DirLister for FakeLister {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn stat(&self, path: &Path) -> io::Result<RawEntry> {
            self.entries
                .get(path)
                .map(|e| e.0.clone())
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn list(&self, dir: &Path, out: &mut Vec<RawEntry>) -> io::Result<()> {
            if let Some(code) = self.list_errors.get(dir) {
                return Err(io::Error::from_raw_os_error(*code));
            }
            let (_, children) = self
                .entries
                .get(dir)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            for c in children {
                // A child listed but gone by the time it is examined: skipped silently.
                if let Some(e) = self.entries.get(&dir.join(c)) {
                    let mut e = e.0.clone();
                    if e.is_mount_point {
                        // Like getattrlistbulk: attributes of the covered directory.
                        e.dev = self.entries[dir].0.dev;
                    }
                    out.push(e);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn filesystem_boundaries() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 1, false, false);
        l.add("/root/local", Kind::Dir, 1, false, false);
        l.add("/root/local/f", Kind::File, 1, false, false);
        l.add("/root/usb", Kind::Dir, 2, true, false); // other filesystem
        l.add("/root/usb/photo", Kind::File, 2, false, false);
        l.add("/root/data", Kind::Dir, 3, true, false); // same volume group
        l.add("/root/data/doc", Kind::File, 3, false, false);
        l.add("/root/net", Kind::Dir, 1, false, true); // automount trigger
        l.add("/root/net/share", Kind::File, 9, false, false);
        let mut seen = Vec::new();
        let mut sink = |r: &Record, p: &Path| {
            seen.push((p.display().to_string(), r.flags));
            Ok(())
        };
        let opts = WalkOptions {
            same_filesystem_devs: vec![3],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let report = walk(Path::new("/root"), &l, &opts, &mut sink, &cancel, None).unwrap();
        let paths: Vec<&str> = seen.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"/root/local/f"));
        assert!(
            paths.contains(&"/root/data/doc"),
            "volume-group device is entered"
        );
        assert!(
            !paths.contains(&"/root/usb/photo"),
            "other filesystem is not entered"
        );
        assert!(
            !paths.contains(&"/root/net/share"),
            "triggers are never entered"
        );
        let usb = seen.iter().find(|(p, _)| p == "/root/usb").unwrap();
        assert!(usb.1 & flags::SKIPPED_MOUNT != 0);
        assert_eq!(report.skipped_mounts, 2);
        assert!(!report.is_partial());

        // Without the boundary rule, the other filesystem is entered.
        let mut n = 0;
        let mut count = |_: &Record, _: &Path| {
            n += 1;
            Ok(())
        };
        let all = WalkOptions {
            stay_on_filesystem: false,
            ..Default::default()
        };
        walk(Path::new("/root"), &l, &all, &mut count, &cancel, None).unwrap();
        assert_eq!(n, 9 - 1, "everything except the trigger's contents");
    }

    #[test]
    fn emitted_records_preserve_timestamp_nanos_and_availability() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 1, false, false);
        l.add("/root/file", Kind::File, 1, false, false);
        let entry = l.entries.get_mut(Path::new("/root/file")).unwrap();
        entry.0.mtime = 12;
        entry.0.mtime_nanos = 345;
        entry.0.btime = 11;
        entry.0.btime_nanos = 678;
        entry.0.available = crate::record::EntryFields::MTIME
            .union(crate::record::EntryFields::MTIME_NANOS)
            .union(crate::record::EntryFields::BIRTH_TIME)
            .union(crate::record::EntryFields::BIRTH_TIME_NANOS);
        let mut seen = Vec::new();
        let mut sink = |r: &Record, _: &Path| {
            seen.push(r.clone());
            Ok(())
        };
        walk(
            Path::new("/root"),
            &l,
            &WalkOptions::default(),
            &mut sink,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let file = seen
            .iter()
            .find(|r| r.name == NativeName::unix(b"file".to_vec()))
            .unwrap();
        assert_eq!(
            (file.mtime, file.mtime_nanos, file.btime, file.btime_nanos),
            (12, 345, 11, 678)
        );
        assert!(
            file.available
                .contains(crate::record::EntryFields::BIRTH_TIME_NANOS)
        );
    }

    #[test]
    fn stat_error_records_discard_payload_and_bytes() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 1, false, false);
        l.add("/root/bad", Kind::File, 1, false, false);
        let bad = l.entries.get_mut(Path::new("/root/bad")).unwrap();
        bad.0.size = 1234;
        bad.0.alloc = 4096;
        bad.0.mtime = 77;
        bad.0.file_id = FileId { low: 42, high: 9 };
        bad.0.ino = 42;
        bad.0.nlink = 3;
        bad.0.available = crate::record::EntryFields::KIND
            .union(crate::record::EntryFields::LOGICAL_SIZE)
            .union(crate::record::EntryFields::ALLOCATED_SIZE)
            .union(crate::record::EntryFields::MTIME)
            .union(crate::record::EntryFields::FILE_ID)
            .union(crate::record::EntryFields::LINK_COUNT);
        bad.0.error = Some(5);
        let mut seen = Vec::new();
        let mut sink = |r: &Record, _: &Path| {
            seen.push(r.clone());
            Ok(())
        };
        let report = walk(
            Path::new("/root"),
            &l,
            &WalkOptions::default(),
            &mut sink,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();
        let bad = seen
            .iter()
            .find(|r| r.name == NativeName::unix(b"bad".to_vec()))
            .unwrap();
        assert_eq!(report.logical_bytes, 0);
        assert_eq!(report.allocated_bytes, 0);
        assert_eq!(
            (
                bad.size,
                bad.alloc,
                bad.mtime,
                bad.file_id,
                bad.ino,
                bad.nlink
            ),
            (0, 0, 0, FileId::ZERO, 0, 0)
        );
        assert!(bad.available == crate::record::EntryFields::empty());
        let mut other = bad.clone();
        other.size = u64::MAX;
        other.mtime = i64::MAX;
        other.file_id = FileId { low: 99, high: 1 };
        other.ino = 99;
        other.nlink = 8;
        assert_eq!(*bad, other);
    }

    #[test]
    fn stat_error_only_walks_have_unknown_allocated_quality() {
        let mut l = FakeLister::new();
        l.add("/root", Kind::Dir, 1, false, false);
        l.add("/root/bad", Kind::File, 1, false, false);
        l.entries.get_mut(Path::new("/root/bad")).unwrap().0.error = Some(5);
        let mut sink = |_: &Record, _: &Path| Ok(());
        let report = walk(
            Path::new("/root"),
            &l,
            &WalkOptions::default(),
            &mut sink,
            &AtomicBool::new(false),
            None,
        )
        .unwrap();

        assert_eq!(
            report.measurement.as_ref().and_then(|m| m.quality),
            Some(Quality::Unknown)
        );
    }

    #[test]
    fn live_progress_reports_unknown_and_lower_bound_allocation() {
        let progress = Progress::default();
        progress.entries.store(1, AtomicOrdering::Release);
        assert_eq!(progress.allocated_measurement(), (None, Quality::Unknown));

        progress.bytes_alloc.store(4096, AtomicOrdering::Relaxed);
        progress.allocated_known.store(1, AtomicOrdering::Relaxed);
        progress.allocated_unknown.store(1, AtomicOrdering::Relaxed);
        progress.entries.store(2, AtomicOrdering::Release);
        assert_eq!(
            progress.allocated_measurement(),
            (Some(4096), Quality::LowerBound)
        );
    }

    #[test]
    fn vanished_children_are_skipped() {
        let mut l = FakeLister::new();
        l.add("/r", Kind::Dir, 1, false, false);
        l.add("/r/a", Kind::File, 1, false, false);
        l.add("/r/b", Kind::Dir, 1, false, false);
        l.entries
            .get_mut(Path::new("/r"))
            .unwrap()
            .1
            .push("ghost".into()); // listed, never existed
        let mut n = 0;
        let mut sink = |_: &Record, _: &Path| {
            n += 1;
            Ok(())
        };
        let cancel = AtomicBool::new(false);
        let r = walk(
            Path::new("/r"),
            &l,
            &WalkOptions::default(),
            &mut sink,
            &cancel,
            None,
        )
        .unwrap();
        assert_eq!(n, 3);
        assert_eq!(r.issue_count, 0);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn aliases_match_trailing_separator_case_and_verbatim_prefixes() {
        let aliases = HashSet::from([PathBuf::from(r"C:\Mount\Alias\")]);

        assert!(alias_path_matches(&aliases, Path::new(r"c:/mount/alias")));
        assert!(alias_path_matches(
            &aliases,
            Path::new(r"\\?\C:\Mount\Alias\")
        ));
        assert!(!alias_path_matches(
            &aliases,
            Path::new(r"C:\Mount\Alias-elsewhere")
        ));
    }

    #[test]
    fn zero_device_entries_use_the_root_volume_index() {
        let mut records = Vec::new();
        let volume_keys = HashMap::new();
        let control = std::sync::atomic::AtomicBool::new(false);
        let mut sink = |record: &Record, _: &Path| {
            records.push(record.clone());
            Ok(())
        };
        let mut emitter = Emitter {
            sink: &mut sink,
            report: WalkReport {
                devices: vec![7],
                ..WalkReport::default()
            },
            dev_index: HashMap::from([(7, 0)]),
            root_dev: 7,
            hardlinks: HashSet::new(),
            rec: Record::default(),
            max_issues: 10,
            volume_keys: &volume_keys,
            progress: None,
            control: &control,
        };
        let raw = RawEntry {
            name: NativeName::windows(b"protected".iter().map(|byte| u16::from(*byte)).collect()),
            kind: Kind::Dir,
            dev: 0,
            ..RawEntry::default()
        };

        emitter
            .emit(1, &raw, 0, Path::new(r"C:\protected"))
            .unwrap();
        drop(emitter);

        assert_eq!(records[0].vol, 0);
    }
}

#[cfg(test)]
mod alias_tests {
    use super::*;

    #[test]
    fn windows_alias_keys_normalize_path_forms() {
        let drive = normalize_windows_path(&r"C:\Mount\Alias\".encode_utf16().collect::<Vec<_>>());
        assert_eq!(
            drive,
            normalize_windows_path(&r"\\?\c:/mount/alias".encode_utf16().collect::<Vec<_>>())
        );
        assert_eq!(
            normalize_windows_path(&r"\\Server\Share\Alias\".encode_utf16().collect::<Vec<_>>()),
            normalize_windows_path(
                &r"\\?\unc\server/share/alias"
                    .encode_utf16()
                    .collect::<Vec<_>>()
            )
        );
    }
}
