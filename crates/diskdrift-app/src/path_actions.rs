use crate::disks::sighting_of;
use diskdrift_core::native::{NativeName, NativePath};
use diskdrift_core::paths::{PathStack, components_under};
use diskdrift_core::record::{Kind, Record};
use diskdrift_platform::DiskInfo;
use diskdrift_platform::desktop::{Desktop, DesktopError, osc52_sequence};
use diskdrift_storage::disks::Observed;
use diskdrift_storage::{SnapshotMeta, Store};
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryLocator {
    pub snapshot: u64,
    pub path: NativePath,
    pub kind: Kind,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionContext {
    pub ssh: bool,
    pub careful_held: Vec<String>,
}

/// Discovers mounted disks without granting the resolver any filesystem access.
pub trait Mounts: Send + Sync {
    fn mounted(&self) -> io::Result<Vec<DiskInfo>>;
}

/// The platform-backed mount discovery service for path actions.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMounts;

impl Mounts for SystemMounts {
    fn mounted(&self) -> io::Result<Vec<DiskInfo>> {
        let inventory = diskdrift_platform::mounts()?;
        inventory
            .mounts
            .into_iter()
            .map(|mount| diskdrift_platform::disk_info(&mount.mount_point))
            .collect()
    }
}

/// The saved entry and its recorded parent directories, after lookup by locator.
#[derive(Debug, Clone)]
pub struct LocatedEntry {
    meta: SnapshotMeta,
    record: Record,
    path: NativePath,
    parents: Vec<(NativePath, Record)>,
}

/// A located entry whose disk has been matched to one currently mounted volume.
#[derive(Debug, Clone)]
pub struct CheckedReveal {
    record: Record,
    target: PathBuf,
    parents: Vec<(PathBuf, Record)>,
    fs_type: String,
}

#[derive(Debug, Clone)]
pub struct VerifiedReveal {
    path: PathBuf,
    kind: diskdrift_platform::desktop::RevealKind,
    outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Copied { path: String, disconnected: bool },
    CopyToTerminal { path: String, sequence: String },
    Revealed { path: String },
    RevealedFolder { folder: String, why: FolderWhy },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderWhy {
    Replaced,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("This path is not valid text, so it cannot be copied or opened.")]
    NotText,
    #[error("The clipboard could not be written: {0}")]
    Clipboard(String),
    #[error("Copying and revealing are only available on macOS in this version.")]
    Unsupported,
    #[error(
        "Over SSH, Finder would open on the remote Mac; nothing was opened. y copies the path."
    )]
    Ssh,
    #[error(
        "This scan was made by an older DiskDrift and does not record the exact path; it cannot be revealed. y copies the path."
    )]
    Legacy,
    #[error("This scan does not know its disk; it cannot be revealed. y copies the path.")]
    NoDisk,
    #[error("{disk} is not connected: connect it to reveal this item.")]
    NotConnected { disk: String },
    #[error("{disk} is held by careful mode: mount it read-only (m) to reveal this item.")]
    CarefulHeld { disk: String },
    #[error(
        "The connected disk matches {disk} only doubtfully (a copy, or a weak identity); nothing was opened."
    )]
    Doubtful { disk: String },
    #[error(
        "This disk's filesystem ({fs_type}) does not let DiskDrift confirm it is the same file; nothing was opened. y copies the path."
    )]
    UnstableIds { fs_type: String },
    #[error("This item is outside the scanned folder; nothing was opened.")]
    OutsideRoot,
    #[error("This is a link or a special file; DiskDrift opens only files and folders.")]
    NotRegular,
    #[error("It is no longer there, and neither is the folder that held it as it was at the scan.")]
    Gone,
    #[error("Deleted in the newer scan: there is nothing to reveal.")]
    NotRevealable,
    #[error("Found in the history only: there is nothing to reveal. y copies the path it had.")]
    History,
    #[error("Finder could not be started: {0}")]
    Launch(String),
    #[error("{0}")]
    Store(String),
}

