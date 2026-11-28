//! Task 8 duplicate-discovery and DDH1 cost measurements.
//!
//! Every mode writes JSONL to stdout. Synthetic artifacts are confined to
//! `target/bench-work/duplicates`.
use diskdrift_app::config::{Overrides, resolve_with};
use diskdrift_app::duplicates::discover::{DiscoveryRequest, Phase, discover};
use diskdrift_core::duplicates::comparator::{
    Comparator, EvidenceAccess, EvidenceAccessError, ExactBlake3, FileState, GroupStats,
    MemberView, NextStage,
};
use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
use diskdrift_core::duplicates::sample::{SampleHasher, sample_ranges};
use diskdrift_core::native::{NativeName, NativePath, NativeRoot};
use diskdrift_core::record::{
    EntryFields, FileId, FileIdScheme, FileIdScope, Kind, Record, TimestampResolution,
};
use diskdrift_core::walk::WalkReport;
use diskdrift_storage::disks::{Identity, Sighting, Strength};
use diskdrift_storage::evidence::{
    EvidenceEntry, EvidenceWriterSession, compact as compact_log, encode_block, encode_header,
};
use diskdrift_storage::{ScanOptions, SnapshotMeta, Status, Store, VolumeIdentity, meta};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const WORK: &str = "target/bench-work/duplicates";

#[cfg(unix)]
fn rss_mb() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru.ru_maxrss as f64 / 1e6
}
#[cfg(not(unix))]
fn rss_mb() -> f64 {
    0.0
}

