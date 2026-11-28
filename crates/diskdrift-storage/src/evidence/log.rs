#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks::{Identity, Sighting, Strength, VolumeFacts};
    use crate::store::{LeaseAttempt, Store, StoreLayout, StoreMarker};
    use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
    use diskdrift_core::record::{FileId, FileIdScheme, FileIdScope, TimestampResolution};
    use diskdrift_core::testutil::TestDir;
    use std::fs;
    use std::io::Write;
    use std::time::Duration;

    fn entry(digest: u8) -> EvidenceEntry {
        entry_for(7, digest, false)
    }

    fn entry_for(id: u64, digest: u8, resolves_conflict: bool) -> EvidenceEntry {
        entry_for_volume(id, digest, resolves_conflict, vec![1, 2, 3])
    }

    fn entry_for_volume(
        id: u64,
        digest: u8,
        resolves_conflict: bool,
        volume: Vec<u8>,
    ) -> EvidenceEntry {
        EvidenceEntry::full(
            IdentityKey {
                volume: VolumeKey(volume),
                scheme: FileIdScheme::PosixInode64,
                scope: FileIdScope::Volume,
                file_id: FileId { low: id, high: 0 },
                size: 42,
                mtime: 1_700_000_000,
                mtime_nanos: 0,
                precision: TimestampResolution::Seconds,
                btime: None,
            },
            1_700_000_001,
            [digest; 32],
            resolves_conflict,
        )
        .unwrap()
    }

    fn large_entry(id: u64) -> EvidenceEntry {
        EvidenceEntry::full(
            IdentityKey {
                volume: VolumeKey(vec![1, 2, 3]),
                scheme: FileIdScheme::PosixInode64,
                scope: FileIdScope::Volume,
                file_id: FileId {
                    low: id,
                    high: u64::MAX,
                },
                size: u64::MAX,
                mtime: 1_700_000_000,
                mtime_nanos: 999_999_999,
                precision: TimestampResolution::Nanoseconds,
                btime: Some((1_700_000_001, 999_999_999)),
            },
            2_700_000_000,
            [7; 32],
            false,
        )
        .unwrap()
    }

    fn registered_store() -> (TestDir, Store, String) {
        let dir = TestDir::new("evidence-log");
        let store = Store::create(dir.path()).unwrap();
        let (lock, _) = store.lock().unwrap();
        let disk = store
            .update_registry(&lock, |registry| {
                Ok(registry.add(&Sighting {
                    identity: Identity::new(Strength::Uuid, "evidence-log-disk"),
                    volume: VolumeFacts::default(),
                    device: None,
                    mount_point: "/Volumes/evidence".into(),
                    mount_path: diskdrift_core::native::NativePath::unix(
                        b"/Volumes/evidence".to_vec(),
                    ),
                    at: "now".into(),
                    aliases: Vec::new(),
                }))
            })
            .unwrap();
        drop(lock);
        (dir, store, disk)
    }

    #[test]
    fn append_then_reopen_finds_entries() {
        let (_dir, store, disk) = registered_store();
        let (lock, _) = store.lock().unwrap();
        let expected = entry(7);

        append(&lock, &store, &disk, std::slice::from_ref(&expected)).unwrap();
        drop(lock);

        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        assert_eq!(
            index.lookup(expected.key(), expected.kind()).unwrap(),
            Lookup::Found(expected)
        );
    }

    #[test]
    fn batch_lookup_matches_individual_lookups_across_blocks() {
        let (_dir, store, disk) = registered_store();
        let first = entry_for(1, 1, false);
        let second = entry_for(2, 2, false);
        let third = entry_for(3, 3, false);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, &[first.clone(), second.clone()]).unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&third)).unwrap();
        drop(lock);

        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        let requests = vec![
            (7, third.key().clone(), third.kind()),
            (3, first.key().clone(), first.kind()),
            (5, second.key().clone(), second.kind()),
        ];

        assert_eq!(
            index.lookup_many(&requests).unwrap(),
            vec![
                (7, index.lookup(third.key(), third.kind()).unwrap()),
                (3, index.lookup(first.key(), first.kind()).unwrap()),
                (5, index.lookup(second.key(), second.kind()).unwrap()),
            ]
        );
    }

    #[test]
    fn truncated_tail_is_repaired_on_next_append() {
        let (_dir, store, disk) = registered_store();
        let first = entry_for(7, 1, false);
        let second = entry_for(8, 2, false);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&first)).unwrap();
        drop(lock);
        let path = store.evidence_path(&disk).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"interrupted tail")
            .unwrap();

        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&second)).unwrap();
        drop(lock);

        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        assert_eq!(
            index.lookup(first.key(), first.kind()).unwrap(),
            Lookup::Found(first)
        );
        assert_eq!(
            index.lookup(second.key(), second.kind()).unwrap(),
            Lookup::Found(second)
        );
        assert!(!fs::read(path).unwrap().ends_with(b"interrupted tail"));
    }

    #[test]
    #[cfg(feature = "test-seams")]
    fn corrupt_header_replaced_atomically() {
        let (_dir, store, disk) = registered_store();
        let path = store.evidence_path(&disk).unwrap();
        fs::create_dir(store.evidence_dir()).unwrap();
        fs::write(&path, b"old corrupt log").unwrap();
        let (lock, _) = store.lock().unwrap();
        let failure = crate::test_support::fail_next_atomic_replacement_for(&path);
        assert!(append(&lock, &store, &disk, &[entry(1)]).is_err());
        drop(failure);
        assert_eq!(fs::read(&path).unwrap(), b"old corrupt log");
    }

    #[test]
    fn conflict_then_resolution() {
        let (_dir, store, disk) = registered_store();
        let first = entry(1);
        let conflicting = entry(2);
        let resolved = entry_for(7, 3, true);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, &[first.clone(), conflicting]).unwrap();
        drop(lock);
        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        assert_eq!(
            index.lookup(first.key(), first.kind()).unwrap(),
            Lookup::Conflict
        );

        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&resolved)).unwrap();
        drop(lock);
        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        assert_eq!(
            index.lookup(first.key(), first.kind()).unwrap(),
            Lookup::Found(resolved)
        );
    }

    #[test]
    fn lease_is_exclusive_across_handles() {
        let (_dir, store, _) = registered_store();
        let lease = store.verification_lease().unwrap();
        let LeaseAttempt::Held(lease) = lease else {
            panic!("first verification lease must be held");
        };
        assert!(matches!(
            store.verification_lease().unwrap(),
            LeaseAttempt::Busy { pid: Some(pid) } if pid == std::process::id()
        ));
        drop(lease);
    }

    #[test]
    fn writer_session_holds_the_store_verification_lease() {
        let (_dir, store, disk) = registered_store();
        let mut session = EvidenceWriterSession::begin(&store, &disk).unwrap();

        assert!(matches!(
            store.verification_lease().unwrap(),
            LeaseAttempt::Busy { .. }
        ));
        session.publish(std::slice::from_ref(&entry(1))).unwrap();

        drop(session);
        assert!(matches!(
            store.verification_lease().unwrap(),
            LeaseAttempt::Held(_)
        ));
    }

    #[test]
    fn compaction_rewrites_only_retained_identity_entries() {
        let (_dir, store, disk) = registered_store();
        let first = entry_for(1, 1, false);
        let second = entry_for(2, 2, false);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, &[first.clone(), second.clone()]).unwrap();
        let stats = compact(&lock, &store, &disk, |key| key.file_id.low == 2).unwrap();
        drop(lock);

        assert_eq!(stats.retained_entries, 1);
        assert_eq!(stats.dropped_entries, 1);
        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        assert_eq!(
            index.lookup(first.key(), first.kind()).unwrap(),
            Lookup::None
        );
        assert_eq!(
            index.lookup(second.key(), second.kind()).unwrap(),
            Lookup::Found(second)
        );
    }

    #[test]
    fn store_compaction_empties_registered_disk_without_snapshots() {
        let (_dir, store, disk) = registered_store();
        let evidence = entry(7);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&evidence)).unwrap();
        let compacted = store.compact_evidence(&lock).unwrap();
        drop(lock);

        assert_eq!(compacted.len(), 1);
        assert_eq!(compacted[0].0, disk);
        assert_eq!(compacted[0].1.dropped_entries, 1);
        assert_eq!(
            store
                .evidence_log(&compacted[0].0)
                .unwrap()
                .build_index()
                .unwrap()
                .lookup(evidence.key(), evidence.kind())
                .unwrap(),
            Lookup::None
        );
    }

    #[test]
    fn merge_preserves_cross_log_disagreement_as_conflict() {
        let (_dir, store, source) = registered_store();
        let (lock, _) = store.lock().unwrap();
        let target = store
            .update_registry(&lock, |registry| {
                Ok(registry.add(&Sighting {
                    identity: Identity::new(Strength::Uuid, "evidence-target-disk"),
                    volume: VolumeFacts::default(),
                    device: None,
                    mount_point: "/Volumes/target".into(),
                    mount_path: diskdrift_core::native::NativePath::unix(
                        b"/Volumes/target".to_vec(),
                    ),
                    at: "now".into(),
                    aliases: Vec::new(),
                }))
            })
            .unwrap();
        let source_entry = entry_for(7, 1, false);
        let target_entry = entry_for(7, 2, false);
        append(&lock, &store, &source, std::slice::from_ref(&source_entry)).unwrap();
        append(&lock, &store, &target, std::slice::from_ref(&target_entry)).unwrap();

        merge(&lock, &store, &source, &target).unwrap();
        drop(lock);

        assert_eq!(
            store
                .evidence_log(&target)
                .unwrap()
                .build_index()
                .unwrap()
                .lookup(source_entry.key(), source_entry.kind())
                .unwrap(),
            Lookup::Conflict
        );
        assert_eq!(
            store
                .evidence_log(&source)
                .unwrap()
                .build_index()
                .unwrap()
                .lookup(source_entry.key(), source_entry.kind())
                .unwrap(),
            Lookup::Found(source_entry)
        );
    }

    #[test]
    fn orphan_logs_removed_under_writer_lock() {
        let (_dir, store, disk) = registered_store();
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, &[entry(1)]).unwrap();
        drop(lock);
        let ghost = store.evidence_dir().join("ghost.ddh");
        fs::write(&ghost, encode_header("ghost")).unwrap();

        let (lock, _) = store.lock().unwrap();
        assert!(!ghost.exists());
        assert!(store.evidence_path(&disk).unwrap().exists());
        drop(lock);
    }

    #[test]
    fn scratch_dir_contents_removed_under_writer_lock() {
        let (_dir, store, _) = registered_store();
        let scratch = store.scratch_dir().unwrap();
        let artifact = scratch.join("temporary");
        fs::write(&artifact, b"gone").unwrap();

        let (lock, _) = store.lock().unwrap();
        assert!(!artifact.exists());
        drop(lock);
    }

    #[test]
    #[cfg(feature = "test-seams")]
    fn disk_full_preserves_previous_blocks() {
        let (_dir, store, disk) = registered_store();
        let first = entry_for(7, 1, false);
        let second = entry_for(8, 2, false);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&first)).unwrap();
        let failure = crate::test_support::fail_append_after_bytes_for(
            &store.evidence_path(&disk).unwrap(),
            1,
        );
        assert!(append(&lock, &store, &disk, std::slice::from_ref(&second)).is_err());
        drop(failure);
        drop(lock);

        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        assert_eq!(
            index.lookup(first.key(), first.kind()).unwrap(),
            Lookup::Found(first)
        );
    }

    #[cfg(unix)]
    #[test]
    fn evidence_paths_refuse_symlinks_and_invalid_disk_ids() {
        use std::os::unix::fs::symlink;

        let (_dir, store, disk) = registered_store();
        let outside = store.path().join("outside");
        fs::write(&outside, b"outside remains").unwrap();
        symlink(&outside, store.evidence_dir()).unwrap();
        assert!(store.evidence_log(&disk).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside remains");
        fs::remove_file(store.evidence_dir()).unwrap();

        fs::create_dir(store.evidence_dir()).unwrap();
        let path = store.evidence_path(&disk).unwrap();
        symlink(&outside, &path).unwrap();
        assert!(store.evidence_log(&disk).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"bad header").unwrap();
        let temporary = path.with_extension("ddh.tmp");
        symlink(&outside, &temporary).unwrap();
        let (lock, _) = store.lock().unwrap();
        assert!(append(&lock, &store, &disk, &[entry(1)]).is_err());
        assert!(append(&lock, &store, "../escape", &[entry(1)]).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside remains");
    }

    #[test]
    fn all_reserved_names_rejected_in_markers_and_data_references() {
        let dir = TestDir::new("evidence-reserved-names");
        for name in [
            "store.json",
            "lock",
            "disks.lock",
            "disks.json",
            "snapshots",
            "helper",
            "hashes",
            "scratch",
            "verify.lock",
        ] {
            let mut marker = StoreMarker::v4();
            marker.metadata_dir = name.into();
            assert!(
                StoreLayout::v4(dir.path(), &marker).is_err(),
                "metadata {name}"
            );
            let mut marker = StoreMarker::v4();
            marker.registry = name.into();
            assert!(
                StoreLayout::v4(dir.path(), &marker).is_err(),
                "registry {name}"
            );
            let layout = StoreLayout::v4(dir.path(), &StoreMarker::v4()).unwrap();
            if name == "snapshots" {
                assert!(
                    layout.data_path("snapshots/entry.dds").is_ok(),
                    "legacy migrated data remains readable"
                );
            } else {
                assert!(
                    layout.data_path(&format!("{name}/entry.dds")).is_err(),
                    "data {name}"
                );
            }
        }
    }

    #[test]
    fn lock_within_runs_live_marker_validation_and_cleanup() {
        let (_dir, store, _) = registered_store();
        let scratch = store.scratch_dir().unwrap();
        fs::write(scratch.join("stale"), b"cleanup").unwrap();
        let lock = store.lock_within(Duration::ZERO).unwrap().unwrap();
        assert!(!scratch.join("stale").exists());
        drop(lock);

        fs::write(store.path().join("store.json"), b"{}").unwrap();
        assert!(store.lock_within(Duration::ZERO).is_err());
    }

    #[test]
    fn append_splits_on_encoded_bytes_before_entry_count() {
        let (_dir, store, disk) = registered_store();
        let entries = (0..16_384)
            .map(|id| large_entry(id + 1))
            .collect::<Vec<_>>();
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, &entries).unwrap();
        drop(lock);

        let bytes = fs::read(store.evidence_path(&disk).unwrap()).unwrap();
        assert!(
            bytes.windows(4).filter(|window| *window == b"DDHB").count() > 1,
            "the byte limit must split before the 16,384-entry limit"
        );
    }

    #[test]
    fn index_lookup_uses_retained_locator_and_propagates_read_error() {
        let (_dir, store, disk) = registered_store();
        let expected = entry(1);
        let (lock, _) = store.lock().unwrap();
        append(&lock, &store, &disk, std::slice::from_ref(&expected)).unwrap();
        drop(lock);
        let path = store.evidence_path(&disk).unwrap();
        let index = store.evidence_log(&disk).unwrap().build_index().unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(0)
            .unwrap();
        assert!(index.lookup(expected.key(), expected.kind()).is_err());
    }

    #[test]
    fn corrupt_header_is_empty_damaged_index_and_bad_tail_keeps_valid_prefix() {
        let (_dir, store, disk) = registered_store();
        fs::create_dir(store.evidence_dir()).unwrap();
        let path = store.evidence_path(&disk).unwrap();
        fs::write(&path, b"bad header").unwrap();
        let log = store.evidence_log(&disk).unwrap();
        assert_eq!(log.health(), LogHealth::Damaged);
        let index = log.build_index().unwrap();
        assert_eq!(index.health(), LogHealth::Damaged);
        assert_eq!(
            index.lookup(entry(1).key(), entry(1).kind()).unwrap(),
            Lookup::None
        );

        let (lock, _) = store.lock().unwrap();
        let expected = entry(1);
        append(&lock, &store, &disk, std::slice::from_ref(&expected)).unwrap();
        drop(lock);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"bad tail")
            .unwrap();
        let log = store.evidence_log(&disk).unwrap();
        assert_eq!(log.health(), LogHealth::Damaged);
        let index = log.build_index().unwrap();
        assert_eq!(index.health(), LogHealth::Damaged);
        assert_eq!(
            index.lookup(expected.key(), expected.kind()).unwrap(),
            Lookup::Found(expected)
        );
    }
}
use super::codec::{
    BlockReader, BlockReaderError, EntryLocator, EvidenceEntry, HeaderError, StopReason,
    decode_blocks, decode_header, encode_block, encode_header, encoded_block_len,
};
use crate::fsops;
use crate::store::{Ctx, Lease, LeaseAttempt, Result, Store, StoreError, WriteLock, io_err};
use diskdrift_core::duplicates::comparator::EvidenceKind;
use diskdrift_core::duplicates::identity::IdentityKey;
use std::convert::Infallible;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_BLOCK_LEN: usize = 1 << 20;
const BLOCK_HEADER_MIN: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogHealth {
    Healthy,
    Damaged,
    Unsupported,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    None,
    Found(EvidenceEntry),
    Conflict,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactionStats {
    pub retained_entries: u64,
    pub dropped_entries: u64,
    pub read_ms: u64,
    pub rewrite_ms: u64,
}

/// Serializes a verification run's publications behind the store-wide lease.
///
/// The lease prevents separate verification runs from interleaving evidence
/// publication. Each batch still takes the short store writer lock required
/// for registry validation and durable file mutation.
pub struct EvidenceWriterSession<'a> {
    store: &'a Store,
    disk: String,
    _lease: Lease,
}

