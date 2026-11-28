//! Repair of legacy (DDS1) snapshot metadata.
//!
//! Legacy scans indexed every device they met (the previous snapshot's devices
//! first, then the mounts, then the root), so their records use volume indexes
//! well beyond 0 and the root is usually not index 0. The first store-v4
//! migration gave such snapshots a one-entry volume table, which makes every
//! read fail with "invalid volume index", and it rewrote their counts through a
//! serializer that dropped every number of a report without a measurement
//! envelope. The `.dds` data was not touched.
//!
//! This repair rebuilds the metadata from the stored records only:
//!
//! * the volume table gets one slot per index the records and ops use. A
//!   snapshot's root slot (the slot its root record uses) carries the root
//!   descriptor; every other slot gets a weak placeholder that names no
//!   volume, also a slot that holds the root in another scan of the disk
//!   (device numbers change across reboots, so that slot may have been
//!   another volume in this scan). All scans of a disk whose root uses one
//!   slot carry the same descriptor there, so their tables agree index by
//!   index and the delta chains between them stay valid.
//! * erased counts are recomputed from the reconstructed record stream the way
//!   the walker counts, and labelled as a lower bound recomputed after repair.
//!   Raw device numbers, timings and queue peaks cannot be recovered and stay
//!   empty/zero.
//!
//! Only proven corruption of a snapshot's own data file (a checksum, decode
//! or header error while reading it) marks it DAMAGED, with its previous
//! status kept in the error text. Anything else (an I/O error, a base that
//! cannot be read, a chain whose tables cannot be made to agree) leaves the
//! snapshot exactly as it was, is reported to the observers
//! ([`observe_repairs`]) and is retried on later writer locks, at most
//! [`MAX_REPAIR_ATTEMPTS`] times per repair revision (the ledger
//! [`REPAIR_LEDGER_FILE`] counts the attempts), so the expensive part does
//! not run on every lock. A failure of one disk's group never fails the
//! writer lock: that disk is skipped and reported.
//!
//! A base is never rewritten while a delta stored on it keeps a table the
//! rewrite would make unreadable: the base waits with the delta while the
//! delta is tried again, and is repaired without it only after the delta's
//! last attempt (the delta is then reported, not left unnoticed).
//!
//! Data files are never written. Each metadata document is replaced
//! atomically, and before the first one the ledger lists every snapshot the
//! run is about to rewrite, also those whose metadata looks healthy. The next
//! run selects what an earlier one listed, and any metadata-v3 delta whose
//! table no longer matches its base's (a chain left half done). The result
//! depends only on the data, so an interrupted repair is finished by the next
//! run, and a finished one finds nothing to do.

use super::{Result, Store, StoreError, WriteLock, legacy_volume_descriptor, migration_step};
use crate::container::{DataFile, FileKind};
use crate::fsops;
use crate::meta::{Provenance, SnapshotMeta, Status, VolumeDescriptor};
use diskdrift_core::measurement::{Envelope, Quality};
use diskdrift_core::native::NativePath;
use diskdrift_core::record::{EntryFields, Kind, Record, flags};
use diskdrift_core::walk::WalkReport;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Provenance of counts that this repair recomputed from the stored records.
pub const REPAIRED_COUNTS_PROVENANCE: &str = "recomputed from stored records after metadata repair";

pub use crate::meta::UNRECORDED_VOLUME_PREFIX;

/// The ledger of snapshots the repair had to leave as they were, in the
/// store root. It only limits retries: deleting it makes the next writer lock
/// try those snapshots again. Older builds ignore it.
pub const REPAIR_LEDGER_FILE: &str = "legacy-repair.json";

/// How many writer locks try a snapshot the repair had to skip (an I/O
/// error, a base it cannot read) before it stops trying, per
/// [`REPAIR_REVISION`].
pub const MAX_REPAIR_ATTEMPTS: u32 = 3;

/// Revision of the repair logic. Attempts recorded under an older revision do
/// not count: a build with a changed repair tries skipped snapshots again.
const REPAIR_REVISION: u32 = 2;

const LEDGER_FORMAT: &str = "diskdrift-legacy-repair";

/// Which legacy snapshots a repair run looks at.
pub(super) enum Scope<'a> {
    /// Snapshots whose metadata shows the damage of the first v4 migration.
    Damaged,
    /// These snapshots, whose volume table a migration has just synthesized.
    Synthesized(&'a HashSet<u64>),
}

/// True for counts that went through the serializer bug: the envelope is the
/// placeholder `Envelope::default()` and every number is gone.
fn counts_erased(meta: &SnapshotMeta) -> bool {
    meta.counts.as_ref().is_some_and(|counts| {
        counts.entries == 0
            && counts
                .measurement
                .as_ref()
                .is_some_and(|measurement| *measurement == Envelope::default())
    })
}

/// True when the scan recorded more devices than the volume table has slots.
fn table_short(meta: &SnapshotMeta) -> bool {
    meta.counts
        .as_ref()
        .is_some_and(|counts| counts.devices.len() > meta.volumes.len())
}

/// The damage of the first v4 migration, as the metadata shows it.
fn damaged_by_migration(meta: &SnapshotMeta) -> bool {
    counts_erased(meta) || table_short(meta)
}

/// True for a metadata-v3 delta whose volume table does not match its
/// usable base's index by index: it cannot be read. A repair that rewrote
/// only one of the two (it was interrupted, or could not read the other)
/// leaves this; the next run selects the delta and finishes its chain.
fn chain_broken(meta: &SnapshotMeta, base: Option<&SnapshotMeta>) -> bool {
    meta.format_version < crate::meta::META_FORMAT_VERSION_V4
        && base.is_some_and(|base| {
            base.status.is_usable() && !tables_match_by_index(&meta.volumes, &base.volumes)
        })
}

/// The usable snapshots of `all` whose metadata shows they need the repair:
/// the damage of the first v4 migration, or a delta chain a repair left half
/// done.
fn needing_repair(all: &[SnapshotMeta]) -> HashSet<u64> {
    let by_id: std::collections::HashMap<u64, &SnapshotMeta> =
        all.iter().map(|meta| (meta.id, meta)).collect();
    all.iter()
        .filter(|meta| meta.status.is_usable())
        .filter(|meta| {
            damaged_by_migration(meta)
                || chain_broken(
                    meta,
                    meta.storage.base.and_then(|base| by_id.get(&base).copied()),
                )
        })
        .map(|meta| meta.id)
        .collect()
}

/// Marks a snapshot whose own stored data is corrupt as DAMAGED, the status
/// `list` already reports for unreadable data, and says why. The status and
/// error it had before stay in the error text, so the change can be undone
/// by hand. It is then neither selected again nor used as a base; its data
/// file is kept.
fn mark_damaged(meta: &mut SnapshotMeta, reason: &str) {
    let before = match &meta.error {
        Some(error) => format!(
            "status before the repair: {}; error before the repair: {error}",
            meta.status
        ),
        None => format!("status before the repair: {}", meta.status),
    };
    meta.status = Status::Damaged;
    meta.error = Some(format!(
        "legacy metadata repair found this snapshot's stored data corrupt: {reason} ({before})"
    ));
}

/// Whether an error proves that the data file read is corrupt (a checksum,
/// decode or header error), as opposed to an error reading it (I/O,
/// permissions, a missing file) or anything about other snapshots.
fn proves_corruption(error: &StoreError) -> bool {
    matches!(error, StoreError::Corrupt(_))
}

#[cfg(test)]
thread_local! {
    /// Disk groups recomputed by `repair_group` (test seam).
    static GROUP_RECOMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Data files whose reads fail with an I/O error (test seam).
#[cfg(test)]
static INJECTED_READ_FAILURES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

// ------------------------------------------------------------------ events

/// What a repair run tells its observers, for a notice in the CLI or TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairEvent {
    /// The store being repaired.
    pub store: PathBuf,
    pub kind: RepairEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairEventKind {
    /// The repair starts reading the stored records of a disk's legacy
    /// snapshots, which can take a while (seconds per million records).
    Started {
        /// The snapshots whose metadata is repaired.
        snapshots: Vec<u64>,
    },
    /// A snapshot was left as it was. The next writer lock tries it again
    /// while `retries_left` is not 0.
    Skipped {
        id: u64,
        reason: String,
        retries_left: u32,
    },
    /// A snapshot's own stored data is corrupt: it is now DAMAGED.
    Damaged { id: u64, reason: String },
    /// Something about the repair itself (its ledger, durability).
    Warning(String),
    /// The repair is done; `rewritten` metadata documents were replaced.
    Finished { rewritten: usize },
}

type Observer = Arc<dyn Fn(&RepairEvent) + Send + Sync>;

static OBSERVERS: Mutex<Vec<(u64, Observer)>> = Mutex::new(Vec::new());
static NEXT_OBSERVER: AtomicU64 = AtomicU64::new(0);

/// Keeps an observer registered with [`observe_repairs`]; dropping it
/// unregisters the observer.
#[must_use = "the observer is unregistered when this is dropped"]
pub struct RepairObserver(u64);

impl Drop for RepairObserver {
    fn drop(&mut self) {
        OBSERVERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| *id != self.0);
    }
}

/// Calls `observer` for every event of every legacy metadata repair in this
/// process (they run under the writer lock, in the thread that takes it),
/// until the returned guard is dropped.
pub fn observe_repairs(observer: impl Fn(&RepairEvent) + Send + Sync + 'static) -> RepairObserver {
    let id = NEXT_OBSERVER.fetch_add(1, Ordering::Relaxed);
    OBSERVERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((id, Arc::new(observer)));
    RepairObserver(id)
}

fn emit(store: &Path, kind: RepairEventKind) {
    let observers: Vec<Observer> = OBSERVERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|(_, observer)| observer.clone())
        .collect();
    if observers.is_empty() {
        return;
    }
    let event = RepairEvent {
        store: store.to_path_buf(),
        kind,
    };
    for observer in observers {
        observer(&event);
    }
}

// ------------------------------------------------------------------ ledger

/// Snapshots the repair left as they were, and how often it tried.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Ledger {
    format: String,
    version: u32,
    skipped: Vec<LedgerEntry>,
    /// Snapshots a run is about to rewrite, written before the first
    /// metadata document: if the run is interrupted, the next one selects
    /// them and finishes their groups. Empty once a run has finished.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<PendingEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingEntry {
    id: u64,
    data_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerEntry {
    id: u64,
    data_file: Option<String>,
    revision: u32,
    attempts: u32,
    reason: String,
}

impl Ledger {
    fn path(root: &Path) -> PathBuf {
        root.join(REPAIR_LEDGER_FILE)
    }