#[cfg(unix)]
fn allocated_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).map_or(0, |m| m.blocks() * 512)
}
#[cfg(not(unix))]
fn allocated_bytes(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

fn ms<T>(f: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    (f(), start.elapsed().as_secs_f64() * 1000.0)
}

fn work(name: &str) -> PathBuf {
    Path::new(WORK).join(name)
}

fn register(store: &Store, disk: &str) -> String {
    let (lock, _) = store.lock().unwrap();
    store
        .update_registry(&lock, |registry| {
            Ok(registry.add(&Sighting::portable(
                Identity::new(Strength::Uuid, disk),
                "/bench",
            )))
        })
        .unwrap()
}

fn descriptor() -> meta::VolumeDescriptor {
    let mut d = meta::VolumeDescriptor::new(
        0,
        "macos",
        FileIdScheme::PosixInode64,
        FileIdScope::Volume,
        meta::AllocationSemantics::FilesystemReported,
        TimestampResolution::Seconds,
        meta::Provenance::Observed("benchmark".into()),
    );
    d.identity = NativePath::unix(b"duplicates-bench-volume".to_vec());
    d.identity_strength = "uuid".into();
    d.mount_key = NativePath::unix(b"/bench".to_vec());
    d
}

fn snapshot_meta(disk: &str) -> SnapshotMeta {
    let d = descriptor();
    SnapshotMeta {
        format_version: meta::META_FORMAT_VERSION,
        id: 0,
        name: "duplicates".into(),
        root: "/bench".into(),
        root_native: Some(NativeRoot::posix(b"/bench".to_vec())),
        disk: Some(disk.into()),
        root_in_volume: Some("/".into()),
        root_in_volume_native: Some(NativePath::unix(b"/".to_vec())),
        status: Status::InProgress,
        started_at: "2026-11-16T00:00:00Z".into(),
        finished_at: None,
        volume: VolumeIdentity {
            uuid: Some(disk.into()),
            fs_type: "apfs".into(),
            mount_point: "/bench".into(),
            descriptor: Some(d.clone()),
            ..Default::default()
        },
        volumes: meta::complete_volume_table(&d),
        options: ScanOptions::default(),
        space_before: None,
        space_after: None,
        storage: Default::default(),
        counts: None,
        error: None,
        diskdrift_version: "bench".into(),
    }
}

fn build_snapshot(n: u64, one_group: bool) -> (PathBuf, u64) {
    let dir = work(if one_group {
        "discover-one-group"
    } else {
        "discover"
    });
    let _ = fs::remove_dir_all(&dir);
    let store = Store::create(&dir).unwrap();
    let disk = register(&store, "duplicates-bench");
    let (lock, _) = store.lock().unwrap();
    let mut writer = store.begin(lock, snapshot_meta(&disk), None).unwrap();
    writer
        .push(&Record {
            depth: 0,
            name: NativeName::unix(b"/bench".to_vec()),
            kind: Kind::Dir,
            ..Default::default()
        })
        .unwrap();
    for id in 0..n {
        let shared = one_group || id % 10 < 7;
        writer
            .push(&Record {
                depth: 1,
                name: NativeName::unix(format!("f{id:010}.bin").into_bytes()),
                kind: Kind::File,
                size: if shared { 1_048_576 } else { 1_048_576 + id },
                alloc: 1_048_576,
                mtime: 1_700_000_000,
                file_id: FileId {
                    low: id + 1,
                    high: 0,
                },
                ino: id + 1,
                nlink: 1,
                vol: 0,
                file_id_scheme: FileIdScheme::PosixInode64,
                file_id_scope: FileIdScope::Volume,
                available: EntryFields::KIND
                    .union(EntryFields::LOGICAL_SIZE)
                    .union(EntryFields::MTIME)
                    .union(EntryFields::FILE_ID)
                    .union(EntryFields::LINK_COUNT),
                ..Default::default()
            })
            .unwrap();
    }
    let (meta, _) = writer
        .commit_and_rebase(WalkReport::default(), None, "2026-11-16T00:00:01Z".into())
        .unwrap();
    (dir, meta.id)
}

fn discover_cost(n: u64, one_group: bool) -> serde_json::Value {
    let ((dir, id), build_ms) = ms(|| build_snapshot(n, one_group));
    let dir = fs::canonicalize(dir).unwrap();
    let settings = resolve_with(
        &Overrides {
            db: Some(dir),
            ..Default::default()
        },
        Path::new(WORK),
        Path::new(WORK),
    )
    .unwrap();
    let phase_boundaries = Mutex::new(Vec::new());
    let start = Instant::now();
    let (found, total) = ms(|| {
        discover(
            &settings,
            &DiscoveryRequest {
                snapshot: id.to_string(),
                path: None,
                min_size: 0,
            },
            &AtomicBool::new(false),
            &|phase, _, _| {
                phase_boundaries
                    .lock()
                    .unwrap()
                    .push((phase, start.elapsed().as_secs_f64() * 1000.0));
            },
        )
        .unwrap()
    });
    let phase_boundaries = phase_boundaries.into_inner().unwrap();
    let boundary = |phase| {
        phase_boundaries
            .iter()
            .find_map(|(found, elapsed)| (*found == phase).then_some(*elapsed))
            .unwrap_or(total)
    };
    let keys_ms = boundary(Phase::Keys);
    let grouped_ms = boundary(Phase::Grouped) - keys_ms;
    let targets_ms = boundary(Phase::Targets) - boundary(Phase::Grouped);
    let evidence_ms = boundary(Phase::Evidence) - boundary(Phase::Targets);
    let paths_ms = boundary(Phase::Paths) - boundary(Phase::Evidence);
    let spill_ms = boundary(Phase::Spill) - boundary(Phase::Paths);
    serde_json::json!({"mode": if one_group {"discover-one-group"} else {"discover"}, "n": n,
        "ms_total": total, "ms_keys": keys_ms, "ms_grouped": grouped_ms, "ms_targets": targets_ms,
        "ms_evidence": evidence_ms, "ms_paths": paths_ms, "ms_spill": spill_ms, "fixture_ms": build_ms,
        "peak_rss": rss_mb(), "members": found.slots.len(), "groups": found.groups.len()})
}

fn key(id: u64) -> IdentityKey {
    IdentityKey {
        volume: VolumeKey::from_descriptor(
            "bench",
            "uuid",
            &NativePath::unix(b"duplicates-bench-volume".to_vec()),
        )
        .unwrap(),
        scheme: FileIdScheme::PosixInode64,
        scope: FileIdScope::Volume,
        file_id: FileId {
            low: id + 1,
            high: 0,
        },
        size: 1_048_576 - id % 1024,
        mtime: 1_700_000_000 - id as i64,
        mtime_nanos: 0,
        precision: TimestampResolution::Seconds,
        btime: None,
    }
}

fn cadence_log(path: &Path, disk: &str, n: u64, full: bool, alternating: bool) -> (u64, u64, u64) {
    let file = File::create(path).unwrap();
    let mut writer = BufWriter::new(file);
    writer.write_all(&encode_header(disk)).unwrap();
    let mut id = 0;
    let mut single = true;
    let mut frames = 0u64;
    while id < n {
        let count = (if alternating && single { 1 } else { 64 }).min(n - id);
        let entries = (id..id + count)
            .map(|id| {
                let mut identity = key(id);
                identity.size = 10_000_000_000u64.saturating_sub(id);
                if full {
                    let mut digest = [0; 32];
                    for offset in [0, 8, 16, 24] {
                        digest[offset..offset + 8].copy_from_slice(&id.to_le_bytes());
                    }
                    EvidenceEntry::full(identity, 1_700_000_000, digest, false).unwrap()
                } else {
                    let mut digest = [0; 16];
                    digest[..8].copy_from_slice(&id.to_le_bytes());
                    digest[8..].copy_from_slice(&id.rotate_left(17).to_le_bytes());
                    EvidenceEntry::sample(identity, 1_700_000_000, digest, false).unwrap()
                }
            })
            .collect::<Vec<_>>();
        writer.write_all(&encode_block(&entries).unwrap()).unwrap();
        id += count;
        frames += 1;
        single = !single;
    }
    let file = writer.into_inner().unwrap();
    file.sync_all().unwrap();
    (
        allocated_bytes(path),
        file.metadata().unwrap().len(),
        frames,
    )
}

fn log_cost(n: u64, compact: bool) -> serde_json::Value {
    let dir = work(if compact { "log-compact" } else { "log" });
    let _ = fs::remove_dir_all(&dir);
    let store = Store::create(&dir).unwrap();
    let disk = register(&store, "duplicates-bench");
    let (entries, build_ms) = ms(|| {
        (0..n)
            .flat_map(|id| {
                [
                    EvidenceEntry::full(
                        key(id),
                        1_700_000_000,
                        blake3::hash(&id.to_le_bytes()).into(),
                        false,
                    )
                    .unwrap(),
                    EvidenceEntry::sample(key(id), 1_700_000_000, [id as u8; 16], false).unwrap(),
                ]
            })
            .collect::<Vec<_>>()
    });
    let (_, append_ms) = ms(|| {
        let mut session = EvidenceWriterSession::begin(&store, &disk).unwrap();
        session.publish(&entries).unwrap();
    });
    let path = store.evidence_dir().join(format!("{disk}.ddh"));
    let logical = fs::metadata(&path).unwrap().len();
    let allocated = allocated_bytes(&path);
    let (index, index_ms) = ms(|| store.evidence_log(&disk).unwrap().build_index().unwrap());
    let requests = (0..n)
        .map(|id| {
            (
                usize::try_from(id).unwrap(),
                key(id),
                diskdrift_core::duplicates::comparator::EvidenceKind::Full1,
            )
        })
        .collect::<Vec<_>>();
    let (_, join_ms) = ms(|| index.lookup_many(&requests).unwrap());
    if compact {
        let (stats, total_ms) = ms(|| {
            let (lock, _) = store.lock().unwrap();
            compact_log(&lock, &store, &disk, |identity| {
                identity.file_id.low % 2 == 1
            })
            .unwrap()
        });
        return serde_json::json!({"mode":"log-compact", "entries": n * 2,
            "read_ms": stats.read_ms, "match_ms": null, "rewrite_ms": stats.rewrite_ms,
            "total_ms": total_ms, "retained_entries": stats.retained_entries,
            "dropped_entries": stats.dropped_entries, "status":"completed"});
    }
    let full_cadence = dir.join("cadence-full.ddh");
    let sample_cadence = dir.join("cadence-sample.ddh");
    let ((full_allocated, full_logical, full_frames), cadence_full_ms) =
        ms(|| cadence_log(&full_cadence, &disk, n, true, true));
    let ((sample_allocated, sample_logical, sample_frames), cadence_sample_ms) =
        ms(|| cadence_log(&sample_cadence, &disk, n, false, true));
    let (_, dense_full_logical, dense_full_frames) =
        cadence_log(&dir.join("dense-full.ddh"), &disk, n, true, false);
    let (_, dense_sample_logical, dense_sample_frames) =
        cadence_log(&dir.join("dense-sample.ddh"), &disk, n, false, false);
    let full_extra_frame_bytes =
        (full_logical - dense_full_logical) as f64 / (full_frames - dense_full_frames) as f64;
    let sample_extra_frame_bytes = (sample_logical - dense_sample_logical) as f64
        / (sample_frames - dense_sample_frames) as f64;
    serde_json::json!({"mode":"log", "entries": n * 2, "logical_bytes": logical,
        "allocated_bytes": allocated,
        "allocated_bytes_per_full": full_allocated as f64 / n as f64,
        "allocated_bytes_per_sample": sample_allocated as f64 / n as f64,
        "cadence_full_frames": full_frames, "cadence_sample_frames": sample_frames,
        "cadence_full_ms": cadence_full_ms, "cadence_sample_ms": cadence_sample_ms,
        "full_extra_bytes_per_additional_frame": full_extra_frame_bytes,
        "sample_extra_bytes_per_additional_frame": sample_extra_frame_bytes,
        "frame_overhead_method": "alternating 1/64-entry logical bytes minus dense 64-entry logical bytes, divided by additional frames",
        "append_amplification": allocated as f64 / logical as f64,
        "build_ms": build_ms, "append_ms": append_ms, "index_ms": index_ms, "join_3m_ms": join_ms,
        "publication":"size-descending synthetic entries; alternating 1/64-entry cadence files"})
}

fn sample_file(path: &Path, size: u64) -> std::io::Result<[u8; 16]> {
    let mut file = File::open(path)?;
    let mut h = SampleHasher::new(size);
    let mut buf = vec![0; 64 * 1024];
    for range in sample_ranges(size).unwrap() {
        file.seek(SeekFrom::Start(range.start))?;
        file.read_exact(&mut buf)?;
        h.update(range.start, &buf);
    }
    Ok(h.finish())
}

fn collect_files(dir: &Path, out: &mut HashMap<u64, Vec<PathBuf>>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                collect_files(&path, out);
            } else if meta.is_file() && meta.len() > 256 * 1024 {
                out.entry(meta.len()).or_default().push(path);
            }
        }
    }
}