impl<'a> EvidenceWriterSession<'a> {
    pub fn begin(store: &'a Store, disk: &str) -> Result<Self> {
        is_portable_disk_id(disk)?;
        let LeaseAttempt::Held(lease) = store.verification_lease()? else {
            return Err(StoreError::Invalid(
                "another verification run holds the evidence lease".into(),
            ));
        };
        Ok(Self {
            store,
            disk: disk.into(),
            _lease: lease,
        })
    }

    pub fn publish(&mut self, entries: &[EvidenceEntry]) -> Result<()> {
        let (lock, _) = self.store.lock()?;
        append(&lock, self.store, &self.disk, entries)
    }
}

/// A read-only view of one per-disk DDH1 file. The file handle is opened with
/// no-follow semantics before this type is constructed.
pub struct EvidenceLog {
    path: PathBuf,
    file: Option<File>,
    header_end: u64,
    health: LogHealth,
}

impl EvidenceLog {
    pub(crate) fn empty(_disk: &str, path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            header_end: 0,
            health: LogHealth::Healthy,
        }
    }

    pub(crate) fn from_file(disk: &str, path: PathBuf, file: File) -> Result<Self> {
        let mut bytes =
            vec![0; usize::try_from(file.metadata().at(&path)?.len().min(1024)).unwrap()];
        if !bytes.is_empty() {
            fsops::read_exact_at(&file, &mut bytes, 0).at(&path)?;
        }
        match decode_header(&bytes) {
            Ok((header, used)) if header.disk == disk => {
                let health = inspect_log_health(&file, used as u64, &path)?;
                Ok(Self {
                    path,
                    file: Some(file),
                    header_end: used as u64,
                    health,
                })
            }
            Ok(_)
            | Err(
                HeaderError::Truncated
                | HeaderError::Magic
                | HeaderError::Utf8
                | HeaderError::Crc
                | HeaderError::Kinds,
            ) => Ok(Self {
                path,
                file: Some(file),
                header_end: 0,
                health: LogHealth::Damaged,
            }),
            Err(HeaderError::Version) => Ok(Self {
                path,
                file: Some(file),
                header_end: 0,
                health: LogHealth::Unsupported,
            }),
        }
    }

    pub const fn health(&self) -> LogHealth {
        self.health
    }

    pub fn build_index(&self) -> Result<EvidenceIndex> {
        let Some(file) = self.file.as_ref() else {
            return Ok(EvidenceIndex {
                entries: Vec::new(),
                file: None,
                path: self.path.clone(),
                health: self.health,
                valid_end: self.header_end,
            });
        };
        if self.header_end == 0 {
            return Ok(EvidenceIndex {
                entries: Vec::new(),
                file: Some(file.try_clone().at(&self.path)?),
                path: self.path.clone(),
                health: self.health,
                valid_end: self.header_end,
            });
        }

        let retained = file.try_clone().at(&self.path)?;
        let mut reader = BlockReader::new(file.try_clone().at(&self.path)?, self.header_end);
        let mut entries = Vec::new();
        let health = loop {
            match reader.next_block(|bucket, locator, _| {
                entries.push((bucket, locator));
                Ok::<(), Infallible>(())
            }) {
                Ok(true) => {}
                Ok(false) => break LogHealth::Healthy,
                Err(BlockReaderError::Io(error)) => return Err(io_err(&self.path, error)),
                Err(BlockReaderError::Stop(StopReason::UnknownVersion)) => {
                    break LogHealth::Unsupported;
                }
                Err(BlockReaderError::Stop(StopReason::LogTooLarge)) => {
                    break LogHealth::TooLarge;
                }
                Err(BlockReaderError::Stop(_) | BlockReaderError::Callback(_)) => {
                    break LogHealth::Damaged;
                }
            }
        };
        // Equal buckets must retain append order for conflict resolution.
        entries.sort_by_key(|entry| entry.0);
        Ok(EvidenceIndex {
            entries,
            file: Some(retained),
            path: self.path.clone(),
            health,
            valid_end: reader.valid_end,
        })
    }

    pub(crate) fn read_entries(&self) -> Result<Vec<EvidenceEntry>> {
        let Some(file) = self.file.as_ref() else {
            return Ok(Vec::new());
        };
        if self.header_end == 0 {
            return Ok(Vec::new());
        }
        let mut reader = BlockReader::new(file.try_clone().at(&self.path)?, self.header_end);
        let mut entries = Vec::new();
        loop {
            match reader.next_block(|_, _, entry| {
                entries.push(entry);
                Ok::<(), Infallible>(())
            }) {
                Ok(true) => {}
                Ok(false) => return Ok(entries),
                Err(BlockReaderError::Io(error)) => return Err(io_err(&self.path, error)),
                Err(BlockReaderError::Stop(StopReason::UnknownVersion)) => {
                    return Err(StoreError::Invalid(
                        "DDH1 block version is unsupported".into(),
                    ));
                }
                Err(BlockReaderError::Stop(_) | BlockReaderError::Callback(_)) => {
                    // Compaction must never preserve a damaged tail. The valid
                    // prefix is the same recovery boundary used by append.
                    return Ok(entries);
                }
            }
        }
    }
}