    /// The ledger as stored. A missing or unreadable one is empty: the worst
    /// that does is one more attempt.
    fn read(root: &Path) -> Ledger {
        fsops::read_control_file(&Self::path(root))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Ledger>(&bytes).ok())
            .filter(|ledger| ledger.format == LEDGER_FORMAT && ledger.version == 1)
            .unwrap_or_default()
    }

    fn entry(&self, meta: &SnapshotMeta) -> Option<&LedgerEntry> {
        self.skipped.iter().find(|entry| {
            entry.id == meta.id
                && entry.data_file == meta.storage.data_file
                && entry.revision == REPAIR_REVISION
        })
    }

    /// Attempts this repair revision already made on the snapshot.
    fn attempts(&self, meta: &SnapshotMeta) -> u32 {
        self.entry(meta).map_or(0, |entry| entry.attempts)
    }

    /// Whether the snapshot is not tried again.
    fn exhausted(&self, meta: &SnapshotMeta) -> bool {
        self.attempts(meta) >= MAX_REPAIR_ATTEMPTS
    }

    /// Whether an earlier run left the snapshot to be tried again: it was
    /// skipped, or an interrupted run was about to rewrite it.
    fn listed(&self, meta: &SnapshotMeta) -> bool {
        self.entry(meta).is_some()
            || self
                .pending
                .iter()
                .any(|entry| entry.id == meta.id && entry.data_file == meta.storage.data_file)
    }

    /// This ledger with `ids` of `all` pending: written before a run's
    /// first metadata write.
    fn with_pending(&self, all: &[SnapshotMeta], ids: &[u64]) -> Ledger {
        let mut journal = self.clone();
        journal.format = LEDGER_FORMAT.into();
        journal.version = 1;
        journal.pending = all
            .iter()
            .filter(|meta| ids.contains(&meta.id))
            .map(|meta| PendingEntry {
                id: meta.id,
                data_file: meta.storage.data_file.clone(),
            })
            .collect();
        journal
    }

    /// The ledger after a run: one more attempt for each snapshot skipped,
    /// none for the others, and nothing for snapshots that no longer exist
    /// or no longer need the repair (`needs`). `settled` snapshots, which
    /// this repair does not apply to, are recorded as tried for the last
    /// time. Nothing is pending.
    fn after_run(
        &self,
        all: &[SnapshotMeta],
        skipped: &BTreeMap<u64, String>,
        settled: &BTreeMap<u64, String>,
        needs: &HashSet<u64>,
    ) -> Ledger {
        let mut next = Ledger {
            format: LEDGER_FORMAT.into(),
            version: 1,
            skipped: Vec::new(),
            pending: Vec::new(),
        };
        for meta in all {
            let entry = |attempts: u32, reason: &String| LedgerEntry {
                id: meta.id,
                data_file: meta.storage.data_file.clone(),
                revision: REPAIR_REVISION,
                attempts,
                reason: reason.clone(),
            };
            if let Some(reason) = skipped.get(&meta.id) {
                next.skipped.push(entry(self.attempts(meta) + 1, reason));
            } else if let Some(reason) = settled.get(&meta.id) {
                next.skipped.push(entry(MAX_REPAIR_ATTEMPTS, reason));
            } else if let Some(entry) = self.entry(meta)
                && entry.attempts >= MAX_REPAIR_ATTEMPTS
                && needs.contains(&meta.id)
            {
                // Not tried this time; still counted.
                next.skipped.push(entry.clone());
            }
        }
        next
    }

    fn write(&self, root: &Path) -> std::io::Result<()> {
        let path = Self::path(root);
        if self.skipped.is_empty() && self.pending.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let bytes = serde_json::to_vec_pretty(self).expect("ledger serializes");
        fsops::write_atomic_nofollow(&path, &bytes)
    }
}

// ------------------------------------------------------------------ helpers

/// Weak descriptor for slot `index`, whose volume the legacy scan did not
/// describe. It names no volume: the identity only says which slot it is, and
/// every provenance is unknown. Allocation and timestamp semantics are those of
/// the snapshot's root descriptor, because one walker read every volume the
/// same way.
pub fn unrecorded_volume_descriptor(index: u16, root: &VolumeDescriptor) -> VolumeDescriptor {
    let label = format!("{UNRECORDED_VOLUME_PREFIX}{index}");
    let mut descriptor = VolumeDescriptor::new(
        index,
        root.platform.clone(),
        root.file_id_scheme,
        root.file_id_scope,
        root.allocation,
        root.timestamp_resolution,
        Provenance::Unknown,
    );
    let path = match root.identity {
        NativePath::Windows(_) => NativePath::windows(label.encode_utf16().collect()),
        NativePath::Unix(_) => NativePath::unix(label.into_bytes()),
    };
    descriptor.identity = path.clone();
    descriptor.mount_key = path;
    descriptor.identity_strength = "weak".into();
    descriptor
}

/// The rule metadata-v3 deltas were written under, for two tables
/// ([`SnapshotMeta::volume_tables_match_by_index`]).
fn tables_match_by_index(left: &[VolumeDescriptor], right: &[VolumeDescriptor]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.index == right.index
                && left.platform == right.platform
                && left.identity == right.identity
        })
}

fn same_volume(left: &VolumeDescriptor, right: &VolumeDescriptor) -> bool {
    left.platform == right.platform && left.identity == right.identity
}

/// The descriptor a legacy snapshot recorded for its root's volume.
fn root_descriptor(meta: &SnapshotMeta) -> VolumeDescriptor {
    meta.volume
        .descriptor
        .clone()
        .unwrap_or_else(|| legacy_volume_descriptor(meta))
}

/// Counts of a record stream, as the walker counts them.
#[derive(Default)]
struct Tally {
    report: WalkReport,
}

impl Tally {
    fn add(&mut self, rec: &Record) {
        let r = &mut self.report;
        r.entries += 1;
        match rec.kind {
            Kind::File => r.files += 1,
            Kind::Dir => r.dirs += 1,
            Kind::Symlink => r.symlinks += 1,
            Kind::Other => r.others += 1,
        }
        let unavailable = rec.has(flags::STAT_ERROR);
        if rec.has(flags::HARDLINK_DUP) {
            r.hardlink_duplicates += 1;
        } else {
            // Zero for entries whose sizes were not observed (stat errors).
            r.logical_bytes += rec.counted_size();
            r.allocated_bytes += rec.counted_alloc();
            if !unavailable
                && rec.kind != Kind::Dir
                && rec.nlink > 1
                && rec.available.contains(EntryFields::FILE_ID)
            {
                // The first path of a hardlinked inode; the walker tracks one per inode.
                r.hardlink_inodes += 1;
            }
        }
        if !unavailable && rec.available.contains(EntryFields::ALLOCATED_SIZE) {
            r.allocated_known += 1;
        }
        if rec.has(flags::INACCESSIBLE) {
            r.inaccessible_dirs += 1;
        }
        if unavailable {
            r.stat_errors += 1;
        }
        if rec.has(flags::SKIPPED_MOUNT) {
            r.skipped_mounts += 1;
        }
        if rec.has(flags::EXCLUDED) {
            r.excluded += 1;
        }
    }

    /// The recomputed report. The issues and inaccessible roots the metadata
    /// still has are kept; device numbers, timings and peaks are unknown.
    fn into_report(self, kept: Option<&WalkReport>, observed_at: Option<&str>) -> WalkReport {
        let mut report = self.report;
        if let Some(kept) = kept {
            report.issues = kept.issues.clone();
            report.inaccessible_roots = kept.inaccessible_roots.clone();
            report.evidence_version = kept.evidence_version;
            report.cancelled = kept.cancelled;
        }
        // The walker raises one issue per unreadable directory or entry.
        report.issue_count =
            (report.issues.len() as u64).max(report.inaccessible_dirs + report.stat_errors);
        report.measurement = Some(Envelope {
            domain: Some("filesystem".into()),
            scope: Some("scan_root".into()),
            observed_at: observed_at.map(str::to_owned),
            quality: Some(Quality::LowerBound),
            provenance: Some(REPAIRED_COUNTS_PROVENANCE.into()),
        });
        report
    }
}

/// How far a computation of repaired metadata goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// The persisted repair: every erased count is recomputed, reconstructing
    /// deltas where needed.
    Persisted,
    /// The read-time view: volume tables and corrupt data as the repair
    /// would leave them; erased counts only where the snapshot's own data file
    /// holds its records (a full snapshot), since recounting a delta means
    /// reconstructing it. Other erased counts stay unrecorded.
    View,
}

/// The view's cache: the metadata as stored and the ledger, and the view
/// computed from them.
pub(super) type LegacyViewCache =
    std::sync::Mutex<Option<((Vec<SnapshotMeta>, Ledger), Vec<SnapshotMeta>)>>;

/// What one scan of a snapshot's own data file found.
struct OwnData {
    /// Highest volume index of the records or ops.
    max_volume: u16,
    /// The counts of the records, for a full snapshot whose counts are
    /// recomputed.
    tally: Option<Tally>,
}

/// The repaired metadata of one run, and what it could not repair.
struct Repaired {
    metas: Vec<SnapshotMeta>,
    /// Selected snapshots left as they were, with why.
    skipped: BTreeMap<u64, String>,
    /// Snapshots marked DAMAGED, with why.
    damaged: Vec<(u64, String)>,
    /// Selected snapshots this repair does not apply to (their data is not
    /// legacy data), with why: recorded so they are not selected again.
    settled: BTreeMap<u64, String>,
    /// Whether a group's stored records were read (the `Started` event).
    started: bool,
}

/// What the repair of one disk's group decided, applied only when the whole
/// group was computed.
#[derive(Default)]
struct GroupOutcome {
    /// New metadata, by index into `all`.
    updates: Vec<(usize, SnapshotMeta)>,
    /// Members left as they were, with why.
    skipped: Vec<(usize, String)>,
    /// Members whose own data is corrupt.
    damaged: Vec<(usize, String)>,
    /// Skipped members that held their base back: they are tried again on
    /// the next writer lock even when their metadata looks healthy.
    blocking: BTreeSet<usize>,
}

/// The groups of legacy snapshots (indexes into `all`) that are repaired
/// together: the legacy snapshots of one disk, which numbered its devices
/// consistently. A snapshot without a disk is grouped only with the
/// snapshots its delta chain links it to, never with other disks.
fn repair_groups(
    all: &[SnapshotMeta],
    legacy: &[usize],
    selected: &dyn Fn(&SnapshotMeta) -> bool,
) -> Vec<Vec<usize>> {
    let mut by_disk: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut diskless: Vec<usize> = Vec::new();
    for &index in legacy {
        match &all[index].disk {
            Some(disk) => by_disk.entry(disk.clone()).or_default().push(index),
            None => diskless.push(index),
        }
    }
    let mut groups: Vec<Vec<usize>> = by_disk.into_values().collect();
    // Components of the delta links among diskless legacy snapshots.
    let mut component: BTreeMap<usize, usize> = diskless.iter().map(|&i| (i, i)).collect();
    fn find(component: &mut BTreeMap<usize, usize>, mut index: usize) -> usize {
        while component[&index] != index {
            let parent = component[&index];
            component.insert(index, component[&parent]);
            index = parent;
        }
        index
    }
    for &index in &diskless {
        let Some(base) = all[index].storage.base else {
            continue;
        };
        let Some(base) = diskless.iter().copied().find(|&i| all[i].id == base) else {
            continue;
        };
        let (left, right) = (find(&mut component, index), find(&mut component, base));
        if left != right {
            component.insert(left.max(right), left.min(right));
        }
    }
    let mut diskless_groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &index in &diskless {
        let root = find(&mut component, index);
        diskless_groups.entry(root).or_default().push(index);
    }
    groups.extend(diskless_groups.into_values());
    groups.retain(|group| group.iter().any(|&index| selected(&all[index])));
    groups
}

