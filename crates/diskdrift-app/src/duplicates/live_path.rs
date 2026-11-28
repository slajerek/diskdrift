//! Exact mounted-volume resolution and lossless path rebasing for verification.

use super::discover::VolumeBinding;
use crate::disks::sighting_of;
use crate::path_actions::{Mounts, exact_volume_identity_matches};
use diskdrift_core::duplicates::comparator::FileState;
use diskdrift_core::duplicates::identity::VolumeKey;
use diskdrift_core::native::NativePath;
use diskdrift_core::paths::components_under;
use diskdrift_storage::disks::Observed;
use diskdrift_storage::{SnapshotMeta, Store};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLivePath {
    pub path: PathBuf,
    pub volume: VolumeKey,
    pub mount_dev: u64,
}

/// Builds a live path only when the caller has already established the exact
/// current mount and its device. Native conversion is intentionally lossless.
pub fn resolve(
    path: &NativePath,
    volume: VolumeKey,
    mount_dev: u64,
) -> Result<ResolvedLivePath, FileState> {
    let path = diskdrift_platform::path_from_native(path).map_err(|_| FileState::Replaced)?;
    Ok(ResolvedLivePath {
        path,
        volume,
        mount_dev,
    })
}

/// Resolves one saved member path against the currently mounted exact volume.
///
/// The mounted volume must prove the saved descriptor identity and be observed
/// as the disk which owned this snapshot. A volume with the right UUID but
/// doubtful disk ownership is not a safe substitute for verification.
pub fn live_path(
    store: &Store,
    meta: &SnapshotMeta,
    binding: &VolumeBinding,
    path: &NativePath,
    mounts: &dyn Mounts,
) -> Result<ResolvedLivePath, FileState> {
    let Some(descriptor) = meta.volumes.iter().find(|descriptor| {
        VolumeKey::from_descriptor(
            &descriptor.platform,
            &descriptor.identity_strength,
            &descriptor.identity,
        )
        .as_ref()
            == Some(&binding.key)
    }) else {
        return Err(FileState::Replaced);
    };
    let registry = store.registry().map_err(|_| FileState::DiskUnavailable)?;
    let mut found_exact_volume = false;
    for info in mounts.mounted().map_err(|_| FileState::DiskUnavailable)? {
        if !exact_volume_identity_matches(descriptor, &info) {
            continue;
        }
        found_exact_volume = true;
        let mut probe = registry.clone();
        if !matches!(
            probe.observe(&sighting_of(&info, "duplicate verification")),
            Observed::Known(id) if id == binding.disk
        ) {
            continue;
        }
        let root_descriptor = meta
            .volume
            .descriptor
            .as_ref()
            .is_some_and(|root| root == descriptor);
        let volume_root = NativePath::unix(b"/".to_vec());
        let legacy_root_in_volume = meta
            .root_in_volume
            .as_deref()
            .map(std::ffi::OsStr::new)
            .map(diskdrift_platform::native_path);
        let (base, relative) = if root_descriptor {
            let root = meta
                .root_native
                .as_ref()
                .ok_or(FileState::UnsupportedEvidence)?;
            let relative = components_under(&root.path, path)
                .map_err(|_| FileState::Replaced)?
                .ok_or(FileState::Replaced)?;
            let base = meta
                .root_in_volume_native
                .as_ref()
                .or(legacy_root_in_volume.as_ref())
                .ok_or(FileState::UnsupportedEvidence)?;
            (base, relative)
        } else {
            let relative = components_under(&descriptor.mount_key, path)
                .map_err(|_| FileState::Replaced)?
                .ok_or(FileState::Replaced)?;
            (&volume_root, relative)
        };
        let mut rebased = info.mount_point.clone();
        for component in diskdrift_core::paths::components_under(&volume_root, base)
            .map_err(|_| FileState::Replaced)?
            .ok_or(FileState::Replaced)?
        {
            let component = match component {
                diskdrift_core::native::NativeName::Unix(bytes) => NativePath::unix(bytes),
                diskdrift_core::native::NativeName::Windows(units) => NativePath::windows(units),
            };
            rebased.push(
                diskdrift_platform::path_from_native(&component)
                    .map_err(|_| FileState::Replaced)?,
            );
        }
        for component in relative {
            let component = match component {
                diskdrift_core::native::NativeName::Unix(bytes) => NativePath::unix(bytes),
                diskdrift_core::native::NativeName::Windows(units) => NativePath::windows(units),
            };
            rebased.push(
                diskdrift_platform::path_from_native(&component)
                    .map_err(|_| FileState::Replaced)?,
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mount_dev = std::fs::symlink_metadata(&info.mount_point)
                .map_err(|_| FileState::DiskUnavailable)?
                .dev();
            return Ok(ResolvedLivePath {
                path: rebased,
                volume: binding.key.clone(),
                mount_dev,
            });
        }
        #[cfg(not(unix))]
        {
            let _ = rebased;
            return Err(FileState::UnsupportedEvidence);
        }
    }
    Err(if found_exact_volume {
        FileState::Replaced
    } else {
        FileState::DiskUnavailable
    })
}

#[cfg(test)]
mod tests {
    use super::resolve;
    use diskdrift_core::duplicates::comparator::FileState;
    use diskdrift_core::duplicates::identity::VolumeKey;
    use diskdrift_core::native::NativePath;

    #[cfg(unix)]
    #[test]
    fn resolves_non_utf8_native_path_without_loss() {
        let resolved = resolve(
            &NativePath::unix(b"/tmp/caf\xe9".to_vec()),
            VolumeKey(vec![1]),
            7,
        )
        .unwrap();
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(resolved.path.as_os_str().as_bytes(), b"/tmp/caf\xe9");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_foreign_native_encoding() {
        assert_eq!(
            resolve(
                &NativePath::windows(vec![b'x' as u16]),
                VolumeKey(vec![]),
                0
            ),
            Err(FileState::Replaced)
        );
    }
}