#[derive(Clone)]
enum EffectiveEvidence {
    Found(EvidenceEntry),
    Conflict(EvidenceEntry, EvidenceEntry),
}

#[derive(Clone)]
struct EffectiveRecord {
    key: IdentityKey,
    kind: EvidenceKind,
    evidence: EffectiveEvidence,
}

fn effective_entries(entries: Vec<EvidenceEntry>) -> Vec<EffectiveRecord> {
    let mut effective: Vec<EffectiveRecord> = Vec::new();
    for entry in entries {
        let resolves_conflict = entry.resolves_conflict;
        let plain = entry.without_conflict_resolution();
        let Some(known) = effective
            .iter_mut()
            .find(|known| known.kind == plain.kind() && known.key.matches(plain.key()))
        else {
            effective.push(EffectiveRecord {
                key: plain.key().clone(),
                kind: plain.kind(),
                evidence: EffectiveEvidence::Found(plain),
            });
            continue;
        };
        if resolves_conflict {
            known.evidence = EffectiveEvidence::Found(plain);
            continue;
        }
        known.evidence = match &known.evidence {
            EffectiveEvidence::Found(previous) if previous.digest() != plain.digest() => {
                EffectiveEvidence::Conflict(previous.clone(), plain)
            }
            EffectiveEvidence::Found(_) => EffectiveEvidence::Found(plain),
            EffectiveEvidence::Conflict(first, second) => {
                EffectiveEvidence::Conflict(first.clone(), second.clone())
            }
        };
    }
    effective
}

