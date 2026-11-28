use super::*;
use diskdrift_core::testutil::TestDir;
use std::fs::{self, OpenOptions};
use std::io::Write;

#[test]
fn positional_reads_are_exact_and_readers_share_files() {
    let dir = TestDir::new("fsops-reads");
    let path = dir.path().join("payload");
    fs::write(&path, b"0123456789abcdef").unwrap();

    let first = open_read_shared(&path).unwrap();
    let second = open_read_shared(&path).unwrap();
    let mut a = [0; 4];
    let mut b = [0; 5];
    read_exact_at(&first, &mut a, 3).unwrap();
    read_exact_at(&second, &mut b, 8).unwrap();
    assert_eq!(&a, b"3456");
    assert_eq!(&b, b"89abc");
}

#[test]
fn flush_and_parent_sync_are_available() {
    let dir = TestDir::new("fsops-flush");
    let path = dir.path().join("payload");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.write_all(b"durable enough for the fsops boundary")
        .unwrap();
    flush_file(&file).unwrap();
    sync_parent(&path).unwrap();
}

#[test]
fn writer_lock_is_exclusive_and_probe_does_not_create() {
    let dir = TestDir::new("fsops-locks");
    let path = dir.path().join("lock");

    assert!(!probe_lock(&path).unwrap());
    assert!(!path.exists(), "a read-only probe must not create lock");

    let first = try_lock_exclusive(&path).unwrap().unwrap();
    assert!(path.exists());
    assert!(probe_lock(&path).unwrap());
    assert!(try_lock_exclusive(&path).unwrap().is_none());

    drop(first);
    assert!(!probe_lock(&path).unwrap());
    let second = try_lock_exclusive(&path).unwrap().unwrap();
    drop(second);
}

#[test]
fn stale_lock_file_can_be_taken_over() {
    let dir = TestDir::new("fsops-stale-lock");
    let path = dir.path().join("lock");
    fs::write(&path, b"dead-pid").unwrap();

    let mut lock = try_lock_exclusive(&path).unwrap().unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"dead-pid");
    lock.write_owner("live-pid").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"live-pid");
}

#[cfg(unix)]
#[test]
fn control_file_reads_and_locks_reject_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = TestDir::new("fsops-control-symlink");
    let outside = dir.path().join("outside");
    fs::write(&outside, b"keep outside").unwrap();

    let control = dir.path().join("control.json");
    symlink(&outside, &control).unwrap();
    assert!(open_read_control(&control).is_err());

    let lock = dir.path().join("lock");
    symlink(&outside, &lock).unwrap();
    assert!(try_lock_exclusive(&lock).is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"keep outside");
}

#[test]
fn same_file_checks_identity_not_only_paths() {
    let dir = TestDir::new("fsops-same-file");
    let first = dir.path().join("first");
    let alias = dir.path().join("alias");
    let other = dir.path().join("other");
    fs::write(&first, b"same").unwrap();
    fs::hard_link(&first, &alias).unwrap();
    fs::write(&other, b"same").unwrap();

    assert!(same_file(&first, &alias));
    assert!(!same_file(&first, &other));
}