impl Outcome {
    pub fn message(&self) -> String {
        match self {
            Self::Copied { path, disconnected } => {
                let suffix = disconnected.then_some(
                    " (where it was on the disk, which is not connected; the same path may now be another disk)",
                );
                format!("Copied {path}{}", suffix.unwrap_or_default())
            }
            Self::CopyToTerminal { path, .. } => {
                format!("Sent {path} to your terminal's clipboard (over SSH)")
            }
            Self::Revealed { path } => format!("Asked Finder to show {path}"),
            Self::RevealedFolder {
                folder,
                why: FolderWhy::Replaced,
            } => format!(
                "The file was replaced since the scan (for example saved by rewriting it); asked Finder to open its folder {folder}"
            ),
            Self::RevealedFolder {
                folder,
                why: FolderWhy::Missing,
            } => format!("It is no longer there; asked Finder to open its folder {folder}"),
        }
    }
}

pub fn copy(
    locator: &EntryLocator,
    connected: bool,
    ctx: &ActionContext,
    desktop: &dyn Desktop,
) -> Result<Outcome, Refusal> {
    let path = match &locator.path {
        NativePath::Unix(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| Refusal::NotText)?
            .to_owned(),
        NativePath::Windows(_) => return Err(Refusal::NotText),
    };

    if ctx.ssh {
        return Ok(Outcome::CopyToTerminal {
            sequence: osc52_sequence(&path),
            path,
        });
    }

    desktop.copy_text(&path).map_err(|error| match error {
        DesktopError::Unsupported => Refusal::Unsupported,
        DesktopError::Unavailable(message) | DesktopError::Launch(message) => {
            Refusal::Clipboard(message)
        }
    })?;

    Ok(Outcome::Copied {
        path,
        disconnected: !connected,
    })
}

/// Resolves a saved entry and asks Finder to reveal a currently verified path.
pub fn reveal(
    store: &Store,
    locator: &EntryLocator,
    ctx: &ActionContext,
    mounts: &dyn Mounts,
    desktop: &dyn Desktop,
) -> Result<Outcome, Refusal> {
    if ctx.ssh {
        return Err(Refusal::Ssh);
    }
    let located = lookup(store, locator)?;
    let checked = check(store, located, ctx, mounts)?;
    launch(&checked, desktop)
}

/// Looks up the exact record and its recorded parent directories.
pub fn lookup(store: &Store, locator: &EntryLocator) -> Result<LocatedEntry, Refusal> {
    let meta = store
        .recorded_metadata(locator.snapshot)
        .map_err(store_error)?;
    let Some(root) = meta.root_native.as_ref().map(|root| &root.path) else {
        return Err(Refusal::Legacy);
    };
    if meta.disk.is_none() {
        return Err(Refusal::NoDisk);
    }
    let target = components_under(root, &locator.path)
        .map_err(|error| Refusal::Store(error.to_string()))?
        .ok_or(Refusal::OutsideRoot)?;

    let mut stack = PathStack::new();
    let mut parents = Vec::new();
    for record in store.records(locator.snapshot).map_err(store_error)? {
        let record = record.map_err(|error| Refusal::Store(error.to_string()))?;
        stack
            .set(record.depth, &record.name)
            .map_err(|error| Refusal::Store(error.to_string()))?;
        let path = stack
            .path()
            .map_err(|error| Refusal::Store(error.to_string()))?;
        if stack.components().len() < target.len()
            && stack.components() == &target[..stack.components().len()]
            && record.kind == Kind::Dir
        {
            parents.push((path.clone(), record.clone()));
        }
        if path == locator.path {
            return (record.kind == locator.kind)
                .then_some(LocatedEntry {
                    meta,
                    record,
                    path,
                    parents,
                })
                .ok_or(Refusal::NotRevealable);
        }
    }
    Err(Refusal::NotRevealable)
}