fn combine_effective(left: EffectiveEvidence, right: EffectiveEvidence) -> EffectiveEvidence {
    match (left, right) {
        (EffectiveEvidence::Found(left), EffectiveEvidence::Found(right)) => {
            if left.digest() == right.digest() {
                EffectiveEvidence::Found(left)
            } else {
                EffectiveEvidence::Conflict(left, right)
            }
        }
        (EffectiveEvidence::Conflict(first, second), _) => {
            EffectiveEvidence::Conflict(first, second)
        }
        (_, EffectiveEvidence::Conflict(first, second)) => {
            EffectiveEvidence::Conflict(first, second)
        }
    }
}

/// Atomically rewrites `target` with the effective evidence from both logs.
/// A merge never lets history order turn a conflict into a trusted digest.
pub fn merge(lock: &WriteLock, store: &Store, source: &str, target: &str) -> Result<()> {
    store.validate_lock(lock)?;
    if source == target {
        return Err(StoreError::Invalid(
            "cannot merge an evidence log into itself".into(),
        ));
    }
    is_portable_disk_id(source)?;
    is_portable_disk_id(target)?;
    let registry = store.registry()?;
    for disk in [source, target] {
        if registry.get(disk).is_none() {
            return Err(StoreError::UnknownDisk(disk.into()));
        }
    }
    let mut merged = effective_entries(store.evidence_log(source)?.read_entries()?);
    for incoming in effective_entries(store.evidence_log(target)?.read_entries()?) {
        if let Some(known) = merged
            .iter_mut()
            .find(|known| known.kind == incoming.kind && known.key.matches(&incoming.key))
        {
            known.evidence = combine_effective(known.evidence.clone(), incoming.evidence);
        } else {
            merged.push(incoming);
        }
    }
    let mut entries = Vec::new();
    for record in merged {
        match record.evidence {
            EffectiveEvidence::Found(entry) => entries.push(entry),
            EffectiveEvidence::Conflict(first, second) => {
                entries.push(first);
                entries.push(second);
            }
        }
    }
    let directory_path = store.ensure_evidence_dir()?;
    let directory = fsops::open_directory_nofollow(&directory_path).at(&directory_path)?;
    let path = store.evidence_path(target)?;
    let blocks = encode_blocks(&entries)?;
    replace_log(&directory, &path, target, &blocks)
}