fn sample_cost(dir: &Path) -> serde_json::Value {
    let mut by_size = HashMap::new();
    collect_files(dir, &mut by_size);
    let mut eligible = 0u64;
    let mut eliminated = 0u64;
    let mut bytes = 0u64;
    for (size, files) in by_size {
        if files.len() < 2 {
            continue;
        }
        eligible += files.len() as u64;
        let mut seen = HashMap::new();
        for file in files {
            if let Ok(digest) = sample_file(&file, size) {
                bytes += 3 * 64 * 1024;
                *seen.entry(digest).or_insert(0u64) += 1;
            }
        }
        eliminated += seen.values().filter(|count| **count == 1).sum::<u64>();
    }
    serde_json::json!({"mode":"sample", "directory":dir, "eligible_files":eligible, "sample_bytes_read":bytes,
        "full_bytes_read":null, "eliminated":eliminated, "elimination_rate": if eligible == 0 {0.0} else {eliminated as f64 / eligible as f64}})
}

fn hash_cost(path: &Path) -> serde_json::Value {
    if !path.exists() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = File::create(path).unwrap();
        let block = vec![0x5a; 1024 * 1024];
        for _ in 0..1024 {
            f.write_all(&block).unwrap();
        }
    }
    let len = fs::metadata(path).unwrap().len();
    let (_, elapsed) = ms(|| {
        let mut f = File::open(path).unwrap();
        let mut h = blake3::Hasher::new();
        let mut b = vec![0; 1024 * 1024];
        loop {
            let n = f.read(&mut b).unwrap();
            if n == 0 {
                break;
            }
            h.update(&b[..n]);
        }
        h.finalize()
    });
    serde_json::json!({"mode":"hash", "file":path, "bytes":len, "ms":elapsed, "mib_per_sec": len as f64 / 1_048_576.0 / (elapsed / 1000.0)})
}