impl Store {
    /// Repairs the metadata of legacy snapshots (see the module comment).
    /// Returns how many metadata documents were rewritten. Only a crash
    /// seam, or metadata that cannot be listed, fails: anything the repair
    /// cannot do is skipped and reported to the observers.
    pub(super) fn repair_legacy_snapshots(
        &self,
        writer: &WriteLock,
        scope: Scope<'_>,
    ) -> Result<usize> {
        self.validate_lock(writer)?;
        let layout = self.layout();
        if !layout.is_v4() {
            return Ok(0);
        }
        let all = self.read_metas()?;
        let ledger = Ledger::read(&self.root);
        let Some(mut repaired) = self.repaired_metas(&all, &scope, Depth::Persisted, &ledger)
        else {
            return Ok(0);
        };
        // The ledger lists what is about to be rewritten before the first
        // write, so an interrupted run is finished by the next one, also for
        // snapshots whose metadata looked healthy.
        let planned: Vec<u64> = all
            .iter()
            .zip(&repaired.metas)
            .filter(|(old, new)| old != new)
            .map(|(old, _)| old.id)
            .collect();
        let mut on_disk = ledger.clone();
        let mut write_failure = None;
        if !planned.is_empty() {
            let journal = ledger.with_pending(all.as_slice(), &planned);
            match journal.write(&self.root) {
                Ok(()) => {
                    on_disk = journal;
                    migration_step()?;
                }
                Err(error) => {
                    write_failure = Some(format!(
                        "the repair could not record what it was about to rewrite ({REPAIR_LEDGER_FILE}: {error}), so it rewrote nothing"
                    ));
                }
            }
        }
        let mut written = 0;
        let mut unwritten = HashSet::new();
        for (old, new) in all.iter().zip(&repaired.metas) {
            if old == new {
                continue;
            }
            if let Some(reason) = &write_failure {
                repaired.skipped.insert(new.id, String::clone(reason));
                unwritten.insert(new.id);
                continue;
            }
            match self.write_meta(new) {
                Ok(()) => {
                    migration_step()?;
                    written += 1;
                }
                Err(error) => {
                    // Probably a full disk: stop writing; the ledger lists
                    // what is left, and the next lock recomputes it from the
                    // unchanged data.
                    let reason = format!("its repaired metadata could not be written: {error}");
                    repaired.skipped.insert(new.id, reason.clone());
                    unwritten.insert(new.id);
                    write_failure = Some(reason);
                }
            }
        }
        // A snapshot whose DAMAGED mark was not written is only skipped.
        repaired.damaged.retain(|(id, _)| !unwritten.contains(id));
        if written > 0 {
            let dir = layout.metadata_dir();
            if let Err(error) = fsops::sync_dir(&dir) {
                emit(
                    &self.root,
                    RepairEventKind::Warning(format!(
                        "the repaired metadata may not be durable yet: syncing {}: {error}",
                        dir.display()
                    )),
                );
            }
        }
        for (id, reason) in &repaired.damaged {
            emit(
                &self.root,
                RepairEventKind::Damaged {
                    id: *id,
                    reason: reason.clone(),
                },
            );
        }
        let next = ledger.after_run(
            &repaired.metas,
            &repaired.skipped,
            &repaired.settled,
            &needing_repair(&repaired.metas),
        );
        for (id, reason) in &repaired.skipped {
            let attempts = next
                .skipped
                .iter()
                .find(|entry| entry.id == *id)
                .map_or(MAX_REPAIR_ATTEMPTS, |entry| entry.attempts);
            emit(
                &self.root,
                RepairEventKind::Skipped {
                    id: *id,
                    reason: reason.clone(),
                    retries_left: MAX_REPAIR_ATTEMPTS.saturating_sub(attempts),
                },
            );
        }
        if next != on_disk
            && let Err(error) = next.write(&self.root)
        {
            emit(
                &self.root,
                RepairEventKind::Warning(format!(
                    "the repair could not record which snapshots it skipped ({REPAIR_LEDGER_FILE}: {error}); it tries them again on the next writer lock"
                )),
            );
        }
        // Nothing was attempted (no stored records were read, nothing was
        // written): no notice.
        if repaired.started || written > 0 {
            emit(&self.root, RepairEventKind::Finished { rewritten: written });
        }
        Ok(written)
    }

    /// The metadata a read sees: a store whose legacy snapshots still carry
    /// the damage of the first v4 migration (the persisted repair runs only
    /// under the writer lock) is read through the same repair, computed in
    /// memory and never written. Tables and corrupt data are as the
    /// repair leaves them, so every snapshot reads as it will after the
    /// repair. Erased counts are recomputed only for full snapshots (their
    /// records are read anyway); those of deltas stay unrecorded until a
    /// writer persists the repair, because recounting means reconstructing
    /// every delta on every command. On a repaired store this costs only
    /// the metadata check.
    pub(super) fn legacy_repair_view(&self, metas: Vec<SnapshotMeta>) -> Result<Vec<SnapshotMeta>> {
        if !self.layout().is_v4() || needing_repair(&metas).is_empty() {
            return Ok(metas);
        }
        let ledger = Ledger::read(&self.root);
        let mut cache = self
            .legacy_view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(((raw, cached_ledger), view)) = cache.as_ref()
            && *raw == metas
            && *cached_ledger == ledger
        {
            return Ok(view.clone());
        }
        let view = self
            .repaired_metas(&metas, &Scope::Damaged, Depth::View, &ledger)
            .map_or_else(|| metas.clone(), |repaired| repaired.metas);
        *cache = Some(((metas, ledger), view.clone()));
        Ok(view)
    }

    /// Opens a snapshot's data file header (no block is read): whether it is
    /// DDS1. A failure that is not corruption is tried once more.
    fn legacy_header(&self, meta: &SnapshotMeta) -> Result<bool> {
        let open = || -> Result<bool> {
            let name = meta
                .storage
                .data_file
                .as_deref()
                .ok_or(StoreError::NoData {
                    id: meta.id,
                    status: meta.status,
                })?;
            let path = self.layout().data_path(name)?;
            let data = DataFile::open_lazy(&path).map_err(|error| super::io_err(&path, error))?;
            Ok(!data.descriptor().is_dds2())
        };
        match open() {
            Err(error) if !proves_corruption(&error) => open(),
            result => result,
        }
    }

    /// `all` with the legacy snapshots `scope` selects repaired, or `None`
    /// when it selects none. Nothing is written.
    fn repaired_metas(
        &self,
        all: &[SnapshotMeta],
        scope: &Scope<'_>,
        depth: Depth,
        ledger: &Ledger,
    ) -> Option<Repaired> {
        let needs = needing_repair(all);
        let selected = |meta: &SnapshotMeta| {
            meta.status.is_usable()
                && match scope {
                    // Damaged metadata, a chain left half done, or what an
                    // earlier run left to be tried again.
                    Scope::Damaged => needs.contains(&meta.id) || ledger.listed(meta),
                    Scope::Synthesized(ids) => ids.contains(&meta.id),
                }
                && !ledger.exhausted(meta)
        };
        if !all.iter().any(selected) {
            return None;
        }
        let mut repaired = Repaired {
            metas: all.to_vec(),
            skipped: BTreeMap::new(),
            damaged: Vec::new(),
            settled: BTreeMap::new(),
            started: false,
        };

        // Usable snapshots whose data is DDS1. Only headers are read here:
        // blocks are checked where they are decoded.
        let mut legacy = Vec::new();
        for (index, meta) in all.iter().enumerate() {
            if !meta.status.is_usable() {
                continue;
            }
            match self.legacy_header(meta) {
                Ok(true) => legacy.push(index),
                Ok(false) if selected(meta) => {
                    // Its metadata looks damaged, but this repair only
                    // knows legacy data: recorded, so it is not selected
                    // (and every header opened) on every writer lock.
                    repaired.settled.insert(
                        meta.id,
                        "its data is not legacy data; this repair does not apply to it".into(),
                    );
                }
                Ok(false) => {}
                Err(error) if selected(meta) && proves_corruption(&error) => {
                    let reason = error.to_string();
                    mark_damaged(&mut repaired.metas[index], &reason);
                    repaired.damaged.push((meta.id, reason));
                }
                Err(error) if selected(meta) => {
                    repaired.skipped.insert(
                        meta.id,
                        format!("its stored data could not be opened: {error}"),
                    );
                }
                Err(_) => {}
            }
        }

        let mut started = false;
        let mut unselected_skips = Vec::new();
        for group in repair_groups(all, &legacy, &selected) {
            if depth == Depth::Persisted && !started {
                started = true;
                let snapshots = legacy
                    .iter()
                    .map(|&index| &all[index])
                    .filter(|meta| selected(meta))
                    .map(|meta| meta.id)
                    .collect();
                emit(&self.root, RepairEventKind::Started { snapshots });
            }
            match self.repair_group(all, &group, depth, &selected, ledger) {
                Ok(outcome) => {
                    for (index, meta) in outcome.updates {
                        repaired.metas[index] = meta;
                    }
                    for (index, reason) in outcome.damaged {
                        mark_damaged(&mut repaired.metas[index], &reason);
                        repaired.damaged.push((all[index].id, reason));
                    }
                    for (index, reason) in outcome.skipped {
                        // A member whose metadata looked healthy counts too
                        // when it held its base back, or when the rewrite of
                        // its base leaves it unreadable (checked below).
                        if selected(&all[index]) || outcome.blocking.contains(&index) {
                            repaired.skipped.insert(all[index].id, reason);
                        } else {
                            unselected_skips.push((index, reason));
                        }
                    }
                }
                Err(error) => {
                    // One disk's failure leaves that disk as it was.
                    let disk = all[group[0]].disk.as_deref().unwrap_or("without a disk ID");
                    for &index in &group {
                        if selected(&all[index]) {
                            repaired.skipped.insert(
                                all[index].id,
                                format!("the repair of disk {disk} failed: {error}"),
                            );
                        }
                    }
                }
            }
        }
        repaired.started = started;
        // Members left in a form their rewritten base no longer agrees
        // with are tried again, never left unreadable unnoticed.
        if !unselected_skips.is_empty() {
            let broken = needing_repair(&repaired.metas);
            for (index, reason) in unselected_skips {
                if broken.contains(&all[index].id) {
                    repaired.skipped.insert(all[index].id, reason);
                }
            }
        }
        Some(repaired)
    }