fn inspect_log_health(file: &File, start: u64, path: &Path) -> Result<LogHealth> {
    let mut reader = BlockReader::new(file.try_clone().at(path)?, start);
    loop {
        match reader.next_block(|_, _, _| Ok::<(), Infallible>(())) {
            Ok(true) => {}
            Ok(false) => return Ok(LogHealth::Healthy),
            Err(BlockReaderError::Io(error)) => return Err(io_err(path, error)),
            Err(BlockReaderError::Stop(StopReason::UnknownVersion)) => {
                return Ok(LogHealth::Unsupported);
            }
            Err(BlockReaderError::Stop(StopReason::LogTooLarge)) => {
                return Ok(LogHealth::TooLarge);
            }
            Err(BlockReaderError::Stop(_) | BlockReaderError::Callback(_)) => {
                return Ok(LogHealth::Damaged);
            }
        }
    }
}

/// A compact bucket index and the already-validated no-follow log handle.
/// Each tuple in `entries` is exactly two `u64` values: the bucket and locator.
pub struct EvidenceIndex {
    entries: Vec<(u64, EntryLocator)>,
    file: Option<File>,
    path: PathBuf,
    health: LogHealth,
    valid_end: u64,
}

impl EvidenceIndex {
    pub const fn health(&self) -> LogHealth {
        self.health
    }