struct Samples(Vec<[u8; 16]>);
impl EvidenceAccess for Samples {
    fn member(&self, _: usize) -> MemberView {
        MemberView {
            state: FileState::Unverified,
            sample: Some(1),
            full: None,
        }
    }
    fn sample_digest(&self, i: usize) -> Result<Option<[u8; 16]>, EvidenceAccessError> {
        Ok(Some(self.0[i]))
    }
    fn full_digest(&self, _: usize) -> Result<Option<[u8; 32]>, EvidenceAccessError> {
        Ok(None)
    }
}
fn relation_cost(n: usize) -> serde_json::Value {
    let mut digests = Vec::with_capacity(n);
    for i in 0..n {
        let mut d = [0; 16];
        d[8..].copy_from_slice(&(i as u64).to_le_bytes());
        digests.push(d);
    }
    let access = Samples(digests);
    let (stats, elapsed) = ms(|| {
        let mut stats = GroupStats::build(1_000_000, 0..n);
        stats.finish_samples(&access).unwrap();
        stats
    });
    let collision_is_match = matches!(
        ExactBlake3.next_stage(1_000_000, 0, &access, &stats),
        NextStage::Read(diskdrift_core::duplicates::comparator::EvidenceKind::Full1)
    );
    serde_json::json!({"mode":"sample-relation", "members":n, "ms":elapsed, "peak_rss":rss_mb(), "correct": !collision_is_match, "prefix_collision_matched":collision_is_match})
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let out = match args.get(1).map(String::as_str) {
        Some("discover") => discover_cost(args[2].parse().unwrap(), false),
        Some("discover-one-group") => discover_cost(args[2].parse().unwrap(), true),
        Some("log") => log_cost(args[2].parse().unwrap(), false),
        Some("log-compact") => log_cost(args[2].parse().unwrap(), true),
        Some("sample") => sample_cost(Path::new(&args[2])),
        Some("hash") => hash_cost(Path::new(&args[2])),
        Some("sample-relation") => relation_cost(args[2].parse().unwrap()),
        Some("paused-scan") => {
            let (stop, wait) = std::sync::mpsc::channel::<()>();
            let paused = std::thread::spawn(move || {
                let _ = wait.recv();
            });
            let mut value = discover_cost(args[2].parse().unwrap(), false);
            if let Some(object) = value.as_object_mut() {
                object.insert("mode".into(), "paused-scan".into());
            }
            let _ = stop.send(());
            let _ = paused.join();
            value
        }
        _ => panic!(
            "usage: duplicates_cost <discover|discover-one-group|log|log-compact|sample|hash|sample-relation|paused-scan> <argument>"
        ),
    };
    println!("{out}");
}
