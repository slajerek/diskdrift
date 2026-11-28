use super::spill::{MemberEvidence, MemberSlot, Spill};
use crate::config::Effective;
use crate::snapshots::{AppError, Result, open_store};
use diskdrift_core::duplicates::comparator::{
    CandidateStrategy, Comparator, Digest, EvidenceKind, ExactBlake3, FileState,
};
use diskdrift_core::duplicates::group::{GroupEntry, LinkKey, SizeKey, group_by_size};
use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
use diskdrift_core::native::NativePath;
use diskdrift_core::paths::{PathStack, components_under};
use diskdrift_core::record::{EntryFields, FileIdScheme, Kind};
use diskdrift_storage::evidence::Lookup;
use diskdrift_storage::{SnapshotMeta, Store};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeBinding {
    pub key: VolumeKey,
    pub disk: String,
}

/// Returns descriptors whose ownership is durable in snapshot and disk metadata.
///
/// Registry mounts and aliases are historical observations, not binding evidence.
/// A secondary volume therefore needs an exact persisted device serial that
/// matches the snapshot disk's persisted device serial.
pub fn volume_bindings(store: &Store, meta: &SnapshotMeta) -> Vec<Option<VolumeBinding>> {
    let Some(disk) = meta.disk.as_ref() else {
        return vec![None; meta.volumes.len()];
    };
    let disk_serial = store.registry().ok().and_then(|registry| {
        registry
            .get(disk)
            .and_then(|known| known.device.as_ref())
            .and_then(|device| device.serial.as_deref())
            .map(str::to_owned)
    });
    meta.volumes
        .iter()
        .map(|descriptor| {
            let key = VolumeKey::from_descriptor(
                &descriptor.platform,
                &descriptor.identity_strength,
                &descriptor.identity,
            )?;
            let owns_root = meta
                .volume
                .descriptor
                .as_ref()
                .is_some_and(|root| root == descriptor);
            let owns_secondary = descriptor
                .device_serial
                .as_deref()
                .zip(disk_serial.as_deref())
                .is_some_and(|(volume, disk)| volume == disk);
            (owns_root || owns_secondary).then_some(VolumeBinding {
                key,
                disk: disk.clone(),
            })
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct DiscoveryRequest {
    pub snapshot: String,
    pub path: Option<PathBuf>,
    pub min_size: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Keys,
    Grouped,
    Targets,
    Evidence,
    Paths,
    Spill,
}
pub struct Discovered {
    pub meta: SnapshotMeta,
    pub volumes: Vec<Option<VolumeBinding>>,
    pub groups: Vec<GroupEntry>,
    pub slots: Vec<MemberSlot>,
    pub aliases: Vec<(u32, u64)>,
    pub outside_aliases: Vec<(u32, u32)>,
    pub spill: Spill,
}

pub fn discover(
    settings: &Effective,
    req: &DiscoveryRequest,
    cancel: &AtomicBool,
    progress: &(dyn Fn(Phase, u64, u64) + Sync),
) -> Result<Discovered> {
    let store = open_store(settings)?
        .ok_or_else(|| AppError::Usage("snapshot store does not exist".into()))?;
    let meta = store.resolve(&req.snapshot)?;
    let root = meta
        .root_native
        .as_ref()
        .ok_or_else(|| AppError::Usage("snapshot has no exact native root".into()))?;
    let scope = match req.path.as_ref() {
        Some(path) => {
            let native = diskdrift_platform::native_path(path.as_os_str());
            validate_scope_path(&native)?;
            components_under(&root.path, &native)
                .map_err(|e| AppError::Usage(e.to_string()))?
                .ok_or_else(|| AppError::Usage("path is outside the scanned root".into()))?
        }
        None => Vec::new(),
    };
    let volumes = volume_bindings(&store, &meta);
    let mut keys = Vec::new();
    let mut links = Vec::new();
    let mut stack = PathStack::new();
    for (ordinal, record) in store.records(meta.id)?.enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(AppError::Runtime("cancelled".into()));
        }
        let record = record.map_err(|error| {
            AppError::Store(diskdrift_storage::StoreError::Corrupt(error.to_string()))
        })?;
        stack
            .set(record.depth, &record.name)
            .map_err(|e| AppError::Store(diskdrift_storage::StoreError::Corrupt(e.to_string())))?;
        let in_scope = scope.is_empty()
            || stack
                .starts_with(&scope)
                .map_err(|e| AppError::Usage(e.to_string()))?;
        let Some(_binding) = volumes.get(record.vol as usize).and_then(Option::as_ref) else {
            continue;
        };
        if record.kind != Kind::File
            || !record.has_observed_size()
            || record.size == 0
            || record.size < req.min_size
        {
            continue;
        }
        let ordinal = u32::try_from(ordinal)
            .map_err(|_| AppError::Runtime("snapshot has too many records".into()))?;
        keys.push(SizeKey {
            size: record.size,
            ordinal,
            in_scope,
        });
        if record.nlink > 1
            && record.available.contains(EntryFields::FILE_ID)
            && record.file_id != diskdrift_core::record::FileId::ZERO
            && record.file_id_scheme != FileIdScheme::Unavailable
        {
            links.push(LinkKey {
                ordinal,
                volume: record.vol,
                scheme: record.file_id_scheme,
                scope: record.file_id_scope,
                file_id: record.file_id,
            });
        }
    }
    progress(Phase::Keys, keys.len() as u64, keys.len() as u64);
    let candidates = match ExactBlake3.candidate_strategy() {
        CandidateStrategy::EqualLogicalSize => group_by_size(keys, links),
    };
    progress(
        Phase::Grouped,
        candidates.members.len() as u64,
        candidates.groups.len() as u64,
    );
    let mut targets: Vec<_> = candidates
        .members
        .iter()
        .enumerate()
        .map(|(target, &ordinal)| (ordinal, target as u32))
        .collect();
    targets.sort_unstable();
    let mut slots = vec![MemberSlot::default(); candidates.members.len()];
    progress(Phase::Targets, targets.len() as u64, slots.len() as u64);
    let scratch = store
        .scratch_dir()
        .map_err(|e| AppError::Runtime(e.to_string()))?;
    let mut spill = Spill::create(&scratch).map_err(|e| AppError::Runtime(e.to_string()))?;
    let evidence_index = meta
        .disk
        .as_deref()
        .map(|disk| store.evidence_log(disk))
        .transpose()?
        .map(|log| log.build_index())
        .transpose()?;
    progress(Phase::Evidence, 0, 0);
    let mut alias_targets = candidates.aliases.clone();
    alias_targets.sort_unstable_by_key(|(_, ordinal)| *ordinal);
    let mut aliases = Vec::new();
    let mut evidence_targets = Vec::new();
    let mut stack = PathStack::new();
    let mut next = 0;
    for (ordinal, record) in store.records(meta.id)?.enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(AppError::Runtime("cancelled".into()));
        }
        let record = record.map_err(|error| {
            AppError::Store(diskdrift_storage::StoreError::Corrupt(error.to_string()))
        })?;
        stack
            .set(record.depth, &record.name)
            .map_err(|e| AppError::Store(diskdrift_storage::StoreError::Corrupt(e.to_string())))?;
        let ordinal = u32::try_from(ordinal)
            .map_err(|_| AppError::Runtime("snapshot has too many records".into()))?;
        let path = stack
            .path()
            .map_err(|e| AppError::Store(diskdrift_storage::StoreError::Corrupt(e.to_string())))?;
        if let Ok(alias) = alias_targets.binary_search_by_key(&ordinal, |(_, alias)| *alias) {
            let (member, _) = alias_targets[alias];
            let offset = spill
                .push_alias(&path)
                .map_err(|e| AppError::Runtime(e.to_string()))?;
            aliases.push((member, offset));
        }
        while next < targets.len() && targets[next].0 < ordinal {
            next += 1;
        }
        if next >= targets.len() || targets[next].0 != ordinal {
            continue;
        }
        let target = targets[next].1 as usize;
        let key = volumes
            .get(record.vol as usize)
            .and_then(Option::as_ref)
            .and_then(|binding| IdentityKey::from_record(&record, &binding.key).ok());
        let path_off = spill
            .push_member(&path, key.as_ref(), record.vol)
            .map_err(|e| AppError::Runtime(e.to_string()))?;
        if let Some(key) = key.as_ref() {
            evidence_targets.push((target, key.clone()));
        }
        let state = if key.is_some() {
            FileState::Unverified
        } else {
            FileState::UnsupportedEvidence
        };
        slots[target] = MemberSlot::new(path_off, state, 0, None);
        next += 1;
    }
    aliases.sort_unstable_by_key(|(member, _)| *member);
    progress(Phase::Paths, slots.len() as u64, slots.len() as u64);
    if let Some(index) = evidence_index.as_ref() {
        let requests = evidence_targets
            .iter()
            .flat_map(|(slot, key)| {
                [
                    (*slot, key.clone(), EvidenceKind::Sample1),
                    (*slot, key.clone(), EvidenceKind::Full1),
                ]
            })
            .collect::<Vec<_>>();
        let mut evidence = vec![MemberEvidence::default(); slots.len()];
        for ((_, _, kind), (slot, lookup)) in requests.iter().zip(index.lookup_many(&requests)?) {
            let target = &mut evidence[slot];
            match (kind, lookup) {
                (EvidenceKind::Sample1, Lookup::Found(entry)) => {
                    if let Digest::Sample(digest) = entry.digest() {
                        target.sample = Some((digest, entry.observed_at));
                    }
                }
                (EvidenceKind::Full1, Lookup::Found(entry)) => {
                    if let Digest::Full(digest) = entry.digest() {
                        target.full = Some((digest, entry.observed_at));
                    }
                }
                (EvidenceKind::Sample1, Lookup::Conflict) => target.sample_conflict = true,
                (EvidenceKind::Full1, Lookup::Conflict) => target.full_conflict = true,
                (_, Lookup::None) => {}
            }
        }
        for (slot, evidence) in evidence.into_iter().enumerate() {
            if evidence == MemberEvidence::default() {
                continue;
            }
            let evidence_off = spill
                .push_evidence(&evidence)
                .map_err(|e| AppError::Runtime(e.to_string()))?;
            let member = slots[slot];
            slots[slot] = MemberSlot::new(
                member.path_off(),
                member.state(),
                evidence_off,
                Some(&evidence),
            );
        }
    }
    spill
        .finish()
        .map_err(|e| AppError::Runtime(e.to_string()))?;
    progress(Phase::Spill, slots.len() as u64, slots.len() as u64);
    Ok(Discovered {
        meta,
        volumes,
        groups: candidates.groups,
        slots,
        aliases,
        outside_aliases: candidates.outside_aliases,
        spill,
    })
}