    pub fn lookup(&self, key: &IdentityKey, kind: EvidenceKind) -> Result<Lookup> {
        let Some(file) = self.file.as_ref() else {
            return Ok(Lookup::None);
        };
        let bucket = key.bucket();
        let start = self.entries.partition_point(|entry| entry.0 < bucket);
        let end = self.entries.partition_point(|entry| entry.0 <= bucket);
        let mut newest = None;
        let mut conflict = false;
        for (_, locator) in &self.entries[start..end] {
            let entry = decode_locator(file, &self.path, *locator)?;
            if entry.kind() != kind || !entry.key().matches(key) {
                continue;
            }
            if entry.resolves_conflict {
                newest = Some(entry);
                conflict = false;
            } else if let Some(previous) = newest.as_ref() {
                if previous.digest() != entry.digest() {
                    conflict = true;
                } else {
                    newest = Some(entry);
                }
            } else {
                newest = Some(entry);
            }
        }
        Ok(if conflict {
            Lookup::Conflict
        } else {
            newest.map_or(Lookup::None, Lookup::Found)
        })
    }

    /// Resolves many candidate members while decoding each referenced DDH1 block once.
    pub fn lookup_many(
        &self,
        requests: &[(usize, IdentityKey, EvidenceKind)],
    ) -> Result<Vec<(usize, Lookup)>> {
        let Some(file) = self.file.as_ref() else {
            return Ok(requests
                .iter()
                .map(|(slot, _, _)| (*slot, Lookup::None))
                .collect());
        };

        let mut candidates = Vec::new();
        for (request, (_, key, _)) in requests.iter().enumerate() {
            let bucket = key.bucket();
            let start = self.entries.partition_point(|entry| entry.0 < bucket);
            let end = self.entries.partition_point(|entry| entry.0 <= bucket);
            candidates.extend(
                self.entries[start..end].iter().map(|(_, locator)| {
                    (locator.block_offset(), locator.payload_offset(), request)
                }),
            );
        }
        candidates.sort_unstable_by_key(|candidate| (candidate.0, candidate.1));

        let mut newest = vec![None; requests.len()];
        let mut conflicts = vec![false; requests.len()];
        let mut start = 0;
        while start < candidates.len() {
            let block_offset = candidates[start].0;
            let entries = decode_block_entries(file, &self.path, block_offset)?;
            let mut end = start + 1;
            while end < candidates.len() && candidates[end].0 == block_offset {
                end += 1;
            }
            for (_, payload_offset, request) in &candidates[start..end] {
                let Some((_, entry)) = entries
                    .iter()
                    .find(|(locator, _)| locator.payload_offset() == *payload_offset)
                else {
                    return Err(StoreError::Corrupt("invalid DDH1 indexed entry".into()));
                };
                let (_, key, kind) = &requests[*request];
                if entry.kind() != *kind || !entry.key().matches(key) {
                    continue;
                }
                if entry.resolves_conflict {
                    newest[*request] = Some(entry.clone());
                    conflicts[*request] = false;
                } else if let Some(previous) = newest[*request].as_ref() {
                    if previous.digest() != entry.digest() {
                        conflicts[*request] = true;
                    } else {
                        newest[*request] = Some(entry.clone());
                    }
                } else {
                    newest[*request] = Some(entry.clone());
                }
            }
            start = end;
        }

        Ok(requests
            .iter()
            .enumerate()
            .map(|(request, (slot, _, _))| {
                (
                    *slot,
                    if conflicts[request] {
                        Lookup::Conflict
                    } else {
                        newest[request].clone().map_or(Lookup::None, Lookup::Found)
                    },
                )
            })
            .collect())
    }
}

