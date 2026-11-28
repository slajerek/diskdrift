use diskdrift_app::core::native::NativePath;
use diskdrift_app::core::native::{NativeName, NativeRoot};
use diskdrift_app::core::record::Kind;
use diskdrift_app::core::record::{EntryFields, FileId, FileIdScheme, Record, TimestampResolution};
use diskdrift_app::core::testutil::TestDir;
use diskdrift_app::core::walk::WalkReport;
use diskdrift_app::disks::sighting_of;
use diskdrift_app::path_actions::{
    ActionContext, EntryLocator, Mounts, Outcome, Refusal, check, copy, launch, lookup, reveal,
    verify,
};
use diskdrift_app::platform::desktop::{Desktop, DesktopError, RevealKind};
use diskdrift_app::platform::{DeviceInfo, DiskInfo};
use diskdrift_app::storage::meta::{
    AllocationSemantics, FileIdScope, Provenance, ScanOptions, Status, StorageInfo,
    VolumeDescriptor, complete_volume_table,
};
use diskdrift_app::storage::{SnapshotMeta, Store, VolumeIdentity};
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
struct FakeDesktop {
    copies: Mutex<Vec<String>>,
    reveals: Mutex<Vec<(PathBuf, RevealKind)>>,
    copy_result: Mutex<FakeResult>,
    reveal_result: Mutex<FakeResult>,
}

#[derive(Default, Clone)]
struct FakeMounts(Vec<DiskInfo>);

impl Mounts for FakeMounts {
    fn mounted(&self) -> io::Result<Vec<DiskInfo>> {
        Ok(self.0.clone())
    }
}

#[derive(Default)]
enum FakeResult {
    #[default]
    Ok,
    Unsupported,
    Unavailable(String),
    Launch(String),
}

impl FakeResult {
    fn result(&self) -> Result<(), DesktopError> {
        match self {
            Self::Ok => Ok(()),
            Self::Unsupported => Err(DesktopError::Unsupported),
            Self::Unavailable(message) => Err(DesktopError::Unavailable(message.clone())),
            Self::Launch(message) => Err(DesktopError::Launch(message.clone())),
        }
    }
}

impl Desktop for FakeDesktop {
    fn copy_text(&self, text: &str) -> Result<(), DesktopError> {
        self.copies.lock().unwrap().push(text.into());
        self.copy_result.lock().unwrap().result()
    }

    fn reveal(&self, path: &Path, kind: RevealKind) -> Result<(), DesktopError> {
        self.reveals.lock().unwrap().push((path.into(), kind));
        self.reveal_result.lock().unwrap().result()
    }
}

fn locator(path: NativePath) -> EntryLocator {
    EntryLocator {
        snapshot: 42,
        path,
        kind: Kind::File,
    }
}

#[cfg(unix)]
struct RevealFixture {
    _temp: TestDir,
    store: Store,
    locator: EntryLocator,
    mounts: FakeMounts,
    target: PathBuf,
    parent: PathBuf,
}

#[cfg(unix)]
fn native_path(path: &Path) -> NativePath {
    NativePath::unix(path.as_os_str().as_bytes().to_vec())
}

#[cfg(unix)]
fn record(depth: u16, name: NativeName, kind: Kind, path: &Path) -> Record {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    Record {
        depth,
        name,
        kind,
        file_id: FileId {
            low: metadata.ino(),
            high: 0,
        },
        ino: metadata.ino(),
        available: EntryFields::KIND.union(EntryFields::FILE_ID),
        ..Default::default()
    }
}