#[test]
fn private_directories_and_allocated_size_are_host_backed() {
    let dir = TestDir::new("fsops-directory");
    let private = dir.path().join("private").join("nested");
    create_private_dir(&private).unwrap();
    assert!(private.is_dir());
    let file = private.join("large");
    fs::write(&file, vec![b'x'; 8192]).unwrap();
    assert!(allocated_size(&file) > 0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.path().join("private"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[cfg(unix)]
#[test]
fn cleanup_owned_files_rejects_a_replaced_directory() {
    use std::os::unix::fs::symlink;

    let dir = TestDir::new("fsops-cleanup-identity");
    let helper = dir.path().join("helper");
    let outside = dir.path().join("outside");
    fs::create_dir(&helper).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("artifact"), b"keep").unwrap();
    fs::remove_dir(&helper).unwrap();
    symlink(&outside, &helper).unwrap();

    assert!(cleanup_owned_files(&helper).is_err());
    assert_eq!(fs::read(outside.join("artifact")).unwrap(), b"keep");
}

#[cfg(unix)]
#[test]
fn metadata_child_reads_stay_on_the_open_directory_handle() {
    use std::io::Read;
    use std::os::unix::fs::symlink;

    let dir = TestDir::new("fsops-metadata-handle");
    let metadata = dir.path().join("metadata");
    let outside = dir.path().join("outside");
    fs::create_dir(&metadata).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(metadata.join("record.json"), b"inside").unwrap();
    fs::write(outside.join("record.json"), b"outside").unwrap();

    let handle = open_directory_nofollow(&metadata).unwrap();
    fs::rename(&metadata, dir.path().join("moved-metadata")).unwrap();
    symlink(&outside, &metadata).unwrap();

    let mut file = open_read_regular_nofollow_at(&handle, &metadata.join("record.json")).unwrap();
    let mut contents = String::new();
    file.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "inside");
}

#[cfg(unix)]
#[test]
fn atomic_metadata_write_does_not_follow_a_temporary_symlink() {
    use std::os::unix::fs::symlink;

    let dir = TestDir::new("fsops-metadata-write");
    let metadata = dir.path().join("metadata");
    let outside = dir.path().join("outside.json");
    fs::create_dir(&metadata).unwrap();
    fs::write(&outside, b"keep outside").unwrap();
    let destination = metadata.join("record.json");
    let temporary = destination.with_extension("json.tmp");
    symlink(&outside, &temporary).unwrap();

    assert!(write_atomic_nofollow(&destination, b"new metadata").is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"keep outside");
    assert!(!destination.exists());
}

#[cfg(unix)]
#[test]
fn atomic_control_write_does_not_follow_destination_or_temporary_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = TestDir::new("fsops-control-write");
    let outside = dir.path().join("outside");
    fs::write(&outside, b"keep outside").unwrap();

    let destination = dir.path().join("control.json");
    symlink(&outside, &destination).unwrap();
    assert!(write_atomic_nofollow(&destination, b"new control").is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"keep outside");

    fs::remove_file(&destination).unwrap();
    let temporary = destination.with_extension("json.tmp");
    symlink(&outside, &temporary).unwrap();
    assert!(write_atomic_nofollow(&destination, b"new control").is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"keep outside");
    assert!(
        fs::symlink_metadata(&temporary)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn replacement_is_atomic_over_an_existing_destination() {
    let dir = TestDir::new("fsops-replace");
    let destination = dir.path().join("generation");
    let temporary = dir.path().join("generation.tmp");
    fs::write(&destination, b"old").unwrap();
    fs::write(&temporary, b"new").unwrap();

    replace_atomic(&temporary, &destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), b"new");
    assert!(!temporary.exists());
}

#[test]
fn unsupported_replacement_fails_without_a_non_atomic_fallback() {
    let dir = TestDir::new("fsops-unsupported-replace");
    let destination = dir.path().join("generation");
    let temporary = dir.path().join("generation.tmp");
    fs::write(&destination, b"old").unwrap();
    fs::write(&temporary, b"new").unwrap();

    let reset = force_unsupported_replacement_for(&destination);
    let result = replace_atomic(&temporary, &destination);
    drop(reset);

    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(fs::read(&destination).unwrap(), b"old");
    assert_eq!(fs::read(&temporary).unwrap(), b"new");
}

#[test]
fn unsupported_replacement_override_is_thread_local() {
    let dir = TestDir::new("fsops-thread-local-replace");
    let destination = dir.path().join("generation");
    let temporary = dir.path().join("generation.tmp");
    fs::write(&destination, b"old").unwrap();
    fs::write(&temporary, b"new").unwrap();
    let destination_for_thread = destination.clone();
    let temporary_for_thread = temporary.clone();

    let reset = force_unsupported_replacement_for(&destination);
    let result =
        std::thread::spawn(move || replace_atomic(&temporary_for_thread, &destination_for_thread))
            .join()
            .unwrap();
    drop(reset);

    result.unwrap();
    assert_eq!(fs::read(&destination).unwrap(), b"new");
}