/// Reject syntactic components instead of normalizing them: a scope must name one
/// exact native path before either record stream is opened.
fn validate_scope_path(path: &NativePath) -> Result<()> {
    let invalid = match path {
        NativePath::Unix(bytes) => bytes
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"." | b"..")),
        NativePath::Windows(words) => words
            .split(|word| matches!(*word, slash if slash == b'/' as u16 || slash == b'\\' as u16))
            .any(|part| part == [b'.' as u16] || part == [b'.' as u16, b'.' as u16]),
    };
    if invalid {
        return Err(AppError::Usage(
            "path must not contain . or .. components".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Overrides, resolve_with};
    use crate::test_support::{set_root_volume, unix_volume_descriptor};
    use diskdrift_core::native::{NativeName, NativePath, NativeRoot};
    use diskdrift_core::record::{FileId, Record};
    use diskdrift_core::testutil::TestDir;
    use diskdrift_core::walk::WalkReport;
    use diskdrift_storage::disks::{Alias, DeviceFacts, Identity, Sighting, Strength};
    use diskdrift_storage::evidence::{EvidenceEntry, append};
    use diskdrift_storage::{ScanOptions, Status, VolumeIdentity, meta};
    use std::sync::Mutex;

    fn fixture(name: &str) -> (TestDir, Effective, Store, u64) {
        let temp = TestDir::new(name);
        let db = temp.path().join("store");
        let store = Store::create(&db).unwrap();
        let settings = resolve_with(
            &Overrides {
                db: Some(db),
                ..Default::default()
            },
            temp.path(),
            temp.path(),
        )
        .unwrap();
        let mut meta = SnapshotMeta {
            format_version: meta::META_FORMAT_VERSION,
            id: 0,
            name: "duplicates".into(),
            root: "/root".into(),
            root_native: Some(NativeRoot::posix(b"/root".to_vec())),
            disk: None,
            root_in_volume: None,
            root_in_volume_native: None,
            status: Status::InProgress,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: None,
            volume: VolumeIdentity {
                uuid: Some("disk".into()),
                fs_type: "apfs".into(),
                mount_point: "/".into(),
                ..Default::default()
            },
            volumes: Vec::new(),
            options: ScanOptions::default(),
            space_before: None,
            space_after: None,
            storage: Default::default(),
            counts: None,
            error: None,
            diskdrift_version: "test".into(),
        };
        set_root_volume(&mut meta, unix_volume_descriptor("disk", "/"));
        let (lock, _) = store.lock().unwrap();
        let mut writer = store.begin(lock, meta, None).unwrap();
        writer
            .push(&Record {
                depth: 0,
                name: NativeName::unix(b"/root".to_vec()),
                kind: Kind::Dir,
                ..Default::default()
            })
            .unwrap();
        for (name, file_id) in [(b"one.bin".as_slice(), 1), (b"two.bin".as_slice(), 2)] {
            writer
                .push(&Record {
                    depth: 1,
                    name: NativeName::unix(name.to_vec()),
                    kind: Kind::File,
                    size: 1024,
                    alloc: 1024,
                    mtime: 100,
                    file_id: FileId {
                        low: file_id,
                        high: 0,
                    },
                    ino: file_id,
                    ..Default::default()
                })
                .unwrap();
        }
        let (meta, _) = writer
            .commit_and_rebase(WalkReport::default(), None, "2026-01-01T00:00:01Z".into())
            .unwrap();
        (temp, settings, store, meta.id)
    }

    fn register(store: &Store, identity: &str, mount: &str, aliases: &[&str]) -> String {
        let (lock, _) = store.lock().unwrap();
        store
            .update_registry(&lock, |registry| {
                let mut sighting =
                    Sighting::portable(Identity::new(Strength::Uuid, identity), mount);
                sighting.aliases = aliases.iter().map(|alias| Alias::new(*alias)).collect();
                sighting.device = Some(DeviceFacts {
                    serial: Some(identity.into()),
                    ..Default::default()
                });
                Ok(registry.add(&sighting))
            })
            .unwrap()
    }

    fn file(name: &[u8], id: u64, vol: u16) -> Record {
        Record {
            depth: 1,
            name: NativeName::unix(name.to_vec()),
            kind: Kind::File,
            size: 1024,
            alloc: 1024,
            mtime: 100,
            file_id: FileId { low: id, high: 0 },
            ino: id,
            nlink: 1,
            vol,
            available: EntryFields::KIND
                .union(EntryFields::LOGICAL_SIZE)
                .union(EntryFields::MTIME)
                .union(EntryFields::LINK_COUNT)
                .union(EntryFields::FILE_ID),
            ..Default::default()
        }
    }

    fn commit_records(
        store: &Store,
        name: &str,
        disk: String,
        volumes: Vec<diskdrift_storage::meta::VolumeDescriptor>,
        records: Vec<Record>,
    ) -> u64 {
        let root = volumes[0].clone();
        let mut meta = SnapshotMeta {
            format_version: meta::META_FORMAT_VERSION,
            id: 0,
            name: name.into(),
            root: "/root".into(),
            root_native: Some(NativeRoot::posix(b"/root".to_vec())),
            disk: Some(disk),
            root_in_volume: None,
            root_in_volume_native: None,
            status: Status::InProgress,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: None,
            volume: VolumeIdentity {
                uuid: Some("disk".into()),
                fs_type: "apfs".into(),
                mount_point: "/".into(),
                ..Default::default()
            },
            volumes,
            options: ScanOptions::default(),
            space_before: None,
            space_after: None,
            storage: Default::default(),
            counts: None,
            error: None,
            diskdrift_version: "test".into(),
        };
        meta.volume.descriptor = Some(root);
        let (lock, _) = store.lock().unwrap();
        let mut writer = store.begin(lock, meta, None).unwrap();
        writer
            .push(&Record {
                depth: 0,
                name: NativeName::unix(b"/root".to_vec()),
                kind: Kind::Dir,
                ..Default::default()
            })
            .unwrap();
        for record in records {
            writer.push(&record).unwrap();
        }
        writer
            .commit_and_rebase(WalkReport::default(), None, "2026-01-01T00:00:01Z".into())
            .unwrap()
            .0
            .id
    }

    fn fixture_with_records(
        name: &str,
        volumes: Vec<diskdrift_storage::meta::VolumeDescriptor>,
        records: Vec<Record>,
        aliases: &[&str],
    ) -> (TestDir, Effective, Store, u64, String) {
        let temp = TestDir::new(name);
        let db = temp.path().join("store");
        let store = Store::create(&db).unwrap();
        let settings = resolve_with(
            &Overrides {
                db: Some(db),
                ..Default::default()
            },
            temp.path(),
            temp.path(),
        )
        .unwrap();
        let disk = register(&store, "disk", "/", aliases);
        let id = commit_records(&store, name, disk.clone(), volumes, records);
        (temp, settings, store, id, disk)
    }

    #[test]
    fn finds_size_groups_and_paths_round_trip() {
        let (_temp, settings, _store, id) = fixture("duplicates-discover-groups");
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert_eq!(found.groups.len(), 1);
        assert_eq!(found.groups[0].len, 2);
        let (first, _) = found
            .spill
            .read_member(found.slots[0].path_off(), &found.volumes)
            .unwrap();
        let (second, _) = found
            .spill
            .read_member(found.slots[1].path_off(), &found.volumes)
            .unwrap();
        assert_eq!(first, NativePath::unix(b"/root/one.bin".to_vec()));
        assert_eq!(second, NativePath::unix(b"/root/two.bin".to_vec()));
    }

    #[test]
    fn reports_each_duplicate_discovery_phase() {
        let (_temp, settings, _store, id) = fixture("duplicates-discover-phases");
        let phases = Mutex::new(Vec::new());

        discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|phase, _, _| phases.lock().unwrap().push(phase),
        )
        .unwrap();

        assert_eq!(
            *phases.into_inner().unwrap(),
            vec![
                Phase::Keys,
                Phase::Grouped,
                Phase::Targets,
                Phase::Evidence,
                Phase::Paths,
                Phase::Spill,
            ]
        );
    }

    #[test]
    fn new_snapshot_uses_metadata_v5() {
        let (_temp, _settings, store, id) = fixture("duplicates-discover-metadata-v5");
        assert_eq!(store.get(id).unwrap().format_version, 5);
    }

    #[test]
    fn min_size_filters() {
        let (_temp, settings, _store, id) = fixture("duplicates-discover-min-size");
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 1025,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert!(found.groups.is_empty());
    }

    #[test]
    fn path_outside_scanned_root_is_usage_error() {
        let (_temp, settings, _store, id) = fixture("duplicates-discover-outside");
        for path in ["/elsewhere", "/root/./one.bin", "/root/../elsewhere"] {
            let result = discover(
                &settings,
                &DiscoveryRequest {
                    snapshot: id.to_string(),
                    path: Some(path.into()),
                    min_size: 0,
                },
                &AtomicBool::new(false),
                &|_, _, _| {},
            );
            assert!(matches!(result, Err(AppError::Usage(_))), "{path}");
        }
    }

    #[test]
    fn cancel_before_paths_returns_cancelled() {
        let (_temp, settings, _store, id) = fixture("duplicates-discover-cancel");
        let cancel = AtomicBool::new(true);
        let result = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &cancel,
            &|_, _, _| {},
        );
        assert!(matches!(result, Err(AppError::Runtime(message)) if message == "cancelled"));
    }

    #[test]
    #[cfg(unix)]
    fn spill_is_not_visible_in_scratch_dir() {
        let (_temp, settings, store, id) = fixture("duplicates-discover-hidden-spill");
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert!(!found.slots.is_empty());
        assert!(
            store
                .scratch_dir()
                .unwrap()
                .read_dir()
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn native_scope_rejects_dot_and_parent_components() {
        for path in [
            NativePath::unix(b"/root/./file".to_vec()),
            NativePath::unix(b"/root/../file".to_vec()),
            NativePath::windows(r"C:\\root\\.\\file".encode_utf16().collect()),
            NativePath::windows(r"C:\\root\\..\\file".encode_utf16().collect()),
        ] {
            assert!(matches!(
                validate_scope_path(&path),
                Err(AppError::Usage(_))
            ));
        }
    }

    #[test]
    fn exact_blake3_uses_equal_logical_size_candidates() {
        assert!(matches!(
            ExactBlake3.candidate_strategy(),
            CandidateStrategy::EqualLogicalSize
        ));
    }

    #[test]
    #[cfg(unix)]
    fn scoped_hardlink_uses_in_scope_representative_only() {
        let root = unix_volume_descriptor("disk", "/");
        let mut outside = file(b"outside.bin", 7, 0);
        outside.nlink = 2;
        let mut inside = file(b"inside.bin", 7, 0);
        inside.nlink = 2;
        let other = file(b"other.bin", 8, 0);
        let in_dir = Record {
            depth: 1,
            name: NativeName::unix(b"in".to_vec()),
            kind: Kind::Dir,
            ..Default::default()
        };
        inside.depth = 2;
        let mut other = other;
        other.depth = 2;
        let (_temp, settings, _store, id, _) = fixture_with_records(
            "duplicates-discover-scoped-hardlink",
            vec![root],
            vec![in_dir, inside, other, outside],
            &[],
        );
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: Some("/root/in".into()),
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert_eq!(found.groups[0].len, 2);
        let paths: Vec<_> = found
            .slots
            .iter()
            .map(|slot| {
                found
                    .spill
                    .read_member(slot.path_off(), &found.volumes)
                    .unwrap()
                    .0
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                NativePath::unix(b"/root/in/inside.bin".to_vec()),
                NativePath::unix(b"/root/in/other.bin".to_vec())
            ]
        );
        assert!(found.aliases.is_empty());
        assert_eq!(found.outside_aliases, vec![(0, 1)]);
    }

    #[test]
    #[cfg(unix)]
    fn evidence_reuses_unchanged_subsequent_snapshot_and_invalidates_changed_mtime() {
        let root = unix_volume_descriptor("disk", "/");
        let records = vec![file(b"one.bin", 1, 0), file(b"two.bin", 2, 0)];
        let (_temp, settings, store, id, disk) =
            fixture_with_records("duplicates-discover-evidence", vec![root], records, &[]);
        let meta = store.get(id).unwrap();
        let binding = volume_bindings(&store, &meta)[0].clone().unwrap();
        let key = IdentityKey::from_record(&file(b"one.bin", 1, 0), &binding.key).unwrap();
        let (lock, _) = store.lock().unwrap();
        append(
            &lock,
            &store,
            &disk,
            &[EvidenceEntry::full(key, 101, [9; 32], false).unwrap()],
        )
        .unwrap();
        drop(lock);
        let unchanged_id = commit_records(
            &store,
            "duplicates-discover-evidence-unchanged",
            disk.clone(),
            vec![unix_volume_descriptor("disk", "/")],
            vec![file(b"one.bin", 1, 0), file(b"two.bin", 2, 0)],
        );
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: unchanged_id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        let evidence = found
            .spill
            .read_evidence(found.slots[0].evidence_off())
            .unwrap();
        assert_eq!(evidence.full, Some(([9; 32], 101)));

        let mut changed = file(b"one.bin", 1, 0);
        changed.mtime = 101;
        let changed_id = commit_records(
            &store,
            "duplicates-discover-evidence-changed",
            disk,
            vec![unix_volume_descriptor("disk", "/")],
            vec![changed, file(b"two.bin", 2, 0)],
        );
        let changed = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: changed_id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert_eq!(changed.slots[0].evidence_off(), 0);
    }

    #[test]
    fn secondary_volume_registry_alias_does_not_bind_to_snapshot_disk() {
        let root = unix_volume_descriptor("disk", "/");
        let mut data = unix_volume_descriptor("data", "/data");
        data.index = 1;
        let data_record = file(b"data.bin", 2, 1);
        let root_record = file(b"root.bin", 1, 0);
        let (_temp, settings, store, id, _disk) = fixture_with_records(
            "duplicates-discover-secondary-alias",
            vec![root, data],
            vec![data_record.clone(), root_record],
            &["/data"],
        );
        let meta = store.get(id).unwrap();
        let bindings = volume_bindings(&store, &meta);
        assert!(bindings[0].is_some());
        assert!(bindings[1].is_none());
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert!(found.slots.is_empty());
    }

    #[test]
    fn system_data_volumes_bind_by_persisted_device_serial() {
        let mut system = unix_volume_descriptor("disk", "/");
        system.device_serial = Some("disk".into());
        let mut data = unix_volume_descriptor("data", "/System/Volumes/Data");
        data.index = 1;
        data.device_serial = Some("disk".into());
        let (_temp, settings, store, id, _) = fixture_with_records(
            "duplicates-discover-system-data",
            vec![system, data],
            vec![file(b"data.bin", 2, 1), file(b"system.bin", 1, 0)],
            &[],
        );
        let meta = store.get(id).unwrap();
        assert!(volume_bindings(&store, &meta)[1].is_some());
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert_eq!(found.slots.len(), 2);
    }

    #[test]
    fn cross_disk_and_ambiguous_secondary_volumes_are_excluded() {
        let root = unix_volume_descriptor("disk", "/");
        let mut foreign = unix_volume_descriptor("foreign", "/foreign");
        foreign.index = 1;
        let (_temp, settings, store, id, _) = fixture_with_records(
            "duplicates-discover-excluded-volumes",
            vec![root, foreign],
            vec![
                file(b"foreign.bin", 3, 1),
                file(b"root-a.bin", 1, 0),
                file(b"root-b.bin", 2, 0),
            ],
            &["/ambiguous"],
        );
        register(&store, "foreign", "/foreign", &[]);
        register(&store, "clone-a", "/ambiguous", &[]);
        register(&store, "clone-b", "/ambiguous", &[]);
        let mut ambiguous = unix_volume_descriptor("ambiguous", "/ambiguous");
        ambiguous.index = 1;
        let ambiguous_id = commit_records(
            &store,
            "duplicates-discover-ambiguous",
            store.get(id).unwrap().disk.unwrap(),
            vec![unix_volume_descriptor("disk", "/"), ambiguous],
            vec![
                file(b"ambiguous.bin", 3, 1),
                file(b"root-a.bin", 1, 0),
                file(b"root-b.bin", 2, 0),
            ],
        );
        for snapshot in [id, ambiguous_id] {
            let found = discover(
                &settings,
                &DiscoveryRequest {
                    snapshot: snapshot.to_string(),
                    path: None,
                    min_size: 0,
                },
                &AtomicBool::new(false),
                &|_, _, _| {},
            )
            .unwrap();
            assert_eq!(found.slots.len(), 2);
        }
    }

    #[test]
    fn unsupported_records_have_no_key() {
        let mut unsupported = file(b"one.bin", 1, 0);
        unsupported.file_id_scheme = FileIdScheme::Unavailable;
        unsupported.available.0 &= !EntryFields::FILE_ID.0;
        let (_temp, settings, _store, id, _) = fixture_with_records(
            "duplicates-discover-unsupported",
            vec![unix_volume_descriptor("disk", "/")],
            vec![unsupported, file(b"two.bin", 2, 0)],
            &[],
        );
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert_eq!(found.slots[0].state(), FileState::UnsupportedEvidence);
    }

    #[test]
    fn interleaved_group_ordinals_fill_group_ordered_slots() {
        let mut records = vec![
            file(b"a.bin", 1, 0),
            file(b"b.bin", 2, 0),
            file(b"c.bin", 3, 0),
            file(b"d.bin", 4, 0),
            file(b"e.bin", 5, 0),
        ];
        records[0].size = 10;
        records[1].size = 20;
        records[2].size = 10;
        records[3].size = 20;
        records[4].size = 10;
        let (_temp, settings, _store, id, _) = fixture_with_records(
            "duplicates-discover-interleaved",
            vec![unix_volume_descriptor("disk", "/")],
            records,
            &[],
        );
        let found = discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        let names: Vec<_> = found
            .slots
            .iter()
            .map(|slot| {
                found
                    .spill
                    .read_member(slot.path_off(), &found.volumes)
                    .unwrap()
                    .0
            })
            .collect();
        assert_eq!(
            names,
            vec![
                NativePath::unix(b"/root/b.bin".to_vec()),
                NativePath::unix(b"/root/d.bin".to_vec()),
                NativePath::unix(b"/root/a.bin".to_vec()),
                NativePath::unix(b"/root/c.bin".to_vec()),
                NativePath::unix(b"/root/e.bin".to_vec())
            ]
        );
    }
}