fn decode_locator(file: &File, path: &Path, locator: EntryLocator) -> Result<EvidenceEntry> {
    let entries = decode_block_entries(file, path, locator.block_offset())?;
    entries
        .into_iter()
        .find(|(local, _)| local.payload_offset() == locator.payload_offset())
        .map(|(_, entry)| entry)
        .ok_or_else(|| StoreError::Corrupt("invalid DDH1 indexed entry".into()))
}

fn decode_block_entries(
    file: &File,
    path: &Path,
    offset: u64,
) -> Result<Vec<(EntryLocator, EvidenceEntry)>> {
    let mut prefix = [0; 14];
    fsops::read_exact_at(file, &mut prefix, offset).at(path)?;
    let header_len = u32::from_le_bytes(prefix[6..10].try_into().unwrap()) as usize;
    let payload_len = u32::from_le_bytes(prefix[10..14].try_into().unwrap()) as usize;
    let total = header_len
        .checked_add(payload_len)
        .and_then(|length| length.checked_add(8))
        .filter(|length| *length <= MAX_BLOCK_LEN && header_len >= BLOCK_HEADER_MIN)
        .ok_or_else(|| StoreError::Corrupt("invalid DDH1 block length in evidence index".into()))?;
    let mut block = vec![0; total];
    fsops::read_exact_at(file, &mut block, offset).at(path)?;
    // Revalidate the complete independently checksummed frame. The retained
    // index cannot make evidence trustworthy after its backing file changes.
    let decoded = decode_blocks(&block, 0);
    if decoded.stop.is_some() {
        return Err(StoreError::Corrupt("invalid DDH1 indexed block".into()));
    }
    Ok(decoded.entries)
}

pub(crate) fn is_portable_disk_id(disk: &str) -> Result<()> {
    let valid = !disk.is_empty()
        && disk.len() <= 240
        && disk
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(StoreError::Invalid(
            "disk ID must be one portable filename component ([A-Za-z0-9._-]+)".into(),
        ))
    }
}

pub fn append(
    lock: &WriteLock,
    store: &Store,
    disk: &str,
    entries: &[EvidenceEntry],
) -> Result<()> {
    store.validate_lock(lock)?;
    is_portable_disk_id(disk)?;
    if store.registry()?.get(disk).is_none() {
        return Err(StoreError::UnknownDisk(disk.into()));
    }
    if entries.is_empty() {
        return Ok(());
    }
    let directory_path = store.ensure_evidence_dir()?;
    let directory = fsops::open_directory_nofollow(&directory_path).at(&directory_path)?;
    let path = store.evidence_path(disk)?;
    let log = store.evidence_log(disk)?;
    let blocks = encode_blocks(entries)?;

    if log.health == LogHealth::Unsupported {
        return Err(StoreError::Invalid(
            "DDH1 log version is unsupported".into(),
        ));
    }
    if log.health == LogHealth::TooLarge {
        return Err(StoreError::Invalid("DDH1 log exceeds locator limit".into()));
    }
    if log.file.is_none() || log.header_end == 0 {
        return replace_log(&directory, &path, disk, &blocks);
    }
    let index = log.build_index()?;
    if index.health == LogHealth::Unsupported {
        return Err(StoreError::Invalid(
            "DDH1 block version is unsupported".into(),
        ));
    }
    if index.health == LogHealth::TooLarge {
        return Err(StoreError::Invalid("DDH1 log exceeds locator limit".into()));
    }
    let mut file = fsops::open_append_regular_nofollow_at(&directory, &path).at(&path)?;
    let current_len = file.metadata().at(&path)?.len();
    if current_len > index.valid_end {
        file.set_len(index.valid_end).at(&path)?;
        fsops::flush_file(&file).at(&path)?;
    }
    for block in blocks {
        fsops::append_all(&mut file, &path, &block).at(&path)?;
    }
    fsops::flush_file(&file).at(&path)
}