/// Validates the saved disk against a currently mounted volume and rebases paths.
pub fn check(
    store: &Store,
    located: LocatedEntry,
    ctx: &ActionContext,
    mounts: &dyn Mounts,
) -> Result<CheckedReveal, Refusal> {
    let disk_id = located.meta.disk.as_deref().ok_or(Refusal::NoDisk)?;
    let registry = store.registry().map_err(store_error)?;
    let disk = registry.get(disk_id).ok_or(Refusal::NoDisk)?;
    if located
        .meta
        .volume
        .uuid
        .as_deref()
        .is_some_and(|uuid| ctx.careful_held.iter().any(|held| held == uuid))
    {
        return Err(Refusal::CarefulHeld {
            disk: disk.display_name().into(),
        });
    }

    let mut matched = None;
    for info in mounts
        .mounted()
        .map_err(|error| Refusal::Store(error.to_string()))?
    {
        let Some(expected) = located.meta.volume.descriptor.as_ref() else {
            continue;
        };
        if !exact_volume_identity_matches(expected, &info) {
            continue;
        }
        let mut probe = registry.clone();
        match probe.observe(&sighting_of(&info, "reveal")) {
            Observed::Known(id) if id == disk_id => {
                matched = Some(info);
                break;
            }
            Observed::Ask { existing, .. } if existing == disk_id => {
                return Err(Refusal::Doubtful {
                    disk: disk.display_name().into(),
                });
            }
            _ => {}
        }
    }
    let info = matched.ok_or_else(|| Refusal::NotConnected {
        disk: disk.display_name().into(),
    })?;

    let target = rebase(&located.meta, &info.mount_point, &located.path)?;
    let parents = located
        .parents
        .iter()
        .map(|(path, record)| {
            rebase(&located.meta, &info.mount_point, path).map(|path| (path, record.clone()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CheckedReveal {
        record: located.record,
        target,
        parents,
        fs_type: info.fs_type,
    })
}

pub(crate) fn exact_volume_identity_matches(
    expected: &diskdrift_storage::meta::VolumeDescriptor,
    info: &DiskInfo,
) -> bool {
    let actual = info.native_identity.clone().or_else(|| {
        info.volume_uuid
            .as_deref()
            .map(|uuid| NativePath::unix(uuid.as_bytes().to_vec()))
    });
    actual.is_some_and(|actual| actual == expected.identity)
}

fn rebase(meta: &SnapshotMeta, mount: &Path, saved: &NativePath) -> Result<PathBuf, Refusal> {
    let root = meta
        .root_native
        .as_ref()
        .map(|root| &root.path)
        .ok_or(Refusal::Legacy)?;
    let relative = components_under(root, saved)
        .map_err(|error| Refusal::Store(error.to_string()))?
        .ok_or(Refusal::OutsideRoot)?;
    let mut path = rebase_root(meta, mount)?;
    for name in relative.into_iter().skip(1) {
        append_name(&mut path, &name)?;
    }
    Ok(path)
}

fn rebase_root(meta: &SnapshotMeta, mount: &Path) -> Result<PathBuf, Refusal> {
    let relative = meta
        .root_in_volume_native
        .as_ref()
        .cloned()
        .or_else(|| {
            meta.volume.descriptor.as_ref().and_then(|descriptor| {
                meta.root_native.as_ref().and_then(|root| {
                    diskdrift_storage::meta::root_in_volume_native(
                        &root.path,
                        &descriptor.mount_key,
                    )
                })
            })
        })
        .ok_or(Refusal::Legacy)?;
    let mut relative = diskdrift_platform::path_from_native(&relative)
        .map_err(|error| Refusal::Store(error.to_string()))?;
    if meta.volume.volume_group {
        let data = Path::new("/System/Volumes/Data");
        if let Ok(stripped) = relative.strip_prefix(data) {
            relative = stripped.to_path_buf();
        }
    }
    let mut path = mount.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(name) = component {
            path.push(name);
        }
    }
    Ok(path)
}

fn append_name(path: &mut PathBuf, name: &NativeName) -> Result<(), Refusal> {
    let native = match name {
        NativeName::Unix(bytes) => NativePath::unix(bytes.clone()),
        NativeName::Windows(units) => NativePath::windows(units.clone()),
    };
    let name = diskdrift_platform::path_from_native(&native)
        .map_err(|error| Refusal::Store(error.to_string()))?;
    if name.components().count() != 1 {
        return Err(Refusal::OutsideRoot);
    }
    path.push(name);
    Ok(())
}

/// Verifies the live filesystem object without following symlinks.
pub fn verify(checked: &CheckedReveal) -> Result<VerifiedReveal, Refusal> {
    match verify_path(&checked.target, &checked.record, &checked.fs_type)? {
        LiveMatch::Exact => Ok(VerifiedReveal {
            path: checked.target.clone(),
            kind: match checked.record.kind {
                Kind::File => diskdrift_platform::desktop::RevealKind::File,
                Kind::Dir => diskdrift_platform::desktop::RevealKind::Folder,
                _ => return Err(Refusal::NotRegular),
            },
            outcome: Outcome::Revealed {
                path: checked.target.to_string_lossy().into_owned(),
            },
        }),
        LiveMatch::Missing => verified_parent(checked, FolderWhy::Missing),
        LiveMatch::Replaced => verified_parent(checked, FolderWhy::Replaced),
    }
}

/// Re-verifies immediately before asking Finder to open the selected path.
pub fn launch(checked: &CheckedReveal, desktop: &dyn Desktop) -> Result<Outcome, Refusal> {
    let verified = verify(checked)?;
    desktop
        .reveal(&verified.path, verified.kind)
        .map_err(|error| match error {
            DesktopError::Unsupported => Refusal::Unsupported,
            DesktopError::Unavailable(message) | DesktopError::Launch(message) => {
                Refusal::Launch(message)
            }
        })?;
    Ok(verified.outcome)
}

enum LiveMatch {
    #[cfg_attr(windows, allow(dead_code))]
    Exact,
    Missing,
    Replaced,
}

fn verified_parent(checked: &CheckedReveal, why: FolderWhy) -> Result<VerifiedReveal, Refusal> {
    for (path, record) in checked.parents.iter().rev() {
        if matches!(
            verify_path(path, record, &checked.fs_type)?,
            LiveMatch::Exact
        ) {
            return Ok(VerifiedReveal {
                path: path.clone(),
                kind: diskdrift_platform::desktop::RevealKind::Folder,
                outcome: Outcome::RevealedFolder {
                    folder: path.to_string_lossy().into_owned(),
                    why,
                },
            });
        }
    }
    Err(Refusal::Gone)
}

fn verify_path(path: &Path, record: &Record, fs_type: &str) -> Result<LiveMatch, Refusal> {
    let identity = record
        .identity_evidence()
        .ok_or_else(|| Refusal::UnstableIds {
            fs_type: fs_type.into(),
        })?;
    if !identity.supports_hardlinks() {
        return Err(Refusal::UnstableIds {
            fs_type: fs_type.into(),
        });
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LiveMatch::Missing),
        Err(_) => return Ok(LiveMatch::Missing),
    };
    let type_matches = match record.kind {
        Kind::File => metadata.file_type().is_file(),
        Kind::Dir => metadata.file_type().is_dir(),
        _ => return Err(Refusal::NotRegular),
    };
    if !type_matches {
        return if metadata.file_type().is_symlink() {
            Err(Refusal::NotRegular)
        } else {
            Ok(LiveMatch::Replaced)
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if record.file_id.low == metadata.ino() && record.file_id.high == 0 {
            Ok(LiveMatch::Exact)
        } else {
            Ok(LiveMatch::Replaced)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Err(Refusal::UnstableIds {
            fs_type: fs_type.into(),
        })
    }
}

fn store_error(error: impl std::fmt::Display) -> Refusal {
    Refusal::Store(error.to_string())
}