#[cfg(unix)]
fn reveal_fixture(
    name: &str,
    adjust: impl FnOnce(&mut SnapshotMeta, &mut Vec<Record>),
) -> RevealFixture {
    let temp = TestDir::new(name);
    let current_mount = temp.dir("mounted");
    let root = temp.dir("mounted/scan");
    let parent = temp.dir("mounted/scan/parent");
    let target = temp.file("mounted/scan/parent/item", 1);
    let old_mount = temp.path().join("old-mount");
    let old_root = old_mount.join("scan");
    let old_target = old_root.join("parent/item");
    let info = DiskInfo {
        mount_point: current_mount.clone(),
        fs_type: "apfs".into(),
        volume_name: Some("Archive".into()),
        volume_uuid: Some("VOLUME-1".into()),
        device: DeviceInfo {
            serial: Some("ORIGINAL".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let store = Store::create(&temp.path().join("store")).unwrap();
    let (lock, _) = store.lock().unwrap();
    let disk = store
        .update_registry(&lock, |registry| {
            Ok(registry.record(&sighting_of(&info, "then")))
        })
        .unwrap();
    let mut descriptor = VolumeDescriptor::new(
        0,
        std::env::consts::OS,
        FileIdScheme::PosixInode64,
        FileIdScope::Volume,
        AllocationSemantics::FilesystemReported,
        TimestampResolution::Seconds,
        Provenance::Observed("test".into()),
    );
    descriptor.identity = NativePath::unix(b"VOLUME-1".to_vec());
    descriptor.identity_strength = "uuid".into();
    descriptor.mount_key = native_path(&old_mount);
    let mut meta = SnapshotMeta {
        format_version: 3,
        id: 0,
        name: "snapshot".into(),
        root: old_root.to_string_lossy().into_owned(),
        root_native: Some(NativeRoot::posix(old_root.as_os_str().as_bytes().to_vec())),
        disk: Some(disk.clone()),
        root_in_volume: Some("/scan".into()),
        root_in_volume_native: Some(NativePath::unix(b"/scan".to_vec())),
        status: Status::InProgress,
        started_at: "2026-11-07T12:00:00Z".into(),
        finished_at: None,
        volume: VolumeIdentity {
            uuid: Some("VOLUME-1".into()),
            name: Some("Archive".into()),
            fs_type: "apfs".into(),
            mount_point: old_mount.to_string_lossy().into_owned(),
            volume_group: false,
            descriptor: Some(descriptor.clone()),
        },
        volumes: complete_volume_table(&descriptor),
        options: ScanOptions::default(),
        space_before: None,
        space_after: None,
        storage: StorageInfo::default(),
        counts: None,
        error: None,
        diskdrift_version: "test".into(),
    };
    let mut records = vec![
        record(
            0,
            NativeName::unix(old_root.as_os_str().as_bytes().to_vec()),
            Kind::Dir,
            &root,
        ),
        record(1, NativeName::unix(b"parent".to_vec()), Kind::Dir, &parent),
        record(2, NativeName::unix(b"item".to_vec()), Kind::File, &target),
    ];
    adjust(&mut meta, &mut records);
    let mut writer = store.begin(lock, meta, None).unwrap();
    for record in &records {
        writer.push(record).unwrap();
    }
    let snapshot = writer
        .commit(
            WalkReport {
                entries: records.len() as u64,
                ..Default::default()
            },
            None,
            "2026-11-07T12:01:00Z".into(),
        )
        .unwrap();
    RevealFixture {
        _temp: temp,
        store,
        locator: EntryLocator {
            snapshot: snapshot.id,
            path: native_path(&old_target),
            kind: Kind::File,
        },
        mounts: FakeMounts(vec![info]),
        target,
        parent,
    }
}

#[test]
fn copies_recorded_non_ascii_unix_path_as_exact_unicode_text() {
    let desktop = FakeDesktop::default();
    let locator = locator(NativePath::unix("/Users/żółw".as_bytes().to_vec()));

    let outcome = copy(&locator, true, &ActionContext::default(), &desktop).unwrap();

    assert_eq!(
        outcome,
        Outcome::Copied {
            path: "/Users/żółw".into(),
            disconnected: false,
        }
    );
    assert_eq!(*desktop.copies.lock().unwrap(), ["/Users/żółw"]);
}

#[test]
fn disconnected_copy_message_explains_the_path_may_now_be_another_disk() {
    let desktop = FakeDesktop::default();
    let locator = locator(NativePath::unix(b"/Volumes/ARCHIVE/report.txt".to_vec()));

    let outcome = copy(&locator, false, &ActionContext::default(), &desktop).unwrap();

    assert_eq!(
        outcome.message(),
        "Copied /Volumes/ARCHIVE/report.txt (where it was on the disk, which is not connected; the same path may now be another disk)"
    );
}

#[test]
fn ssh_copy_returns_osc52_without_calling_the_desktop() {
    let desktop = FakeDesktop::default();
    let locator = locator(NativePath::unix("/Users/żółw".as_bytes().to_vec()));
    let context = ActionContext {
        ssh: true,
        ..Default::default()
    };

    let outcome = copy(&locator, true, &context, &desktop).unwrap();

    assert_eq!(
        outcome,
        Outcome::CopyToTerminal {
            path: "/Users/żółw".into(),
            sequence: "\x1b]52;c;L1VzZXJzL8W8w7PFgnc=\x07".into(),
        }
    );
    assert!(desktop.copies.lock().unwrap().is_empty());
}

#[test]
fn refuses_invalid_utf8_unix_paths() {
    let desktop = FakeDesktop::default();
    let locator = locator(NativePath::unix(b"/tmp/invalid-\xff".to_vec()));

    let error = copy(&locator, true, &ActionContext::default(), &desktop).unwrap_err();

    assert_eq!(error, Refusal::NotText);
    assert!(desktop.copies.lock().unwrap().is_empty());
}

#[test]
fn reports_clipboard_unavailability() {
    let desktop = FakeDesktop::default();
    *desktop.copy_result.lock().unwrap() = FakeResult::Unavailable("pbcopy missing".into());
    let locator = locator(NativePath::unix(b"/tmp/report.txt".to_vec()));

    let error = copy(&locator, true, &ActionContext::default(), &desktop).unwrap_err();

    assert_eq!(error, Refusal::Clipboard("pbcopy missing".into()));
}

#[test]
fn reports_clipboard_launch_failure() {
    let desktop = FakeDesktop::default();
    *desktop.copy_result.lock().unwrap() = FakeResult::Launch("pbcopy failed".into());
    let locator = locator(NativePath::unix(b"/tmp/report.txt".to_vec()));

    let error = copy(&locator, true, &ActionContext::default(), &desktop).unwrap_err();

    assert_eq!(error, Refusal::Clipboard("pbcopy failed".into()));
}

#[test]
fn reports_unsupported_desktop_copying() {
    let desktop = FakeDesktop::default();
    *desktop.copy_result.lock().unwrap() = FakeResult::Unsupported;
    let locator = locator(NativePath::unix(b"/tmp/report.txt".to_vec()));

    let error = copy(&locator, true, &ActionContext::default(), &desktop).unwrap_err();

    assert_eq!(error, Refusal::Unsupported);
}

#[test]
fn reveal_refuses_ssh_before_loading_the_snapshot() {
    let temp = TestDir::new("path-actions-ssh");
    let store = Store::create(&temp.path().join("store")).unwrap();
    let desktop = FakeDesktop::default();
    let context = ActionContext {
        ssh: true,
        ..Default::default()
    };

    let error = reveal(
        &store,
        &locator(NativePath::unix(b"/not-in-a-snapshot".to_vec())),
        &context,
        &FakeMounts::default(),
        &desktop,
    )
    .unwrap_err();

    assert_eq!(error, Refusal::Ssh);
    assert!(desktop.reveals.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn reveal_looks_up_the_record_and_rebases_it_to_the_connected_mount() {
    let fixture = reveal_fixture("path-actions-rebase", |_, _| {});
    let desktop = FakeDesktop::default();

    let outcome = reveal(
        &fixture.store,
        &fixture.locator,
        &ActionContext::default(),
        &fixture.mounts,
        &desktop,
    )
    .unwrap();

    assert_eq!(
        outcome,
        Outcome::Revealed {
            path: fixture.target.to_string_lossy().into_owned()
        }
    );
    assert_eq!(
        *desktop.reveals.lock().unwrap(),
        [(fixture.target.clone(), RevealKind::File)]
    );
}

#[cfg(unix)]
#[test]
fn reveal_rebases_a_volume_group_data_path_through_its_firmlink_view() {
    let fixture = reveal_fixture("path-actions-firmlink", |meta, _| {
        meta.volume.volume_group = true;
        meta.root_in_volume = Some("/System/Volumes/Data/scan".into());
        meta.root_in_volume_native = Some(NativePath::unix(b"/System/Volumes/Data/scan".to_vec()));
    });
    let desktop = FakeDesktop::default();

    let outcome = reveal(
        &fixture.store,
        &fixture.locator,
        &ActionContext::default(),
        &fixture.mounts,
        &desktop,
    )
    .unwrap();

    assert_eq!(
        outcome,
        Outcome::Revealed {
            path: fixture.target.to_string_lossy().into_owned()
        }
    );
}

#[cfg(unix)]
#[test]
fn reveal_refuses_unconnected_held_or_doubtful_disks() {
    let disconnected = reveal_fixture("path-actions-disconnected", |_, _| {});
    let held = reveal_fixture("path-actions-held", |_, _| {});
    let mut doubtful = reveal_fixture("path-actions-clone", |_, _| {});
    doubtful.mounts.0[0].device.serial = Some("CLONE".into());
    let desktop = FakeDesktop::default();

    assert!(matches!(
        reveal(
            &disconnected.store,
            &disconnected.locator,
            &ActionContext::default(),
            &FakeMounts::default(),
            &desktop,
        ),
        Err(Refusal::NotConnected { .. })
    ));
    assert!(matches!(
        reveal(
            &held.store,
            &held.locator,
            &ActionContext {
                careful_held: vec!["VOLUME-1".into()],
                ..Default::default()
            },
            &held.mounts,
            &desktop,
        ),
        Err(Refusal::CarefulHeld { .. })
    ));
    assert!(matches!(
        reveal(
            &doubtful.store,
            &doubtful.locator,
            &ActionContext::default(),
            &doubtful.mounts,
            &desktop,
        ),
        Err(Refusal::Doubtful { .. })
    ));
    assert!(desktop.reveals.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn reveal_refuses_missing_snapshot_records_and_paths_outside_the_root() {
    let fixture = reveal_fixture("path-actions-lookup", |_, _| {});
    let desktop = FakeDesktop::default();
    let saved_target = diskdrift_app::platform::path_from_native(&fixture.locator.path).unwrap();
    let saved_root = saved_target.parent().unwrap().parent().unwrap();
    let absent = EntryLocator {
        path: native_path(&saved_target.parent().unwrap().join("absent")),
        ..fixture.locator.clone()
    };
    let outside = EntryLocator {
        path: native_path(&saved_root.parent().unwrap().join("elsewhere")),
        ..fixture.locator.clone()
    };

    assert_eq!(
        reveal(
            &fixture.store,
            &absent,
            &ActionContext::default(),
            &fixture.mounts,
            &desktop,
        ),
        Err(Refusal::NotRevealable)
    );
    assert_eq!(
        reveal(
            &fixture.store,
            &outside,
            &ActionContext::default(),
            &fixture.mounts,
            &desktop,
        ),
        Err(Refusal::OutsideRoot)
    );
}

#[cfg(unix)]
#[test]
fn reveal_lstats_without_following_links_and_requires_stable_ids() {
    let linked = reveal_fixture("path-actions-link", |_, _| {});
    let unstable = reveal_fixture("path-actions-unstable", |meta, records| {
        meta.volume.descriptor.as_mut().unwrap().file_id_scheme = FileIdScheme::Unavailable;
        meta.volumes[0].file_id_scheme = FileIdScheme::Unavailable;
        for record in records {
            record.file_id_scheme = FileIdScheme::Unavailable;
            record.available = EntryFields::KIND;
        }
    });
    let other = linked._temp.file("other", 1);
    std::fs::remove_file(&linked.target).unwrap();
    std::os::unix::fs::symlink(other, &linked.target).unwrap();
    let desktop = FakeDesktop::default();

    assert_eq!(
        reveal(
            &linked.store,
            &linked.locator,
            &ActionContext::default(),
            &linked.mounts,
            &desktop,
        ),
        Err(Refusal::NotRegular)
    );
    assert!(matches!(
        reveal(
            &unstable.store,
            &unstable.locator,
            &ActionContext::default(),
            &unstable.mounts,
            &desktop,
        ),
        Err(Refusal::UnstableIds { .. })
    ));
}

#[cfg(unix)]
#[test]
fn reveal_uses_a_verified_parent_for_missing_or_replaced_files() {
    let missing = reveal_fixture("path-actions-missing", |_, _| {});
    let replaced = reveal_fixture("path-actions-replaced", |_, _| {});
    std::fs::remove_file(&missing.target).unwrap();
    let replacement = replaced._temp.file("replacement", 1);
    std::fs::rename(replacement, &replaced.target).unwrap();
    let desktop = FakeDesktop::default();

    assert_eq!(
        reveal(
            &missing.store,
            &missing.locator,
            &ActionContext::default(),
            &missing.mounts,
            &desktop,
        ),
        Ok(Outcome::RevealedFolder {
            folder: missing.parent.to_string_lossy().into_owned(),
            why: diskdrift_app::path_actions::FolderWhy::Missing,
        })
    );
    assert_eq!(
        reveal(
            &replaced.store,
            &replaced.locator,
            &ActionContext::default(),
            &replaced.mounts,
            &desktop,
        ),
        Ok(Outcome::RevealedFolder {
            folder: replaced.parent.to_string_lossy().into_owned(),
            why: diskdrift_app::path_actions::FolderWhy::Replaced,
        })
    );
}

#[cfg(unix)]
#[test]
fn reveal_refuses_when_no_recorded_parent_still_matches() {
    let fixture = reveal_fixture("path-actions-gone", |_, _| {});
    std::fs::remove_dir_all(fixture.parent.parent().unwrap()).unwrap();
    let desktop = FakeDesktop::default();

    assert_eq!(
        reveal(
            &fixture.store,
            &fixture.locator,
            &ActionContext::default(),
            &fixture.mounts,
            &desktop,
        ),
        Err(Refusal::Gone)
    );
}

#[cfg(unix)]
#[test]
fn launch_reverifies_a_race_before_calling_finder() {
    let fixture = reveal_fixture("path-actions-race", |_, _| {});
    let located = lookup(&fixture.store, &fixture.locator).unwrap();
    let checked = check(
        &fixture.store,
        located,
        &ActionContext::default(),
        &fixture.mounts,
    )
    .unwrap();
    assert!(verify(&checked).is_ok());
    let replacement = fixture._temp.file("replacement", 1);
    std::fs::rename(replacement, &fixture.target).unwrap();
    let desktop = FakeDesktop::default();

    let outcome = launch(&checked, &desktop).unwrap();

    assert_eq!(
        outcome,
        Outcome::RevealedFolder {
            folder: fixture.parent.to_string_lossy().into_owned(),
            why: diskdrift_app::path_actions::FolderWhy::Replaced,
        }
    );
    assert_eq!(
        *desktop.reveals.lock().unwrap(),
        [(fixture.parent.clone(), RevealKind::Folder)]
    );
}

#[cfg(unix)]
#[test]
fn reveal_reports_finder_launch_failure() {
    let fixture = reveal_fixture("path-actions-launch", |_, _| {});
    let desktop = FakeDesktop::default();
    *desktop.reveal_result.lock().unwrap() = FakeResult::Launch("open failed".into());

    assert_eq!(
        reveal(
            &fixture.store,
            &fixture.locator,
            &ActionContext::default(),
            &fixture.mounts,
            &desktop,
        ),
        Err(Refusal::Launch("open failed".into()))
    );
}