/// Atomically rewrites one disk's evidence log, retaining entries selected by
/// the current snapshot identity stream.
pub fn compact(
    lock: &WriteLock,
    store: &Store,
    disk: &str,
    retain: impl FnMut(&IdentityKey) -> bool,
) -> Result<CompactionStats> {
    store.validate_lock(lock)?;
    is_portable_disk_id(disk)?;
    if store.registry()?.get(disk).is_none() {
        return Err(StoreError::UnknownDisk(disk.into()));
    }
    let directory_path = store.ensure_evidence_dir()?;
    let directory = fsops::open_directory_nofollow(&directory_path).at(&directory_path)?;
    let path = store.evidence_path(disk)?;
    let log = store.evidence_log(disk)?;
    if matches!(log.health, LogHealth::Unsupported | LogHealth::TooLarge) {
        return Err(StoreError::Invalid(
            "DDH1 log cannot be compacted by this build".into(),
        ));
    }
    if log.file.is_none() {
        return Ok(CompactionStats::default());
    }
    let read_at = Instant::now();
    let entries = log.read_entries()?;
    let read_ms = u64::try_from(read_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut retain = retain;
    let retained = entries
        .iter()
        .filter(|entry| retain(entry.key()))
        .cloned()
        .collect::<Vec<_>>();
    let dropped_entries =
        u64::try_from(entries.len().saturating_sub(retained.len())).unwrap_or(u64::MAX);
    let rewrite_at = Instant::now();
    let blocks = encode_blocks(&retained)?;
    replace_log(&directory, &path, disk, &blocks)?;
    Ok(CompactionStats {
        retained_entries: u64::try_from(retained.len()).unwrap_or(u64::MAX),
        dropped_entries,
        read_ms,
        rewrite_ms: u64::try_from(rewrite_at.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn replace_log(directory: &File, path: &Path, disk: &str, blocks: &[Vec<u8>]) -> Result<()> {
    let temporary = path.with_extension("ddh.tmp");
    let mut file =
        fsops::open_truncate_regular_nofollow_at(directory, &temporary).at(&temporary)?;
    fsops::append_all(&mut file, &temporary, &encode_header(disk)).at(&temporary)?;
    for block in blocks {
        fsops::append_all(&mut file, &temporary, block).at(&temporary)?;
    }
    fsops::flush_file(&file).at(&temporary)?;
    drop(file);
    let temporary_name = temporary
        .file_name()
        .ok_or_else(|| StoreError::Invalid("invalid DDH1 temporary name".into()))?;
    let path_name = path
        .file_name()
        .ok_or_else(|| StoreError::Invalid("invalid DDH1 log name".into()))?;
    fsops::replace_atomic_at(
        directory,
        std::path::Path::new(temporary_name),
        std::path::Path::new(path_name),
    )
    .at(path)?;
    fsops::sync_directory(directory).at(path)
}

fn encode_blocks(entries: &[EvidenceEntry]) -> Result<Vec<Vec<u8>>> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    let mut reserved = 0usize;
    for entry in entries {
        // A singleton's complete frame reserves its own header, volume row, and
        // maximum observed-time delta. Summing those frames is conservative for
        // a shared block and avoids rescanning the growing candidate block.
        let reserve = encoded_block_len(std::slice::from_ref(entry)).map_err(|_| {
            StoreError::Invalid("one DDH1 evidence entry exceeds the block limit".into())
        })?;
        if !current.is_empty()
            && (current.len() == 16_384 || reserved.saturating_add(reserve) > MAX_BLOCK_LEN)
        {
            blocks.push(encode_block(&current).map_err(|_| {
                StoreError::Invalid("DDH1 evidence block exceeds its limit".into())
            })?);
            current.clear();
            reserved = 0;
        }
        if reserve > MAX_BLOCK_LEN {
            return Err(StoreError::Invalid(
                "one DDH1 evidence entry exceeds the block limit".into(),
            ));
        }
        reserved += reserve;
        current.push(entry.clone());
    }
    if !current.is_empty() {
        blocks
            .push(encode_block(&current).map_err(|_| {
                StoreError::Invalid("DDH1 evidence block exceeds its limit".into())
            })?);
    }
    Ok(blocks)
}