    /// Reads the snapshot's own data file: the highest volume index its
    /// records or ops use (bases are read as group members of their own),
    /// and, when `count` is set and the file holds the records themselves,
    /// their counts. Every block of the file is decoded, so a corruption
    /// error here is proven corruption of this file.
    fn scan_own_data(&self, meta: &SnapshotMeta, count: bool) -> Result<OwnData> {
        let name = meta
            .storage
            .data_file
            .as_deref()
            .ok_or(StoreError::NoData {
                id: meta.id,
                status: meta.status,
            })?;
        let path = self.layout().data_path(name)?;
        #[cfg(test)]
        if INJECTED_READ_FAILURES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&path)
        {
            return Err(super::io_err(
                &path,
                std::io::Error::other("injected I/O error"),
            ));
        }
        let data = DataFile::open_lazy(&path).map_err(|error| super::io_err(&path, error))?;
        let failed = |error: std::io::Error| super::io_err(&path, error);
        let mut max_volume = 0;
        let mut tally = None;
        match data.kind {
            FileKind::Records => {
                let mut counted = count.then(Tally::default);
                for rec in data.records_from(0).map_err(failed)? {
                    let rec = rec.map_err(failed)?;
                    max_volume = max_volume.max(rec.vol);
                    if let Some(counted) = counted.as_mut() {
                        counted.add(&rec);
                    }
                }
                tally = counted;
            }
            FileKind::Ops => {
                for op in data.ops().map_err(failed)? {
                    max_volume = max_volume.max(op.map_err(failed)?.record.vol);
                }
            }
        }
        Ok(OwnData { max_volume, tally })
    }

    /// [`Self::scan_own_data`], tried once more after an error that is not
    /// corruption (a transient I/O error costs one more read, not a skip).
    fn scan_own_data_retrying(&self, meta: &SnapshotMeta, count: bool) -> Result<OwnData> {
        match self.scan_own_data(meta, count) {
            Err(error) if !proves_corruption(&error) => self.scan_own_data(meta, count),
            result => result,
        }
    }

    /// Rebuilds the volume tables (and erased counts, as far as `depth`
    /// goes) of the legacy snapshots `group` of one disk. Nothing in `all` is
    /// changed: the caller applies the outcome. An error fails only this
    /// group.
    fn repair_group(
        &self,
        all: &[SnapshotMeta],
        group: &[usize],
        depth: Depth,
        selected: &dyn Fn(&SnapshotMeta) -> bool,
        ledger: &Ledger,
    ) -> Result<GroupOutcome> {
        #[cfg(test)]
        GROUP_RECOMPUTES.set(GROUP_RECOMPUTES.get() + 1);
        let mut outcome = GroupOutcome::default();
        let index_of = |id: u64| all.iter().position(|meta| meta.id == id);
        let in_group: BTreeSet<usize> = group.iter().copied().collect();

        // 1. Table length: every index any stored record or op uses, and every
        //    device a scan recorded. The members' files are independent, so
        //    they are read in parallel; a full snapshot whose counts were
        //    erased is counted in the same pass. Every block of a member's
        //    own file is decoded here.
        let scans: Vec<Result<OwnData>> = std::thread::scope(|scope| {
            let handles: Vec<_> = group
                .iter()
                .map(|&index| {
                    let meta = &all[index];
                    scope.spawn(move || self.scan_own_data_retrying(meta, counts_erased(meta)))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(StoreError::Invalid("reading legacy data panicked".into()))
                    })
                })
                .collect()
        });
        let mut len = 1usize;
        let mut own = BTreeMap::new();
        let mut recounted = BTreeMap::new();
        // Members excluded from this run (skipped, or corrupt).
        let mut unreadable = BTreeSet::new();
        // Members whose own data is corrupt: unreadable whatever their table.
        let mut corrupt = BTreeSet::new();
        // Members skipped for a reason a later run may not meet again (an
        // I/O error, a base it could not read).
        let mut transient = BTreeSet::new();
        for (&index, scan) in group.iter().zip(scans) {
            let meta = &all[index];
            let data = match scan {
                Ok(data) => data,
                Err(error) => {
                    unreadable.insert(index);
                    if proves_corruption(&error) {
                        corrupt.insert(index);
                        if selected(meta) {
                            outcome.damaged.push((index, error.to_string()));
                        }
                    } else {
                        transient.insert(index);
                        outcome
                            .skipped
                            .push((index, format!("its stored data could not be read: {error}")));
                    }
                    continue;
                }
            };
            len = len.max(usize::from(data.max_volume) + 1);
            if let Some(counts) = &meta.counts {
                len = len.max(counts.devices.len());
            }
            if let Some(tally) = data.tally {
                recounted.insert(index, tally);
            }
            own.insert(index, data.max_volume);
        }
        if len > usize::from(u16::MAX) + 1 {
            return Err(StoreError::Invalid(
                "a legacy snapshot recorded more devices than a volume table can index".into(),
            ));
        }
        // Placeholders are built from one descriptor for the whole group, so
        // they are identical in every member's table.
        let Some(&reference) = own
            .keys()
            .max_by_key(|&&index| (&all[index].started_at, all[index].id))
        else {
            return Ok(outcome);
        };
        let reference = root_descriptor(&all[reference]);
        let placeholder = |slot: usize| unrecorded_volume_descriptor(slot as u16, &reference);

        // 2. Members whose delta chain ends at a full snapshot of the group.
        //    A base outside the group (not usable, another disk, other data)
        //    is a fixed point: this repair neither changes it nor fails a
        //    snapshot against it. A chain that reaches it cannot be checked
        //    here (its tables would have to agree with a table this repair
        //    does not touch), so it is left as it is.
        let mut anchored: BTreeSet<usize> = BTreeSet::new();
        for &index in own.keys() {
            let mut current = index;
            let mut anchor = Err(String::new());
            for _ in 0..=64 {
                let Some(base) = all[current].storage.base else {
                    anchor = Ok(());
                    break;
                };
                match index_of(base) {
                    None => {
                        anchor = Err(format!("its base, snapshot {base}, is missing"));
                        break;
                    }
                    Some(base_index) if in_group.contains(&base_index) => {
                        if unreadable.contains(&base_index) {
                            if !corrupt.contains(&base_index) {
                                transient.insert(index);
                            }
                            anchor = Err(format!(
                                "its base, snapshot {base}, could not be read in this repair"
                            ));
                            break;
                        }
                        current = base_index;
                    }
                    Some(base_index) => {
                        let base_meta = &all[base_index];
                        let why = if !base_meta.status.is_usable() {
                            format!("status {}", base_meta.status)
                        } else if base_meta.disk != all[index].disk {
                            "another disk".to_string()
                        } else {
                            "not legacy data, or its data could not be opened".to_string()
                        };
                        anchor = Err(format!(
                            "its delta chain continues at snapshot {base}, which is outside this repair ({why}); both are left as they are"
                        ));
                        break;
                    }
                }
            }
            match anchor {
                Ok(()) => {
                    anchored.insert(index);
                }
                Err(reason) => {
                    let reason = if reason.is_empty() {
                        "its delta chain is too long or cyclic".to_string()
                    } else {
                        reason
                    };
                    outcome.skipped.push((index, reason));
                }
            }
        }

        // 3. Reconstruct each member against provisional tables to find the
        //    slot of its root record and, for the persisted repair, the
        //    erased counts not found in step 1. Every member gets identical
        //    placeholders in every slot, so chains line up.
        let mut provisional = all.to_vec();
        for &index in &anchored {
            provisional[index].volumes = (0..len).map(placeholder).collect();
        }
        let mut root_slots: BTreeMap<usize, u16> = BTreeMap::new();
        for &index in &anchored {
            let meta = &all[index];
            let recount =
                depth == Depth::Persisted && counts_erased(meta) && !recounted.contains_key(&index);
            let mut root = None;
            let mut tally = Tally::default();
            // Records that do not start with a root, or none at all.
            let mut malformed = false;
            let failure = match self.records_in(&provisional, meta.id, 0) {
                Err(error) => Some(error.to_string()),
                Ok(stream) => {
                    let mut failure = None;
                    for rec in stream {
                        let rec = match rec {
                            Ok(rec) => rec,
                            Err(error) => {
                                failure = Some(error.to_string());
                                break;
                            }
                        };
                        if root.is_none() {
                            if rec.depth != 0 {
                                malformed = true;
                                failure =
                                    Some("the stored records do not start with a root".into());
                                break;
                            }
                            root = Some(rec.vol);
                        }
                        if !recount {
                            break;
                        }
                        tally.add(&rec);
                    }
                    failure
                }
            };
            match (root, failure) {
                (Some(root), None) => {
                    root_slots.insert(index, root);
                    if recount {
                        recounted.insert(index, tally);
                    }
                }
                (_, failure) => {
                    recounted.remove(&index);
                    malformed |= failure.is_none();
                    let reason = failure.unwrap_or_else(|| "the stored records are empty".into());
                    // The own file of a full snapshot was decoded in step 1:
                    // records without a root are its own corruption. A delta
                    // also depends on its bases, so it is only skipped.
                    if malformed && meta.storage.base.is_none() && selected(meta) {
                        corrupt.insert(index);
                        outcome.damaged.push((index, reason));
                    } else {
                        if !malformed {
                            transient.insert(index);
                        }
                        outcome.skipped.push((
                            index,
                            format!("its records could not be reconstructed: {reason}"),
                        ));
                    }
                }
            }
        }

        // 4. Final tables. One volume identity per root slot for the whole
        //    group: that of the newest member whose root uses the slot; a
        //    member whose root is another volume is left as it was. Each
        //    member keeps its own descriptor (its mount point and aliases
        //    when it was scanned). A member names the root only at its own
        //    root slot.
        let mut chosen: BTreeMap<u16, (usize, VolumeDescriptor)> = BTreeMap::new();
        for (&index, &root) in &root_slots {
            let newer = chosen.get(&root).is_none_or(|(current, _)| {
                (&all[index].started_at, all[index].id)
                    > (&all[*current].started_at, all[*current].id)
            });
            if newer {
                let mut descriptor = root_descriptor(&all[index]);
                descriptor.index = root;
                chosen.insert(root, (index, descriptor));
            }
        }
        let mut finals: BTreeMap<usize, (Vec<VolumeDescriptor>, VolumeDescriptor)> =
            BTreeMap::new();
        for (&index, &root) in &root_slots {
            let (owner, reference) = &chosen[&root];
            let mut descriptor = root_descriptor(&all[index]);
            descriptor.index = root;
            if !same_volume(reference, &descriptor) {
                outcome.skipped.push((
                    index,
                    format!(
                        "its root volume differs from that of snapshot {}, whose root uses the same volume slot {root}",
                        all[*owner].id
                    ),
                ));
                continue;
            }
            let table = (0..len)
                .map(|slot| {
                    if slot == usize::from(root) {
                        descriptor.clone()
                    } else {
                        placeholder(slot)
                    }
                })
                .collect();
            finals.insert(index, (table, descriptor.clone()));
        }

        // 5. Keep only tables that agree with the chain they are in, in
        //    both directions:
        //    * a member whose base keeps another table is left as it was
        //      (and then so are the deltas stored against it);
        //    * a base is not rewritten while a delta stored on it keeps a
        //      table that agrees with the base's old table but not with its
        //      new one: the rewrite would leave the delta unreadable. The
        //      base is held back when its old form reads (the delta does
        //      too), or while the delta is tried again on a later lock (an
        //      I/O error); after the delta's last attempt the base is
        //      repaired without it, and the delta is reported.
        let v4 = crate::meta::META_FORMAT_VERSION_V4;
        // Whether `index`'s records read through its old table and chain.
        // A snapshot outside the group is a fixed point, taken as readable.
        let old_readable = |index: usize| {
            let mut current = index;
            for _ in 0..=64 {
                if in_group.contains(&current) {
                    match own.get(&current) {
                        Some(&max) if usize::from(max) < all[current].volumes.len() => {}
                        _ => return false,
                    }
                } else {
                    return true;
                }
                let Some(base) = all[current].storage.base else {
                    return true;
                };
                let Some(base_index) = index_of(base) else {
                    return false;
                };
                if all[current].format_version < v4
                    && !tables_match_by_index(&all[current].volumes, &all[base_index].volumes)
                {
                    return false;
                }
                current = base_index;
            }
            false
        };
        // Kept members tried again on a later lock, and bases held for them.
        let mut retried: BTreeSet<usize> = transient
            .iter()
            .copied()
            .filter(|&index| ledger.attempts(&all[index]) + 1 < MAX_REPAIR_ATTEMPTS)
            .collect();
        loop {
            let mut dropped = Vec::new();
            for (&index, (table, _)) in &finals {
                if let Some(base) = all[index].storage.base
                    && let Some(base_index) = index_of(base)
                {
                    let base_table = finals
                        .get(&base_index)
                        .map_or(&all[base_index].volumes, |(table, _)| table);
                    if !tables_match_by_index(table, base_table) {
                        let reason = match root_slots.get(&base_index) {
                            Some(base_root) if *base_root != root_slots[&index] => format!(
                                "its root uses volume slot {} and that of its base, snapshot {base}, slot {base_root}: their tables cannot agree without naming the root on a slot that was another volume",
                                root_slots[&index]
                            ),
                            _ => format!(
                                "its base, snapshot {base}, keeps a volume table this snapshot's cannot agree with"
                            ),
                        };
                        dropped.push((index, reason));
                    }
                }
            }
            for (index, meta) in all.iter().enumerate() {
                if finals.contains_key(&index)
                    || !meta.status.is_usable()
                    || corrupt.contains(&index)
                {
                    continue;
                }
                let Some(base_index) = meta.storage.base.and_then(index_of) else {
                    continue;
                };
                let Some((new_base, _)) = finals.get(&base_index) else {
                    continue;
                };
                let old_base = &all[base_index].volumes;
                let breaks = if meta.format_version >= v4 {
                    // Remapped by identity: any change of the base's table
                    // changes what the delta applies to.
                    !tables_match_by_index(old_base, new_base)
                } else {
                    tables_match_by_index(&meta.volumes, old_base)
                        && !tables_match_by_index(&meta.volumes, new_base)
                };
                if !breaks || dropped.iter().any(|(dropped, _)| *dropped == base_index) {
                    continue;
                }
                let waits = in_group.contains(&index) && retried.contains(&index);
                if waits || old_readable(base_index) {
                    if waits && transient.contains(&index) {
                        // Tried again on the next lock, with its base.
                        outcome.blocking.insert(index);
                    }
                    retried.insert(base_index);
                    dropped.push((
                        base_index,
                        format!(
                            "snapshot {}, stored as a delta on it, keeps its volume table in this run, and rewriting this snapshot's would leave it unreadable",
                            meta.id
                        ),
                    ));
                }
            }
            if dropped.is_empty() {
                break;
            }
            for (index, reason) in dropped {
                if finals.remove(&index).is_some() {
                    recounted.remove(&index);
                    outcome.skipped.push((index, reason));
                }
            }
        }

        for (index, (table, descriptor)) in finals {
            let meta = &all[index];
            let mut target = meta.clone();
            target.volumes = table;
            target.volume.descriptor = Some(descriptor);
            if let Some(tally) = recounted.remove(&index) {
                target.counts = Some(
                    tally.into_report(
                        meta.counts.as_ref(),
                        meta.finished_at
                            .as_deref()
                            .or(Some(meta.started_at.as_str())),
                    ),
                );
            }
            outcome.updates.push((index, target));
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_placeholder_envelope_without_counts_reads_as_erased() {
        let mut meta: SnapshotMeta = serde_json::from_value(serde_json::json!({
            "formatVersion": 3, "id": 1, "name": "n", "root": "/", "status": "PARTIAL",
            "startedAt": "2026-10-21T04:03:13+02:00", "finishedAt": null,
            "volume": {"uuid": "U", "name": null, "fsType": "apfs", "mountPoint": "/",
                       "volumeGroup": true},
            "options": {"stayOnFilesystem": true, "exclude": [], "lister": "", "threads": 0},
            "spaceBefore": null, "spaceAfter": null,
            "storage": {"base": null, "dataFile": null, "bytesOnDisk": 0, "blocks": 0,
                        "items": 0},
            "counts": {"issues": [], "inaccessibleRoots": [], "cancelled": false,
                       "measurement": {"domain": "filesystem", "scope": "record stream",
                                       "quality": "unknown",
                                       "provenance": "measurement unavailable"}},
            "error": null, "diskdriftVersion": "0.1.0"
        }))
        .unwrap();
        assert!(counts_erased(&meta));
        meta.counts.as_mut().unwrap().measurement =
            Some(Envelope::unknown("filesystem", "scan_root", "walk"));
        assert!(!counts_erased(&meta));
        meta.counts.as_mut().unwrap().measurement = None;
        assert!(!counts_erased(&meta));
    }

    #[test]
    fn recounting_follows_the_walker() {
        let file = |name: &[u8], size: u64, extra: u8, nlink: u32| Record {
            depth: 1,
            name: diskdrift_core::native::NativeName::unix(name.to_vec()),
            kind: Kind::File,
            flags: extra,
            size,
            alloc: size * 2,
            nlink,
            available: EntryFields::KIND
                .union(EntryFields::LOGICAL_SIZE)
                .union(EntryFields::ALLOCATED_SIZE)
                .union(EntryFields::FILE_ID),
            ..Default::default()
        };
        let mut tally = Tally::default();
        tally.add(&Record {
            kind: Kind::Dir,
            name: diskdrift_core::native::NativeName::unix(b"/".to_vec()),
            available: EntryFields::KIND,
            ..Default::default()
        });
        tally.add(&file(b"a", 10, 0, 2));
        tally.add(&file(b"b", 10, flags::HARDLINK_DUP, 2));
        tally.add(&Record {
            flags: flags::STAT_ERROR,
            ..file(b"c", 0, 0, 0)
        });
        tally.add(&Record {
            kind: Kind::Symlink,
            ..file(b"d", 3, 0, 1)
        });
        tally.add(&Record {
            kind: Kind::Dir,
            flags: flags::INACCESSIBLE,
            available: EntryFields::KIND,
            ..file(b"e", 0, 0, 1)
        });
        let report = tally.into_report(None, Some("2026-10-21T04:04:35+02:00"));
        assert_eq!(
            (report.entries, report.files, report.dirs, report.symlinks),
            (6, 3, 2, 1)
        );
        // The duplicate path contributes nothing; the stat error's sizes are unknown.
        assert_eq!(report.logical_bytes, 10 + 3);
        assert_eq!(report.allocated_bytes, 20 + 6);
        assert_eq!(report.hardlink_duplicates, 1);
        assert_eq!(report.hardlink_inodes, 1);
        assert_eq!((report.stat_errors, report.inaccessible_dirs), (1, 1));
        assert_eq!(report.issue_count, 2);
        assert!(report.devices.is_empty());
        let measurement = report.measurement.unwrap();
        assert_eq!(measurement.quality, Some(Quality::LowerBound));
        assert_eq!(
            measurement.provenance.as_deref(),
            Some(REPAIRED_COUNTS_PROVENANCE)
        );
    }

    // A legacy store as old scans left it: DDS1 data whose records index every
    // device the scan met, with the root at slot 2, in a chain of two reverse
    // deltas; and metadata without volume tables or measurement envelopes.

    use crate::codec::{OpEncoderBlocks, RecordEncoder};
    use crate::container::DataWriter;
    use diskdrift_core::delta::{DeltaBuilder, DeltaOp};
    use diskdrift_core::native::NativeName;
    use diskdrift_core::testutil::TestDir;
    use std::path::Path;

    const ROOT_SLOT: u16 = 2;
    const MAX_SLOT: u16 = 5;

    fn rec(depth: u16, name: &str, kind: Kind, size: u64, vol: u16) -> Record {
        Record {
            depth,
            name: NativeName::unix(name.as_bytes().to_vec()),
            kind,
            size,
            alloc: size * 2,
            ino: 1000 + size + u64::from(depth) * 7 + name.len() as u64,
            nlink: 1,
            vol,
            available: EntryFields::KIND
                .union(EntryFields::LOGICAL_SIZE)
                .union(EntryFields::ALLOCATED_SIZE),
            ..Default::default()
        }
    }

    fn newest() -> Vec<Record> {
        let mut h1 = rec(1, "h1", Kind::File, 7, ROOT_SLOT);
        h1.ino = 50;
        h1.nlink = 2;
        let mut h2 = h1.clone();
        h2.name = NativeName::unix(b"h2".to_vec());
        h2.flags = flags::HARDLINK_DUP;
        let mut locked = rec(1, "locked", Kind::Dir, 0, ROOT_SLOT);
        locked.flags = flags::INACCESSIBLE;
        let mut bad = rec(1, "z", Kind::File, 0, ROOT_SLOT);
        bad.flags = flags::STAT_ERROR;
        vec![
            rec(0, "/r", Kind::Dir, 0, ROOT_SLOT),
            rec(1, "a", Kind::File, 10, ROOT_SLOT),
            h1,
            h2,
            locked,
            rec(1, "mnt", Kind::Dir, 0, 1),
            rec(2, "x", Kind::File, 5, 1),
            bad,
        ]
    }

    /// The newest scan plus a file on a volume only it met (slot 5), without
    /// the unreadable entry.
    fn middle() -> Vec<Record> {
        let mut v: Vec<Record> = newest()
            .into_iter()
            .filter(|r| !r.has(flags::STAT_ERROR))
            .collect();
        v.insert(2, rec(1, "b", Kind::File, 4, MAX_SLOT));
        v
    }

    fn oldest() -> Vec<Record> {
        let mut v: Vec<Record> = middle().into_iter().filter(|r| r.vol != MAX_SLOT).collect();
        v[1].size = 20;
        v[1].alloc = 40;
        v.insert(2, rec(1, "c", Kind::Symlink, 3, 0));
        v
    }

    fn write_records(path: &Path, records: &[Record]) {
        let mut data = DataWriter::create(path.with_extension("tmp"), FileKind::Records).unwrap();
        let mut encoder = RecordEncoder::new();
        for record in records {
            if let Some(block) = encoder.push(record).unwrap() {
                data.block(block).unwrap();
            }
        }
        if let Some(block) = encoder.finish().unwrap() {
            data.block(block).unwrap();
        }
        data.commit(path).unwrap();
    }

    fn write_delta(path: &Path, base: &[Record], target: &[Record]) {
        let mut data = DataWriter::create(path.with_extension("tmp"), FileKind::Ops).unwrap();
        let mut encoder = OpEncoderBlocks::new();
        {
            let mut builder = DeltaBuilder::new(|op: &DeltaOp| {
                if let Some(block) = encoder.push(op)? {
                    data.block(block)?;
                }
                Ok(())
            });
            diskdrift_core::diff::merge(
                diskdrift_core::testutil::boxed(base.to_vec()),
                diskdrift_core::testutil::boxed(target.to_vec()),
                &mut builder,
            )
            .unwrap();
        }
        if let Some(block) = encoder.finish().unwrap() {
            data.block(block).unwrap();
        }
        data.commit(path).unwrap();
    }

    fn tally(records: &[Record]) -> WalkReport {
        let mut tally = Tally::default();
        records.iter().for_each(|r| tally.add(r));
        tally.report
    }

    fn legacy_meta(
        id: u64,
        stem: &str,
        base: Option<u64>,
        data: &str,
        records: &[Record],
    ) -> String {
        let counts = tally(records);
        serde_json::json!({
            "formatVersion": 1, "id": id, "name": format!("scan-{id}"), "root": "/r",
            "status": "PARTIAL", "startedAt": format!("2026-10-2{id}T10:00:00+02:00"),
            "finishedAt": format!("2026-10-2{id}T10:01:00+02:00"),
            "volume": {"uuid": "ROOT-UUID", "name": "Macintosh HD", "fsType": "apfs",
                       "mountPoint": "/", "volumeGroup": true},
            "options": {"stayOnFilesystem": true, "exclude": [], "lister": "", "threads": 0},
            "spaceBefore": null, "spaceAfter": null,
            "storage": {"stem": stem, "base": base, "dataFile": data, "bytesOnDisk": 4096,
                        "blocks": 1, "items": records.len()},
            "counts": {
                "entries": counts.entries, "files": counts.files, "dirs": counts.dirs,
                "symlinks": counts.symlinks, "others": counts.others,
                "logicalBytes": counts.logical_bytes, "allocatedBytes": counts.allocated_bytes,
                "hardlinkDuplicates": counts.hardlink_duplicates,
                "inaccessibleDirs": counts.inaccessible_dirs, "statErrors": counts.stat_errors,
                "skippedMounts": 0, "excluded": 0,
                "issueCount": counts.inaccessible_dirs + counts.stat_errors,
                "issues": [{"kind": "permission_denied", "path": "/r/locked",
                            "message": "Permission denied (os error 13)"}],
                "devices": (0..=u64::from(MAX_SLOT)).map(|d| 0x1000000 + d).collect::<Vec<_>>(),
                "cancelled": false, "elapsedMs": 60000, "peakPendingDirs": 1,
                "peakBufferedEntries": 1, "hardlinkInodes": counts.hardlink_inodes
            },
            "error": null, "diskdriftVersion": "legacy"
        })
        .to_string()
    }

    /// Ids 1 -> 2 -> 3 (reverse deltas onto the full newest), 4 failed.
    fn legacy_store(name: &str) -> (TestDir, Vec<(u64, Vec<Record>)>) {
        let dir = TestDir::new(name);
        let snaps = dir.path().join("snapshots");
        std::fs::create_dir_all(&snaps).unwrap();
        std::fs::write(
            dir.path().join("store.json"),
            br#"{"format":"diskdrift-snapshots","version":2}"#,
        )
        .unwrap();
        let (s1, s2, s3) = ("261021-100000", "261022-100000", "261023-100000");
        let (old, mid, new) = (oldest(), middle(), newest());
        write_records(&snaps.join(format!("{s3}.dds")), &new);
        write_delta(&snaps.join(format!("{s2}.r{s3}.dds")), &new, &mid);
        write_delta(&snaps.join(format!("{s1}.r{s2}.dds")), &mid, &old);
        for (id, stem, base, data, records) in [
            (1, s1, Some(2), format!("{s1}.r{s2}.dds"), &old),
            (2, s2, Some(3), format!("{s2}.r{s3}.dds"), &mid),
            (3, s3, None, format!("{s3}.dds"), &new),
        ] {
            std::fs::write(
                snaps.join(format!("{stem}.json")),
                legacy_meta(id, stem, base, &data, records),
            )
            .unwrap();
        }
        let mut failed: serde_json::Value =
            serde_json::from_str(&legacy_meta(4, "261024-100000", None, "x", &[])).unwrap();
        failed["status"] = "FAILED".into();
        failed["storage"]["dataFile"] = serde_json::Value::Null;
        std::fs::write(snaps.join("261024-100000.json"), failed.to_string()).unwrap();
        (dir, vec![(1, old), (2, mid), (3, new)])
    }

    /// Rewrites the metadata the way the first v4 migration left it.
    fn damage(store: &Store) {
        for mut meta in store.read_metas().unwrap() {
            let mut descriptor = legacy_volume_descriptor(&meta);
            descriptor.index = 0;
            meta.volume.descriptor = Some(descriptor.clone());
            meta.volumes = vec![descriptor];
            if let Some(counts) = &meta.counts {
                meta.counts = Some(WalkReport {
                    issues: counts.issues.clone(),
                    measurement: Some(Envelope::default()),
                    ..Default::default()
                });
            }
            store.write_meta(&meta).unwrap();
        }
    }

    fn metadata_files(store: &Store) -> Vec<(String, Vec<u8>)> {
        let dir = store.layout().metadata_dir();
        let mut out: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(&p).unwrap(),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn data_files(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<_> = std::fs::read_dir(root.join("snapshots"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "dds"))
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(&p).unwrap(),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn read(store: &Store, id: u64) -> Vec<Record> {
        store
            .records(id)
            .unwrap()
            .collect::<std::io::Result<_>>()
            .unwrap()
    }

    fn assert_tables(store: &Store) {
        for meta in store
            .list()
            .unwrap()
            .into_iter()
            .filter(|m| m.status.is_usable())
        {
            assert_eq!(
                meta.volumes.len(),
                usize::from(MAX_SLOT) + 1,
                "snapshot {}",
                meta.id
            );
            let root = meta.volume.descriptor.clone().unwrap();
            assert_eq!(root.index, ROOT_SLOT);
            assert_eq!(root.identity, NativePath::unix(b"ROOT-UUID".to_vec()));
            assert_eq!(meta.volumes[usize::from(ROOT_SLOT)], root);
            for (slot, descriptor) in meta.volumes.iter().enumerate() {
                assert_eq!(usize::from(descriptor.index), slot);
                if slot != usize::from(ROOT_SLOT) {
                    assert_eq!(descriptor.identity_strength, "weak");
                    assert_eq!(descriptor.provenance, Provenance::Unknown);
                    assert_eq!(
                        descriptor.identity,
                        NativePath::unix(format!("{UNRECORDED_VOLUME_PREFIX}{slot}").into_bytes())
                    );
                }
            }
        }
    }

    fn assert_readable(store: &Store, expected: &[(u64, Vec<Record>)]) {
        for (id, records) in expected {
            assert_eq!(&read(store, *id), records, "snapshot {id}");
            assert_eq!(store.verify(*id).unwrap(), records.len() as u64);
        }
        let metas = store.list().unwrap();
        assert_eq!(metas[0].volume_table_incompatibility(&metas[2]), None);
        assert_eq!(
            metas.iter().find(|m| m.id == 4).unwrap().status,
            Status::Failed
        );
    }

    #[test]
    fn migration_rebuilds_legacy_volume_tables_and_keeps_counts() {
        let (dir, expected) = legacy_store("legacy-repair-migrate");
        let data = data_files(dir.path());
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        assert!(store.layout().is_v4());
        assert_tables(&store);
        assert_readable(&store, &expected);
        for (id, records) in &expected {
            let counts = store.get(*id).unwrap().counts.unwrap();
            let want = tally(records);
            assert_eq!(counts.entries, want.entries);
            assert_eq!(counts.logical_bytes, want.logical_bytes);
            // The legacy counts are kept as they were: no envelope, devices known.
            assert_eq!(counts.measurement, None);
            assert_eq!(counts.devices.len(), usize::from(MAX_SLOT) + 1);
            assert_eq!(counts.elapsed_ms, 60000);
        }
        let files = metadata_files(&store);
        drop(store.lock().unwrap());
        assert_eq!(metadata_files(&store), files);
        assert_eq!(data_files(dir.path()), data);
    }

    #[test]
    fn damaged_legacy_metadata_is_repaired_once_from_the_records() {
        let (dir, expected) = legacy_store("legacy-repair-damaged");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        let data = data_files(dir.path());
        let damaged = Store::open(dir.path()).unwrap();
        // Reads see the repair before it is persisted (see the next test).
        assert_eq!(read(&damaged, 3), expected[2].1);
        assert!(damaged.get(1).unwrap().recorded_counts().is_none());

        let (lock, _) = damaged.lock().unwrap();
        drop(lock);
        assert_tables(&damaged);
        assert_readable(&damaged, &expected);
        for (id, records) in &expected {
            let meta = damaged.get(*id).unwrap();
            let counts = meta.counts.unwrap();
            let want = tally(records);
            assert_eq!(
                (
                    counts.entries,
                    counts.files,
                    counts.dirs,
                    counts.symlinks,
                    counts.others
                ),
                (
                    want.entries,
                    want.files,
                    want.dirs,
                    want.symlinks,
                    want.others
                ),
                "snapshot {id}"
            );
            assert_eq!(counts.logical_bytes, want.logical_bytes);
            assert_eq!(counts.allocated_bytes, want.allocated_bytes);
            assert_eq!(counts.hardlink_duplicates, 1);
            assert_eq!(counts.inaccessible_dirs, 1);
            assert_eq!(
                counts.issue_count,
                want.inaccessible_dirs + want.stat_errors
            );
            assert_eq!(counts.issues.len(), 1);
            assert!(counts.devices.is_empty());
            let measurement = counts.measurement.unwrap();
            assert_eq!(measurement.quality, Some(Quality::LowerBound));
            assert_eq!(
                measurement.provenance.as_deref(),
                Some(REPAIRED_COUNTS_PROVENANCE)
            );
            assert_eq!(measurement.observed_at, meta.finished_at);
        }
        // Hand-checked totals of the newest scan: the duplicate path and the
        // unreadable entry add no bytes.
        let newest = damaged.get(3).unwrap().counts.unwrap();
        assert_eq!(
            (newest.entries, newest.logical_bytes, newest.stat_errors),
            (8, 22, 1)
        );
        let oldest = damaged.get(1).unwrap().counts.unwrap();
        assert_eq!((oldest.symlinks, oldest.logical_bytes), (1, 35));

        // A second run finds nothing to do; data files were never written.
        let files = metadata_files(&damaged);
        drop(damaged.lock().unwrap());
        assert_eq!(metadata_files(&damaged), files);
        assert_eq!(data_files(dir.path()), data);
    }

    #[test]
    fn reads_see_the_repair_before_a_writer_persists_it() {
        let (dir, expected) = legacy_store("legacy-repair-view");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        let metadata = metadata_files(&store);
        let data = data_files(dir.path());

        // A read-only store: every snapshot reads and verifies as it will
        // after the repair, with the same tables.
        let reader = Store::open(dir.path()).unwrap();
        assert_tables(&reader);
        assert_readable(&reader, &expected);
        let listed = reader.list().unwrap();
        assert!(listed.iter().all(|m| m.status != Status::Damaged));
        // The full snapshot's counts come from the records read anyway; the
        // deltas' counts stay unrecorded (never shown as zero) until the
        // repair is persisted.
        let newest = reader.get(3).unwrap();
        let counts = newest.recorded_counts().expect("recounted");
        assert_eq!(
            (counts.entries, counts.logical_bytes, counts.stat_errors),
            (8, 22, 1)
        );
        assert_eq!(
            counts.measurement.as_ref().unwrap().provenance.as_deref(),
            Some(REPAIRED_COUNTS_PROVENANCE)
        );
        for id in [1, 2] {
            assert!(reader.get(id).unwrap().recorded_counts().is_none(), "{id}");
        }
        // Nothing was written.
        assert_eq!(metadata_files(&reader), metadata);
        assert_eq!(data_files(dir.path()), data);

        // The persisted repair gives the same tables and the full snapshot
        // the same counts, and recounts the deltas.
        drop(reader.lock().unwrap());
        let repaired = reader.list().unwrap();
        for (viewed, persisted) in listed.iter().zip(&repaired) {
            assert_eq!(viewed.volumes, persisted.volumes, "{}", viewed.id);
            assert_eq!(viewed.volume, persisted.volume, "{}", viewed.id);
        }
        // As stored (`allocated_known` is not part of the metadata).
        assert_eq!(
            serde_json::to_value(&repaired[2].counts).unwrap(),
            serde_json::to_value(&newest.counts).unwrap()
        );
        assert!(repaired[0].recorded_counts().is_some());
    }

    #[test]
    fn an_interrupted_repair_is_finished_by_the_next_lock() {
        let (dir, expected) = legacy_store("legacy-repair-crash");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        let reference_dir = TestDir::new("legacy-repair-crash-reference");
        copy_dir(dir.path(), reference_dir.path());
        let reference = Store::open(reference_dir.path()).unwrap();
        drop(reference.lock().unwrap());
        let finished = metadata_files(&reference);

        let mut step = 1;
        loop {
            let copy = TestDir::new(&format!("legacy-repair-crash-{step}"));
            copy_dir(dir.path(), copy.path());
            let store = Store::open(copy.path()).unwrap();
            crate::store::crash::arm(Some(step));
            let result = store.lock();
            crate::store::crash::arm(None);
            let interrupted = match result {
                Ok(lock) => {
                    drop(lock);
                    false
                }
                Err(error) => {
                    assert!(error.to_string().contains("simulated crash"), "{error}");
                    true
                }
            };
            let store = Store::open(copy.path()).unwrap();
            drop(store.lock().unwrap());
            assert_eq!(
                metadata_files(&store),
                finished,
                "after crash at step {step}"
            );
            assert_readable(&store, &expected);
            if !interrupted {
                break;
            }
            step += 1;
        }
        assert!(
            step > 3,
            "every metadata write was interrupted once ({step} steps)"
        );
    }

    #[test]
    fn corrupt_legacy_data_is_marked_damaged_and_missing_data_is_only_skipped() {
        for variant in ["missing", "garbage", "flipped-block-byte"] {
            let (dir, expected) = legacy_store(&format!("legacy-repair-unreadable-{variant}"));
            let store = Store::open(dir.path()).unwrap();
            drop(store.lock().unwrap());
            damage(&store);
            // Snapshot 1 is the oldest delta: nothing is reconstructed through it.
            let broken = store
                .read_metas()
                .unwrap()
                .into_iter()
                .find(|m| m.id == 1)
                .unwrap();
            let path = store
                .layout()
                .data_path(broken.storage.data_file.as_deref().unwrap())
                .unwrap();
            match variant {
                "missing" => std::fs::remove_file(&path).unwrap(),
                "garbage" => std::fs::write(&path, b"not a data file").unwrap(),
                _ => {
                    let mut bytes = std::fs::read(&path).unwrap();
                    bytes[10] ^= 0xff;
                    std::fs::write(&path, bytes).unwrap();
                    // Still opens: the damage shows only while decoding.
                    assert!(DataFile::open(&path).is_ok());
                }
            }
            let data_before = std::fs::read(&path).ok();
            let meta_before = metadata_file(&store, 1);

            GROUP_RECOMPUTES.set(0);
            let store = Store::open(dir.path()).unwrap();
            let (events, _observer) = events_of(&store);
            drop(store.lock().unwrap());
            let metas = store.read_metas().unwrap();
            let marked = metas.iter().find(|m| m.id == 1).unwrap();
            if variant == "missing" {
                // Not proven corrupt: left exactly as it was, reported, and
                // counted in the ledger.
                assert_eq!(marked.status, Status::Partial, "{variant}");
                assert_eq!(metadata_file(&store, 1), meta_before, "{variant}");
                assert!(
                    events.lock().unwrap().iter().any(|e| matches!(
                        e,
                        RepairEventKind::Skipped { id: 1, retries_left, .. }
                            if *retries_left == MAX_REPAIR_ATTEMPTS - 1
                    )),
                    "{variant}: {:?}",
                    events.lock().unwrap()
                );
                assert!(dir.path().join(REPAIR_LEDGER_FILE).exists());
            } else {
                assert_eq!(marked.status, Status::Damaged, "{variant}");
                let error = marked.error.as_deref().unwrap();
                assert!(
                    error.starts_with(
                        "legacy metadata repair found this snapshot's stored data corrupt"
                    ) && error.ends_with("(status before the repair: PARTIAL)"),
                    "{variant}: {error}"
                );
                assert!(
                    events
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|e| matches!(e, RepairEventKind::Damaged { id: 1, .. })),
                    "{variant}"
                );
                assert!(!dir.path().join(REPAIR_LEDGER_FILE).exists());
            }
            // The healthy snapshots of the disk are repaired anyway.
            assert_readable_ids(&store, &expected[1..]);
            for id in [2, 3] {
                let counts = store.get(id).unwrap().counts.unwrap();
                assert_eq!(
                    counts.measurement.unwrap().provenance.as_deref(),
                    Some(REPAIRED_COUNTS_PROVENANCE)
                );
                assert!(counts.entries > 0);
            }
            // The data file is kept as it was.
            assert_eq!(std::fs::read(&path).ok(), data_before, "{variant}");

            // Converged: the next writer lock does not recompute the group.
            // (A missing file is only re-opened, which costs nothing.)
            GROUP_RECOMPUTES.set(0);
            drop(store.lock().unwrap());
            assert_eq!(GROUP_RECOMPUTES.get(), 0, "{variant}");
            for _ in 0..MAX_REPAIR_ATTEMPTS {
                drop(store.lock().unwrap());
            }
            let files = metadata_files(&store);
            drop(store.lock().unwrap());
            assert_eq!(metadata_files(&store), files, "{variant}");
        }
    }

    /// The metadata document of snapshot `id`, as stored.
    fn metadata_file(store: &Store, id: u64) -> Vec<u8> {
        let stem = store
            .read_metas()
            .unwrap()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap()
            .storage
            .stem
            .unwrap();
        std::fs::read(store.layout().metadata_dir().join(format!("{stem}.json"))).unwrap()
    }

    type Events = std::sync::Arc<Mutex<Vec<RepairEventKind>>>;

    /// The repair events of this store, from now until the guard is dropped.
    fn events_of(store: &Store) -> (Events, RepairObserver) {
        let events: Events = Default::default();
        let root = store.root.clone();
        let sink = events.clone();
        let observer = observe_repairs(move |event| {
            if event.store == root {
                sink.lock().unwrap().push(event.kind.clone());
            }
        });
        (events, observer)
    }

    #[test]
    fn a_read_error_skips_the_snapshot_and_the_next_lock_repairs_it() {
        let (dir, expected) = legacy_store("legacy-repair-transient");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        let before: Vec<_> = [1, 2, 3].map(|id| metadata_file(&store, id)).into();
        // The middle delta cannot be read during this run; the oldest one is
        // reconstructed through it, and the newest is its base.
        let middle = store
            .layout()
            .data_path(
                store.read_metas().unwrap()[1]
                    .storage
                    .data_file
                    .as_deref()
                    .unwrap(),
            )
            .unwrap();
        INJECTED_READ_FAILURES.lock().unwrap().push(middle.clone());
        let (events, _observer) = events_of(&store);
        let result = store.lock().map(drop);
        INJECTED_READ_FAILURES
            .lock()
            .unwrap()
            .retain(|p| *p != middle);
        result.unwrap();

        let metas = store.read_metas().unwrap();
        assert!(
            metas.iter().all(|m| m.status != Status::Damaged),
            "{metas:?}"
        );
        // Nothing was written: the base of the unreadable delta is held back
        // with it, so the delta does not become unreadable for its table.
        assert_eq!(
            [1, 2, 3].map(|id| metadata_file(&store, id)).to_vec(),
            before
        );
        let events = events.lock().unwrap().clone();
        for id in [1, 2, 3] {
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    RepairEventKind::Skipped { id: skipped, retries_left, .. }
                        if *skipped == id && *retries_left == MAX_REPAIR_ATTEMPTS - 1
                )),
                "{id}: {events:?}"
            );
        }
        assert!(
            matches!(events[0], RepairEventKind::Started { .. }),
            "{events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(RepairEventKind::Finished { rewritten: 0 })
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            RepairEventKind::Skipped { id: 3, reason, .. } if reason.contains("snapshot 2, stored as a delta on it")
        )));

        // The error is gone: the next writer lock repairs both and clears
        // the ledger.
        drop(store.lock().unwrap());
        assert_tables(&store);
        assert_readable(&store, &expected);
        assert!(!dir.path().join(REPAIR_LEDGER_FILE).exists());
    }

    #[test]
    fn a_base_outside_the_group_is_a_fixed_point() {
        // An earlier build marked the middle snapshot DAMAGED by mistake: it
        // is outside the repair, and its table is kept as it is.
        let (dir, _) = legacy_store("legacy-repair-fixed-base");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        let mut middle = store.read_metas().unwrap().remove(1);
        middle.status = Status::Damaged;
        middle.error = Some(
            "legacy metadata repair could not read this snapshot's stored data: Input/output error"
                .into(),
        );
        store.write_meta(&middle).unwrap();
        let oldest = metadata_file(&store, 1);

        GROUP_RECOMPUTES.set(0);
        let (events, _observer) = events_of(&store);
        drop(store.lock().unwrap());
        let metas = store.read_metas().unwrap();
        // Its dependent is not failed against it (marked DAMAGED): both are
        // left as they are.
        assert_eq!(metas[0].status, Status::Partial);
        assert_eq!(metadata_file(&store, 1), oldest);
        assert!(
            events.lock().unwrap().iter().any(|e| matches!(
                e,
                RepairEventKind::Skipped { id: 1, reason, .. } if reason.contains("outside this repair")
            )),
            "{:?}",
            events.lock().unwrap()
        );
        // The full snapshot is repaired.
        assert_eq!(
            metas[2].volume.descriptor.as_ref().unwrap().index,
            ROOT_SLOT
        );
        assert!(!damaged_by_migration(&metas[2]));
        // It is tried a bounded number of times, then no more.
        for _ in 1..MAX_REPAIR_ATTEMPTS {
            drop(store.lock().unwrap());
        }
        GROUP_RECOMPUTES.set(0);
        drop(store.lock().unwrap());
        assert_eq!(GROUP_RECOMPUTES.get(), 0);
        assert_eq!(metadata_file(&store, 1), oldest);
    }

    /// Gives snapshots `ids` metadata that shows no damage (counts kept,
    /// one device for their one-slot table), as a legacy scan that met one
    /// device would have: the repair does not select them, but rewrites them
    /// with their disk's group.
    fn looks_healthy(store: &Store, ids: &[u64]) {
        for mut meta in store.read_metas().unwrap() {
            if !ids.contains(&meta.id) {
                continue;
            }
            meta.counts = Some(WalkReport {
                entries: 7,
                devices: vec![0x1000000],
                ..Default::default()
            });
            assert!(!damaged_by_migration(&meta));
            store.write_meta(&meta).unwrap();
        }
    }

    fn data_path_of(store: &Store, id: u64) -> PathBuf {
        let meta = store
            .read_metas()
            .unwrap()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap();
        store
            .layout()
            .data_path(meta.storage.data_file.as_deref().unwrap())
            .unwrap()
    }

    /// The tables of every usable snapshot agree along their chains.
    fn assert_chains_read(store: &Store) {
        let metas = store.read_metas().unwrap();
        assert!(needing_repair(&metas).is_empty(), "{metas:?}");
    }

    #[test]
    fn an_unreadable_delta_holds_its_base_back_until_its_last_attempt() {
        // Snapshot 2 (a delta on 3, with 1 a delta on it) looks healthy;
        // only 3 is selected. Reading 2 fails during the first lock.
        for give_up in [false, true] {
            let name = format!("legacy-repair-held-base-{give_up}");
            let (dir, expected) = legacy_store(&name);
            let store = Store::open(dir.path()).unwrap();
            drop(store.lock().unwrap());
            damage(&store);
            looks_healthy(&store, &[1, 2]);
            let metadata = metadata_files(&store);
            let middle = data_path_of(&store, 2);
            INJECTED_READ_FAILURES.lock().unwrap().push(middle.clone());
            let (events, _observer) = events_of(&store);
            let result = store.lock().map(drop);
            if !give_up {
                INJECTED_READ_FAILURES
                    .lock()
                    .unwrap()
                    .retain(|p| *p != middle);
            }
            result.unwrap();
            // 3 is held back with 2: rewriting it alone would leave 2 (and 1)
            // with a table its base no longer has.
            assert_eq!(metadata_files(&store), metadata, "{give_up}");
            assert!(
                events.lock().unwrap().iter().any(|e| matches!(
                    e,
                    RepairEventKind::Skipped { id: 2, retries_left, .. }
                        if *retries_left == MAX_REPAIR_ATTEMPTS - 1
                )),
                "{:?}",
                events.lock().unwrap()
            );
            if !give_up {
                // The error is gone: the next lock tries 2 again, although
                // its metadata looks healthy, and repairs the whole chain.
                drop(store.lock().unwrap());
                assert_tables(&store);
                assert_readable(&store, &expected);
                assert!(!dir.path().join(REPAIR_LEDGER_FILE).exists());
                continue;
            }
            // The error stays. On 2's last attempt, 3 is repaired without it,
            // and 2 is reported as left unreadable; nothing is DAMAGED.
            for _ in 1..MAX_REPAIR_ATTEMPTS {
                drop(store.lock().unwrap());
            }
            INJECTED_READ_FAILURES
                .lock()
                .unwrap()
                .retain(|p| *p != middle);
            assert_readable_ids(&store, &expected[2..]);
            assert!(events.lock().unwrap().iter().any(|e| matches!(
                e,
                RepairEventKind::Skipped {
                    id: 2,
                    retries_left: 0,
                    ..
                }
            )));
            let metas = store.read_metas().unwrap();
            assert!(metas.iter().all(|m| m.status != Status::Damaged));
            assert!(needing_repair(&metas).contains(&2));
            // Converged: no further lock recomputes the disk.
            GROUP_RECOMPUTES.set(0);
            drop(store.lock().unwrap());
            assert_eq!(GROUP_RECOMPUTES.get(), 0);
        }
    }

    #[test]
    fn an_interrupted_repair_of_healthy_looking_snapshots_is_finished() {
        // Only the oldest delta is selected; the run rewrites all three.
        let (dir, expected) = legacy_store("legacy-repair-crash-healthy");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        looks_healthy(&store, &[2, 3]);
        let reference_dir = TestDir::new("legacy-repair-crash-healthy-reference");
        copy_dir(dir.path(), reference_dir.path());
        let reference = Store::open(reference_dir.path()).unwrap();
        drop(reference.lock().unwrap());
        let finished = metadata_files(&reference);
        assert_ne!(finished, metadata_files(&store));
        assert_chains_read(&reference);

        let mut step = 1;
        loop {
            let copy = TestDir::new(&format!("legacy-repair-crash-healthy-{step}"));
            copy_dir(dir.path(), copy.path());
            let store = Store::open(copy.path()).unwrap();
            crate::store::crash::arm(Some(step));
            let result = store.lock();
            crate::store::crash::arm(None);
            let interrupted = result.is_err();
            drop(result);
            let store = Store::open(copy.path()).unwrap();
            drop(store.lock().unwrap());
            assert_eq!(
                metadata_files(&store),
                finished,
                "after crash at step {step}"
            );
            assert_readable(&store, &expected);
            assert!(!copy.path().join(REPAIR_LEDGER_FILE).exists(), "{step}");
            if !interrupted {
                break;
            }
            step += 1;
        }
        assert!(step > 3, "{step} steps");
    }

    #[test]
    fn a_chain_a_repair_left_half_done_is_selected_and_finished() {
        // As an earlier build left it: the repaired base and a dependent
        // still on the old table, whose metadata looks healthy.
        let (dir, expected) = legacy_store("legacy-repair-half-done");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        looks_healthy(&store, &[1, 2]);
        let reference_dir = TestDir::new("legacy-repair-half-done-reference");
        copy_dir(dir.path(), reference_dir.path());
        let reference = Store::open(reference_dir.path()).unwrap();
        drop(reference.lock().unwrap());
        let mut newest = reference.read_metas().unwrap().remove(2);
        newest.storage = store.read_metas().unwrap()[2].storage.clone();
        store.write_meta(&newest).unwrap();
        let metas = store.read_metas().unwrap();
        assert_eq!(needing_repair(&metas), HashSet::from([2]));

        drop(store.lock().unwrap());
        assert_eq!(metadata_files(&store), metadata_files(&reference));
        assert_readable(&store, &expected);
    }

    /// Ids 1 -> 2 -> 3 as [`legacy_store`] with only 1 selected; writing
    /// 2's metadata fails (a full disk): 2 and 3 are not written, and the
    /// next lock finishes them although their metadata looks healthy.
    #[cfg(feature = "test-seams")]
    #[test]
    fn a_failed_metadata_write_is_finished_by_the_next_lock() {
        let (dir, expected) = legacy_store("legacy-repair-write-failure");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        looks_healthy(&store, &[2, 3]);
        let stem = store.read_metas().unwrap()[1].storage.stem.clone().unwrap();
        let path = store.layout().metadata_dir().join(format!("{stem}.json"));
        let (events, _observer) = events_of(&store);
        {
            let _failure = crate::fsops::force_unsupported_replacement_once_for(&path);
            drop(store.lock().unwrap());
        }
        for id in [2, 3] {
            assert!(
                events.lock().unwrap().iter().any(|e| matches!(
                    e,
                    RepairEventKind::Skipped { id: skipped, reason, .. }
                        if *skipped == id && reason.contains("could not be written")
                )),
                "{id}: {:?}",
                events.lock().unwrap()
            );
        }
        drop(store.lock().unwrap());
        assert_tables(&store);
        assert_readable(&store, &expected);
        assert!(!dir.path().join(REPAIR_LEDGER_FILE).exists());
    }

    #[test]
    fn a_migrating_lock_spends_one_attempt() {
        let (dir, _) = legacy_store("legacy-repair-migration-attempts");
        // The middle delta cannot be read while the store is migrated.
        let middle = dir
            .path()
            .join("snapshots/261022-100000.r261023-100000.dds");
        INJECTED_READ_FAILURES.lock().unwrap().push(middle.clone());
        let store = Store::open(dir.path()).unwrap();
        let result = store.lock().map(drop);
        INJECTED_READ_FAILURES
            .lock()
            .unwrap()
            .retain(|p| *p != middle);
        result.unwrap();
        assert!(store.layout().is_v4());
        let ledger = Ledger::read(dir.path());
        let meta = store.read_metas().unwrap().remove(1);
        assert_eq!(ledger.attempts(&meta), 1, "{ledger:?}");
    }

    #[test]
    fn a_damaged_snapshot_whose_data_is_not_legacy_is_recorded_once() {
        let (dir, _) = legacy_store("legacy-repair-not-legacy");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        // Snapshot 3's data rewritten as DDS2 (as a current build stores
        // it), its counts erased.
        let path = data_path_of(&store, 3);
        let records: Vec<Record> = read(&store, 3);
        let mut meta = store.read_metas().unwrap().remove(2);
        meta.root_native = Some(diskdrift_core::native::NativeRoot::posix(b"/r".to_vec()));
        let descriptor = store.stream_descriptor(FileKind::Records, &meta).unwrap();
        let mut data = DataWriter::create_dds2(path.with_extension("tmp"), descriptor).unwrap();
        let mut encoder = RecordEncoder::new_dds2_with_volumes(descriptor, &meta.volumes).unwrap();
        for record in &records {
            if let Some(block) = encoder.push(record).unwrap() {
                data.block(block).unwrap();
            }
        }
        if let Some(block) = encoder.finish().unwrap() {
            data.block(block).unwrap();
        }
        data.commit(&path).unwrap();
        meta.counts = Some(WalkReport {
            measurement: Some(Envelope::default()),
            ..Default::default()
        });
        store.write_meta(&meta).unwrap();

        let (events, _observer) = events_of(&store);
        drop(store.lock().unwrap());
        // Nothing was attempted: no notice. It is recorded, and later locks
        // do not select it.
        assert_eq!(*events.lock().unwrap(), vec![]);
        let ledger = Ledger::read(dir.path());
        assert!(ledger.exhausted(&meta), "{ledger:?}");
        let metadata = metadata_files(&store);
        drop(store.lock().unwrap());
        assert_eq!(*events.lock().unwrap(), vec![]);
        assert_eq!(metadata_files(&store), metadata);
        assert_eq!(Ledger::read(dir.path()), ledger);
    }

    /// Legacy snapshots given as (id, base, records), all of one disk; ids
    /// below 10, a base newer than its delta.
    fn custom_store(name: &str, snapshots: &[(u64, Option<u64>, Vec<Record>)]) -> TestDir {
        let dir = TestDir::new(name);
        let snaps = dir.path().join("snapshots");
        std::fs::create_dir_all(&snaps).unwrap();
        std::fs::write(
            dir.path().join("store.json"),
            br#"{"format":"diskdrift-snapshots","version":2}"#,
        )
        .unwrap();
        let stem = |id: u64| format!("26102{id}-100000");
        for (id, base, records) in snapshots {
            let data = match base {
                None => {
                    let data = format!("{}.dds", stem(*id));
                    write_records(&snaps.join(&data), records);
                    data
                }
                Some(base) => {
                    let base_records = &snapshots.iter().find(|s| s.0 == *base).unwrap().2;
                    let data = format!("{}.r{}.dds", stem(*id), stem(*base));
                    write_delta(&snaps.join(&data), base_records, records);
                    data
                }
            };
            std::fs::write(
                snaps.join(format!("{}.json", stem(*id))),
                legacy_meta(*id, &stem(*id), *base, &data, records),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn a_slot_names_the_root_only_in_scans_whose_root_uses_it() {
        // Scan 1's root device got slot 0. After a reboot, scans 2 and 3
        // numbered the root's new device 1, and slot 0 is now a mount.
        let root0 = vec![
            rec(0, "/r", Kind::Dir, 0, 0),
            rec(1, "a", Kind::File, 10, 0),
        ];
        let rebooted = vec![
            rec(0, "/r", Kind::Dir, 0, 1),
            rec(1, "a", Kind::File, 10, 1),
            rec(1, "mnt", Kind::Dir, 0, 0),
            rec(2, "x", Kind::File, 5, 0),
        ];
        // Scan 2 is a delta against scan 3, but its root still uses slot 0:
        // their tables cannot agree without naming the root on slot 1, which
        // was another volume in scan 2.
        let crossed = vec![
            rec(0, "/r", Kind::Dir, 0, 0),
            rec(1, "a", Kind::File, 12, 0),
        ];
        let dir = custom_store(
            "legacy-repair-root-slots",
            &[
                (1, None, root0.clone()),
                (2, Some(3), crossed),
                (3, None, rebooted.clone()),
            ],
        );
        let store = Store::open(dir.path()).unwrap();
        let (events, _observer) = events_of(&store);
        drop(store.lock().unwrap());
        let metas = store.list().unwrap();
        let (first, crossed, third) = (&metas[0], &metas[1], &metas[2]);
        let is_placeholder = |d: &VolumeDescriptor| {
            d.identity
                == NativePath::unix(format!("{UNRECORDED_VOLUME_PREFIX}{}", d.index).into_bytes())
        };
        assert_eq!(first.volume.descriptor.as_ref().unwrap().index, 0);
        assert_eq!(third.volume.descriptor.as_ref().unwrap().index, 1);
        assert!(is_placeholder(&first.volumes[1]), "{:?}", first.volumes);
        assert!(is_placeholder(&third.volumes[0]), "{:?}", third.volumes);
        // Comparing the scans maps the root's slots onto each other; the
        // mount at slot 0 of scan 3 is not taken for the root of scan 1.
        let remap = third.volume_remap(first).unwrap();
        assert_eq!(remap.map(1), Some(0));
        assert!(
            remap
                .map(0)
                .is_some_and(|i| usize::from(i) >= first.volumes.len())
        );
        assert_eq!(read(&store, 1), root0);
        assert_eq!(read(&store, 3), rebooted);
        // The crossing delta is left as it was, not marked DAMAGED (a
        // listing still shows it unreadable).
        let stored = store.read_metas().unwrap().remove(1);
        assert_eq!(stored.status, Status::Partial);
        assert_eq!(stored.volumes.len(), 1);
        assert_eq!(crossed.id, 2);
        assert!(events.lock().unwrap().iter().any(|e| matches!(
            e,
            RepairEventKind::Skipped { id: 2, reason, .. } if reason.contains("slot")
        )));
    }

    #[test]
    fn every_scan_of_a_disk_names_a_root_slot_with_one_identity_and_its_own_descriptor() {
        let (dir, expected) = legacy_store("legacy-repair-one-descriptor");
        // The newest scan saw the disk mounted elsewhere: same volume, other
        // mount path.
        let path = dir.path().join("snapshots/261023-100000.json");
        let mut newest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        newest["volume"]["mountPoint"] = "/Volumes/Elsewhere".into();
        std::fs::write(&path, newest.to_string()).unwrap();
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        drop(store.lock().unwrap());
        let metas = store.list().unwrap();
        let usable: Vec<_> = metas.iter().filter(|m| m.status.is_usable()).collect();
        // The tables agree index by index (the chain reads)...
        for meta in &usable {
            assert!(
                tables_match_by_index(&meta.volumes, &usable[0].volumes),
                "snapshot {}",
                meta.id
            );
        }
        assert_readable(&store, &expected);
        // ...and each scan keeps where it saw the disk mounted, in its table
        // and in its root descriptor (what disk sightings read).
        for meta in &usable {
            let own = meta.volume.descriptor.as_ref().unwrap();
            assert_eq!(&meta.volumes[usize::from(ROOT_SLOT)], own, "{}", meta.id);
            let mount = if meta.id == 3 {
                "/Volumes/Elsewhere"
            } else {
                "/"
            };
            assert_eq!(own.mount_key, NativePath::unix(mount.as_bytes().to_vec()));
        }
    }

    #[test]
    fn snapshots_without_a_disk_are_grouped_by_their_chains_only() {
        let meta = |id: u64, base: Option<u64>, disk: Option<&str>| {
            let mut meta: SnapshotMeta =
                serde_json::from_str(&legacy_meta(id, "s", base, "x.dds", &[])).unwrap();
            meta.disk = disk.map(str::to_owned);
            meta
        };
        let all = vec![
            meta(1, Some(2), None),
            meta(2, None, None),
            meta(3, None, None),
            meta(4, Some(5), Some("d1")),
            meta(5, None, Some("d1")),
            meta(6, None, Some("d2")),
        ];
        let legacy: Vec<usize> = (0..all.len()).collect();
        let mut groups = repair_groups(&all, &legacy, &|_| true);
        groups.sort();
        assert_eq!(groups, vec![vec![0, 1], vec![2], vec![3, 4], vec![5]]);
        // Groups without a selected snapshot are not recomputed.
        let groups = repair_groups(&all, &legacy, &|m: &SnapshotMeta| m.id == 3);
        assert_eq!(groups, vec![vec![2]]);
    }

    #[test]
    fn a_disk_whose_repair_fails_is_skipped_without_failing_the_lock() {
        let (dir, _) = legacy_store("legacy-repair-disk-failure");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        // More devices than a volume table can index.
        let mut newest = store.read_metas().unwrap().remove(2);
        let counts = newest.counts.as_mut().unwrap();
        counts.devices = vec![1; usize::from(u16::MAX) + 2];
        // Kept as legacy counts (no envelope), so the devices are stored.
        counts.measurement = None;
        counts.entries = 8;
        store.write_meta(&newest).unwrap();
        let metadata = metadata_files(&store);

        let (events, _observer) = events_of(&store);
        let (lock, _) = store.lock().expect("the lock is taken anyway");
        drop(lock);
        assert_eq!(metadata_files(&store), metadata);
        for id in [1, 2, 3] {
            assert!(
                events.lock().unwrap().iter().any(|e| matches!(
                    e,
                    RepairEventKind::Skipped { id: skipped, reason, .. }
                        if *skipped == id && reason.contains("failed")
                )),
                "{id}: {:?}",
                events.lock().unwrap()
            );
        }
        let metas = store.read_metas().unwrap();
        assert!(metas.iter().all(|m| m.status != Status::Damaged));
    }

    #[test]
    fn the_repair_tells_its_observers_when_it_starts_and_ends() {
        let (dir, _) = legacy_store("legacy-repair-events");
        let store = Store::open(dir.path()).unwrap();
        drop(store.lock().unwrap());
        damage(&store);
        let (events, observer) = events_of(&store);
        drop(store.lock().unwrap());
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                RepairEventKind::Started {
                    snapshots: vec![1, 2, 3]
                },
                RepairEventKind::Finished { rewritten: 3 }
            ]
        );
        // Nothing to do: nothing to tell.
        drop(store.lock().unwrap());
        assert_eq!(events.lock().unwrap().len(), 2);
        drop(observer);
        damage(&store);
        drop(store.lock().unwrap());
        assert_eq!(events.lock().unwrap().len(), 2, "unregistered");
    }

    fn assert_readable_ids(store: &Store, expected: &[(u64, Vec<Record>)]) {
        for (id, records) in expected {
            assert_eq!(&read(store, *id), records, "snapshot {id}");
            assert_eq!(store.verify(*id).unwrap(), records.len() as u64);
        }
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                copy_dir(&entry.path(), &to.join(entry.file_name()));
            } else {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }
}
