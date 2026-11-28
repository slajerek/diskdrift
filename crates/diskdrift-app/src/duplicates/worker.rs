//! Deterministic duplicate-group scheduling shared by interactive workers.

use crate::duplicates::discover::Discovered;
use crate::duplicates::live_path::{ResolvedLivePath, live_path};
use crate::duplicates::policy::{CloudFiles, FailureReason};
use crate::duplicates::reader::{
    Control as ReadControl, ControlledRead, check_snapshot, read_digest, read_digest_controlled,
    same_live_fingerprint,
};
use crate::duplicates::spill::MemberEvidence;
use crate::path_actions::Mounts;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use diskdrift_core::duplicates::comparator::{
    Comparator, Digest, EvidenceAccess, EvidenceAccessError, EvidenceKind, ExactBlake3, FileState,
    GroupStats, MemberView, NextStage, Outcome,
};
use diskdrift_core::duplicates::identity::IdentityKey;
use diskdrift_platform::live::{DownloadError, DownloadProgress, LiveFs, OpenError};
use diskdrift_storage::evidence::{EvidenceEntry, EvidenceWriterSession};
use diskdrift_storage::{LeaseAttempt, Store};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// Mutable verification state. Member paths and full digest material remain in
/// the unlinked spill; the in-memory slots retain only fixed-size state.
pub struct Session {
    pub discovered: Discovered,
    pub manual: VecDeque<u32>,
    pub automatic_cursor: u32,
    pub downloaded_count: u64,
    pub downloaded_logical_bytes: u64,
}

impl Session {
    pub fn new(discovered: Discovered) -> Self {
        Self {
            discovered,
            manual: VecDeque::new(),
            automatic_cursor: 0,
            downloaded_count: 0,
            downloaded_logical_bytes: 0,
        }
    }

    pub fn group_stages(&self, group: u32) -> Result<Vec<NextStage>, EvidenceAccessError> {
        let entry = self
            .discovered
            .groups
            .get(group as usize)
            .ok_or(EvidenceAccessError("duplicate group is missing"))?;
        let evidence = SpillEvidence {
            session: self,
            start: entry.start as usize,
        };
        schedule_group(entry.size, &evidence, entry.len as usize)
    }

    /// Records one completed content observation. It flushes the spill before
    /// the slot points at the new offset, so rendering can safely follow it.
    pub fn record_evidence(
        &mut self,
        member: u32,
        digest: Digest,
        observed_at: i64,
    ) -> Result<(), EvidenceAccessError> {
        let prior_evidence_off = self
            .discovered
            .slots
            .get(member as usize)
            .ok_or(EvidenceAccessError("duplicate member is missing"))?
            .evidence_off();
        let mut evidence = if prior_evidence_off == 0 {
            MemberEvidence::default()
        } else {
            self.discovered
                .spill
                .read_evidence(prior_evidence_off)
                .map_err(|_| EvidenceAccessError("cannot read duplicate evidence"))?
        };
        match digest {
            Digest::Sample(value) => {
                evidence.sample = Some((value, observed_at));
                evidence.sample_unsaved = true;
            }
            Digest::Full(value) => {
                evidence.full = Some((value, observed_at));
                evidence.full_unsaved = true;
            }
        }
        let evidence_off = self
            .discovered
            .spill
            .push_evidence(&evidence)
            .and_then(|offset| {
                self.discovered.spill.finish()?;
                Ok(offset)
            })
            .map_err(|_| EvidenceAccessError("cannot save duplicate evidence"))?;
        let slot = &mut self.discovered.slots[member as usize];
        slot.set_evidence(evidence_off, &evidence);
        slot.set_unsaved(true);
        Ok(())
    }

    pub fn set_state(&mut self, member: u32, state: FileState) -> Result<(), EvidenceAccessError> {
        self.discovered
            .slots
            .get_mut(member as usize)
            .ok_or(EvidenceAccessError("duplicate member is missing"))?
            .set_state(state);
        Ok(())
    }

    pub fn set_failure(
        &mut self,
        member: u32,
        state: FileState,
        reason: FailureReason,
    ) -> Result<(), EvidenceAccessError> {
        let slot = self
            .discovered
            .slots
            .get(member as usize)
            .ok_or(EvidenceAccessError("duplicate member is missing"))?;
        let mut evidence = if slot.evidence_off() == 0 {
            MemberEvidence::default()
        } else {
            self.discovered
                .spill
                .read_evidence(slot.evidence_off())
                .map_err(|_| EvidenceAccessError("cannot read duplicate evidence"))?
        };
        evidence.reason = Some(reason);
        let off = self
            .discovered
            .spill
            .push_evidence(&evidence)
            .and_then(|off| {
                self.discovered.spill.finish()?;
                Ok(off)
            })
            .map_err(|_| EvidenceAccessError("cannot save duplicate refusal"))?;
        let slot = &mut self.discovered.slots[member as usize];
        slot.set_evidence(off, &evidence);
        slot.set_state(state);
        Ok(())
    }

    pub fn group_outcome(
        &self,
        group: u32,
        run_attempted_all: bool,
    ) -> Result<Outcome, EvidenceAccessError> {
        let entry = *self
            .discovered
            .groups
            .get(group as usize)
            .ok_or(EvidenceAccessError("duplicate group is missing"))?;
        let evidence = SpillEvidence {
            session: self,
            start: entry.start as usize,
        };
        let comparator = ExactBlake3;
        let relation = comparator.relate(entry.size, &evidence, entry.len as usize)?;
        comparator.outcome(&evidence, entry.len as usize, &relation, run_attempted_all)
    }
}

/// Publishes newly observed evidence for this snapshot's registered disk. The
/// slot's unsaved bit is cleared only after the durable DDH1 append succeeds.
pub fn publish_pending(
    session: &SessionHandle,
    store: &Store,
) -> diskdrift_storage::store::Result<usize> {
    publish_pending_inner(session, store, false)
}

/// Reloads durable evidence while another process owns the verification lease.
/// Fresh local observations are never overwritten.
pub fn refresh_committed(
    session: &SessionHandle,
    store: &Store,
) -> diskdrift_storage::store::Result<usize> {
    use diskdrift_storage::evidence::Lookup;
    let (disk, requests) = session.read_state(|state| {
        let disk =
            state.discovered.meta.disk.clone().ok_or_else(|| {
                diskdrift_storage::StoreError::Invalid("snapshot has no disk".into())
            })?;
        let mut requests = Vec::new();
        for (member, slot) in state.discovered.slots.iter().enumerate() {
            if slot.unsaved() {
                continue;
            }
            let (_, key) = state
                .discovered
                .spill
                .read_member(slot.path_off(), &state.discovered.volumes)
                .map_err(|error| diskdrift_storage::StoreError::Invalid(error.to_string()))?;
            if let Some(key) = key {
                requests.push((member, key.clone(), EvidenceKind::Sample1));
                requests.push((member, key, EvidenceKind::Full1));
            }
        }
        Ok::<_, diskdrift_storage::StoreError>((disk, requests))
    })?;
    let lookups = store
        .evidence_log(&disk)?
        .build_index()?
        .lookup_many(&requests)?;
    let mut changed = 0;
    session.update_state(|state| {
        for ((_, _, kind), (member, lookup)) in requests.iter().zip(lookups) {
            if state.discovered.slots[member].unsaved() {
                continue;
            }
            let offset = state.discovered.slots[member].evidence_off();
            let mut evidence = if offset == 0 {
                MemberEvidence::default()
            } else if let Ok(evidence) = state.discovered.spill.read_evidence(offset) {
                evidence
            } else {
                continue;
            };
            let before = evidence.clone();
            match (kind, lookup) {
                (EvidenceKind::Sample1, Lookup::Found(entry)) => {
                    if let Digest::Sample(digest) = entry.digest() {
                        evidence.sample = Some((digest, entry.observed_at));
                        evidence.sample_conflict = false;
                    }
                }
                (EvidenceKind::Full1, Lookup::Found(entry)) => {
                    if let Digest::Full(digest) = entry.digest() {
                        evidence.full = Some((digest, entry.observed_at));
                        evidence.full_conflict = false;
                    }
                }
                (EvidenceKind::Sample1, Lookup::Conflict) => {
                    evidence.sample_conflict = true;
                }
                (EvidenceKind::Full1, Lookup::Conflict) => {
                    evidence.full_conflict = true;
                }
                (_, Lookup::None) => {}
            }
            if evidence != before
                && let Ok(offset) = state.discovered.spill.push_evidence(&evidence)
                && state.discovered.spill.finish().is_ok()
            {
                state.discovered.slots[member].set_evidence(offset, &evidence);
                changed += 1;
            }
        }
    });
    Ok(changed)
}

fn publish_pending_inner(
    session: &SessionHandle,
    store: &Store,
    lease_held: bool,
) -> diskdrift_storage::store::Result<usize> {
    let (disk, pending) = session.read_state(|state| {
        let disk =
            state.discovered.meta.disk.clone().ok_or_else(|| {
                diskdrift_storage::StoreError::Invalid("snapshot has no disk".into())
            })?;
        let mut pending = Vec::new();
        for (member, slot) in state.discovered.slots.iter().enumerate() {
            if !slot.unsaved() {
                continue;
            }
            let (_, key) = state
                .discovered
                .spill
                .read_member(slot.path_off(), &state.discovered.volumes)
                .map_err(|error| diskdrift_storage::StoreError::Invalid(error.to_string()))?;
            let key = key.ok_or_else(|| {
                diskdrift_storage::StoreError::Invalid("evidence member has no identity".into())
            })?;
            let evidence = state
                .discovered
                .spill
                .read_evidence(slot.evidence_off())
                .map_err(|error| diskdrift_storage::StoreError::Invalid(error.to_string()))?;
            if evidence.sample_unsaved
                && let Some((digest, observed_at)) = evidence.sample
            {
                pending.push((
                    member,
                    EvidenceKind::Sample1,
                    EvidenceEntry::sample(
                        key.clone(),
                        observed_at,
                        digest,
                        evidence.sample_conflict,
                    )
                    .map_err(|error| diskdrift_storage::StoreError::Invalid(error.to_string()))?,
                ));
            }
            if evidence.full_unsaved
                && let Some((digest, observed_at)) = evidence.full
            {
                pending.push((
                    member,
                    EvidenceKind::Full1,
                    EvidenceEntry::full(key, observed_at, digest, evidence.full_conflict).map_err(
                        |error| diskdrift_storage::StoreError::Invalid(error.to_string()),
                    )?,
                ));
            }
        }
        Ok::<_, diskdrift_storage::StoreError>((disk, pending))
    })?;
    if pending.is_empty() {
        return Ok(0);
    }
    let entries: Vec<_> = pending.iter().map(|(_, _, entry)| entry.clone()).collect();
    if lease_held {
        let (lock, _) = store.lock()?;
        diskdrift_storage::evidence::append(&lock, store, &disk, &entries)?;
    } else {
        let mut writer = EvidenceWriterSession::begin(store, &disk)?;
        writer.publish(&entries)?;
    }
    session.update_state(|state| {
        for (member, kind, _) in &pending {
            let slot = &state.discovered.slots[*member];
            if slot.evidence_off() != 0
                && let Ok(mut evidence) = state.discovered.spill.read_evidence(slot.evidence_off())
            {
                match kind {
                    EvidenceKind::Sample1 => {
                        evidence.sample_conflict = false;
                        evidence.sample_unsaved = false;
                    }
                    EvidenceKind::Full1 => {
                        evidence.full_conflict = false;
                        evidence.full_unsaved = false;
                    }
                }
                if let Ok(offset) = state.discovered.spill.push_evidence(&evidence)
                    && state.discovered.spill.finish().is_ok()
                {
                    state.discovered.slots[*member].set_evidence(offset, &evidence);
                }
            }
            let slot = &state.discovered.slots[*member];
            let unsaved = state
                .discovered
                .spill
                .read_evidence(slot.evidence_off())
                .is_ok_and(|evidence| evidence.sample_unsaved || evidence.full_unsaved);
            state.discovered.slots[*member].set_unsaved(unsaved);
        }
    });
    Ok(entries.len())
}

fn pending_count(session: &SessionHandle) -> usize {
    session.read_state(|state| {
        state
            .discovered
            .slots
            .iter()
            .filter(|slot| slot.unsaved())
            .count()
    })
}

fn publish_event(events: &Sender<Event>, generation: u64, session: &SessionHandle, failed: bool) {
    let disk = session.read_state(|state| state.discovered.meta.disk.clone().unwrap_or_default());
    let _ = events.send(Event::Published {
        disk,
        generation,
        pending: pending_count(session),
        failed,
    });
}

struct SpillEvidence<'a> {
    session: &'a Session,
    start: usize,
}

impl EvidenceAccess for SpillEvidence<'_> {
    fn member(&self, index: usize) -> MemberView {
        self.session.discovered.slots[self.start + index].view()
    }

    fn sample_digest(&self, index: usize) -> Result<Option<[u8; 16]>, EvidenceAccessError> {
        let slot = &self.session.discovered.slots[self.start + index];
        if slot.evidence_off() == 0 {
            return Ok(None);
        }
        self.session
            .discovered
            .spill
            .read_evidence(slot.evidence_off())
            .map(|evidence| evidence.sample.map(|(digest, _)| digest))
            .map_err(|_| EvidenceAccessError("cannot read duplicate evidence"))
    }

    fn full_digest(&self, index: usize) -> Result<Option<[u8; 32]>, EvidenceAccessError> {
        let slot = &self.session.discovered.slots[self.start + index];
        if slot.evidence_off() == 0 {
            return Ok(None);
        }
        self.session
            .discovered
            .spill
            .read_evidence(slot.evidence_off())
            .map(|evidence| evidence.full.map(|(digest, _)| digest))
            .map_err(|_| EvidenceAccessError("cannot read duplicate evidence"))
    }
}

/// Shared handle for renderers and the single verification worker.
#[derive(Clone)]
pub struct SessionHandle(Arc<RwLock<Session>>);

impl SessionHandle {
    pub fn new(session: Session) -> Self {
        Self(Arc::new(RwLock::new(session)))
    }

    pub fn read_state<R>(&self, read: impl FnOnce(&Session) -> R) -> R {
        read(&self.0.read().expect("duplicate session lock poisoned"))
    }

    pub fn update_state<R>(&self, update: impl FnOnce(&mut Session) -> R) -> R {
        update(&mut self.0.write().expect("duplicate session lock poisoned"))
    }
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("SessionHandle")
            .field(&Arc::as_ptr(&self.0))
            .finish()
    }
}

impl PartialEq for SessionHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SessionHandle {}

pub fn schedule_group(
    size: u64,
    evidence: &dyn EvidenceAccess,
    len: usize,
) -> Result<Vec<NextStage>, EvidenceAccessError> {
    let comparator = ExactBlake3;
    let mut stats = GroupStats::build(size, 0..len);
    stats.finish_samples(evidence)?;
    Ok((0..len)
        .map(|index| comparator.next_stage(size, index, evidence, &stats))
        .collect())
}

pub fn verified_read(
    fs: &dyn LiveFs,
    resolved: &ResolvedLivePath,
    key: &IdentityKey,
    kind: EvidenceKind,
) -> Result<Digest, FileState> {
    let before = fs.lstat(&resolved.path).map_err(|_| FileState::Missing)?;
    if before.dataless {
        return Err(FileState::NotLocal);
    }
    check_snapshot(&before, key, resolved)?;
    let handle = match fs.open_local_nofollow(&resolved.path) {
        Ok(handle) => handle,
        Err(OpenError::Dataless) => return Err(FileState::NotLocal),
        Err(OpenError::Symlink) => return Err(FileState::NonRegular),
        Err(OpenError::Unsupported) => return Err(FileState::UnsupportedEvidence),
        Err(OpenError::Failed(_)) => return Err(FileState::ReadError),
    };
    let opened = handle.stat().map_err(|_| FileState::ReadError)?;
    check_snapshot(&opened, key, resolved)?;
    if !same_live_fingerprint(&before, &opened, fs.change_precise()) {
        return Err(FileState::ChangedSinceScan);
    }
    match handle.volume_key().map_err(|_| FileState::ReadError)? {
        Some(volume) if volume == resolved.volume => {}
        Some(_) => return Err(FileState::Replaced),
        None => return Err(FileState::UnsupportedEvidence),
    }
    let digest = read_digest(&*handle, key.size, kind)?;
    let after = handle.stat().map_err(|_| FileState::ReadError)?;
    check_snapshot(&after, key, resolved)?;
    if !same_live_fingerprint(&opened, &after, fs.change_precise()) {
        return Err(FileState::ChangedSinceScan);
    }
    Ok(digest)
}

/// Verifies one scheduled member, keeping live filesystem work outside the
/// shared session lock. Successful evidence reaches the spill before the
/// member can be scheduled for another comparator stage.
pub fn verify_member(
    session: &SessionHandle,
    member: u32,
    kind: EvidenceKind,
    observed_at: i64,
    fs: &dyn LiveFs,
    mounts: &dyn Mounts,
    store: &Store,
) -> Result<Digest, FileState> {
    let target = session.read_state(|state| {
        let slot = state
            .discovered
            .slots
            .get(member as usize)
            .ok_or(FileState::Replaced)?;
        let (path, key) = state
            .discovered
            .spill
            .read_member(slot.path_off(), &state.discovered.volumes)
            .map_err(|_| FileState::ReadError)?;
        let key = key.ok_or(FileState::UnsupportedEvidence)?;
        let binding = state
            .discovered
            .volumes
            .iter()
            .flatten()
            .find(|binding| binding.key == key.volume)
            .cloned()
            .ok_or(FileState::UnsupportedEvidence)?;
        Ok::<_, FileState>((state.discovered.meta.clone(), binding, path, key))
    });
    let (meta, binding, path, key) = match target {
        Ok(target) => target,
        Err(state) => {
            session.update_state(|session| {
                let _ = session.set_state(member, state);
            });
            return Err(state);
        }
    };
    let resolved = match live_path(store, &meta, &binding, &path, mounts) {
        Ok(resolved) => resolved,
        Err(state) => {
            session.update_state(|session| {
                let _ = session.set_state(member, state);
            });
            return Err(state);
        }
    };
    session.update_state(|state| {
        let _ = state.set_state(member, FileState::Reading(kind));
    });
    let result = verified_read(fs, &resolved, &key, kind);
    let saved = session.update_state(|state| match result {
        Ok(digest) => {
            if state.record_evidence(member, digest, observed_at).is_ok() {
                let _ = state.set_state(member, FileState::Unverified);
                true
            } else {
                let _ = state.set_state(member, FileState::ReadError);
                false
            }
        }
        Err(file_state) => {
            let _ = state.set_state(member, file_state);
            false
        }
    });
    if result.is_ok() && !saved {
        Err(FileState::ReadError)
    } else {
        result
    }
}

/// Completes a group in stage order. The comparator's sample barrier ensures
/// every eligible sample finishes before this function starts any full read.
pub fn verify_group(
    session: &SessionHandle,
    group: u32,
    observed_at: &dyn Fn() -> i64,
    fs: &dyn LiveFs,
    mounts: &dyn Mounts,
    store: &Store,
) -> Result<Outcome, EvidenceAccessError> {
    loop {
        let (start, stages) = session.read_state(|state| {
            let start = state
                .discovered
                .groups
                .get(group as usize)
                .ok_or(EvidenceAccessError("duplicate group is missing"))?
                .start;
            state.group_stages(group).map(|stages| (start, stages))
        })?;
        let mut read = false;
        for (index, stage) in stages.into_iter().enumerate() {
            match stage {
                NextStage::Read(kind) => {
                    read = true;
                    let _ = verify_member(
                        session,
                        start + index as u32,
                        kind,
                        observed_at(),
                        fs,
                        mounts,
                        store,
                    );
                }
                NextStage::Unpaired => {
                    session.update_state(|state| {
                        let _ = state.set_state(start + index as u32, FileState::Unpaired);
                    });
                }
                NextStage::Wait | NextStage::Done => {}
            }
        }
        if !read {
            break;
        }
    }
    session.update_state(|state| {
        let entry = *state
            .discovered
            .groups
            .get(group as usize)
            .ok_or(EvidenceAccessError("duplicate group is missing"))?;
        let (relation, outcome) = {
            let evidence = SpillEvidence {
                session: state,
                start: entry.start as usize,
            };
            let comparator = ExactBlake3;
            let relation = comparator.relate(entry.size, &evidence, entry.len as usize)?;
            let outcome = comparator.outcome(&evidence, entry.len as usize, &relation, true)?;
            (relation, outcome)
        };
        for index in relation.distinct {
            state.discovered.slots[entry.start as usize + index].set_state(FileState::Distinct);
        }
        for subgroup in relation.subgroups {
            for index in subgroup {
                state.discovered.slots[entry.start as usize + index]
                    .set_state(FileState::Confirmed);
            }
        }
        Ok(outcome)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseMode {
    WaitAndRefresh,
    FailFast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicationMode {
    InteractiveRetry,
    RetryOnceThenFail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub cloud: CloudFiles,
    pub careful: bool,
    pub internal: Option<bool>,
    pub auto_on_open: bool,
    pub interactive_cloud: bool,
    pub lease: LeaseMode,
    pub publication: PublicationMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    None,
    User,
    Careful,
    External,
    Scan,
    Lease,
    StorageBlocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Verify(u32),
    ToggleAuto,
    Start,
    CarefulChanged(bool),
    Switch {
        generation: u64,
        session: SessionHandle,
        policy: Policy,
    },
    CloudAnswer {
        generation: u64,
        request: u64,
        allow: bool,
    },
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Progress {
        generation: u64,
        member: u32,
        kind: EvidenceKind,
        done: u64,
        total: u64,
    },
    State {
        generation: u64,
        member: u32,
        state: FileState,
        reason: Option<FailureReason>,
    },
    AskCloud {
        generation: u64,
        request: u64,
        group: u32,
        count: u32,
        bytes: u64,
        free: u64,
    },
    Downloaded {
        generation: u64,
        member: u32,
        bytes: u64,
    },
    AutoWaiting {
        generation: u64,
        reason: WaitReason,
    },
    Published {
        disk: String,
        generation: u64,
        pending: usize,
        failed: bool,
    },
    LeaseBusy {
        generation: u64,
        pid: Option<u32>,
    },
    Finished {
        generation: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerExit {
    Finished,
    Cancelled,
    LeaseBusy(Option<u32>),
    PublicationFailed(usize),
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudScope {
    Group(u32),
    AllAutomaticGroups,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudPreflight {
    pub count: u32,
    pub logical_bytes: u64,
    pub minimum_free: u64,
    pub refused: u32,
    members: Vec<(u32, std::path::PathBuf, u64)>,
}

const CLOUD_MARGIN: u64 = 2 * 1024 * 1024 * 1024;
type CloudMember = (u32, std::path::PathBuf, u64);
type CapacityDomain = (u64, u64, u64, Vec<CloudMember>);

fn member_target(
    session: &SessionHandle,
    member: u32,
    mounts: &dyn Mounts,
    store: &Store,
) -> Result<(ResolvedLivePath, IdentityKey), FileState> {
    let target = session.read_state(|state| {
        let slot = state
            .discovered
            .slots
            .get(member as usize)
            .ok_or(FileState::Replaced)?;
        let (path, key) = state
            .discovered
            .spill
            .read_member(slot.path_off(), &state.discovered.volumes)
            .map_err(|_| FileState::ReadError)?;
        let key = key.ok_or(FileState::UnsupportedEvidence)?;
        let binding = state
            .discovered
            .volumes
            .iter()
            .flatten()
            .find(|binding| binding.key == key.volume)
            .cloned()
            .ok_or(FileState::UnsupportedEvidence)?;
        Ok::<_, FileState>((state.discovered.meta.clone(), binding, path, key))
    })?;
    let resolved = live_path(store, &target.0, &target.1, &target.2, mounts)?;
    Ok((resolved, target.3))
}

/// Resolves all cloud-only members first and checks aggregate space by shared
/// capacity domain. No download or content open occurs during preflight.
pub fn preflight_cloud(
    session: &SessionHandle,
    scope: CloudScope,
    fs: &dyn LiveFs,
    mounts: &dyn Mounts,
    store: &Store,
) -> Result<CloudPreflight, FileState> {
    let members = session.read_state(|state| {
        let groups: Vec<u32> = match scope {
            CloudScope::Group(group) => vec![group],
            CloudScope::AllAutomaticGroups => (0..state.discovered.groups.len() as u32).collect(),
        };
        groups
            .into_iter()
            .flat_map(|group| {
                state
                    .discovered
                    .groups
                    .get(group as usize)
                    .map(|entry| (entry.start..entry.start + entry.len).collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
    });
    let mut domains: HashMap<String, CapacityDomain> = HashMap::new();
    for member in members {
        let Ok((resolved, key)) = member_target(session, member, mounts, store) else {
            continue;
        };
        let Ok(stat) = fs.lstat(&resolved.path) else {
            continue;
        };
        if !stat.dataless {
            continue;
        }
        let space = fs.space(&resolved.path).map_err(|_| FileState::ReadError)?;
        let domain = domains
            .entry(space.domain)
            .or_insert_with(|| (space.free, space.capacity, 0, Vec::new()));
        domain.0 = domain.0.min(space.free);
        domain.1 = domain.1.max(space.capacity);
        domain.2 = domain.2.saturating_add(key.size);
        domain.3.push((member, resolved.path, key.size));
    }
    let mut result = CloudPreflight::default();
    for (_, (free, capacity, bytes, members)) in domains {
        let margin = CLOUD_MARGIN.max(capacity / 50);
        if free < bytes.saturating_add(margin) {
            result.refused += members.len() as u32;
            session.update_state(|state| {
                for (member, _, _) in &members {
                    let _ = state.set_failure(
                        *member,
                        FileState::NotLocal,
                        FailureReason::InsufficientSpace,
                    );
                }
            });
            continue;
        }
        result.minimum_free = if result.minimum_free == 0 {
            free
        } else {
            result.minimum_free.min(free)
        };
        result.count += members.len() as u32;
        result.logical_bytes = result.logical_bytes.saturating_add(bytes);
        result.members.extend(members);
    }
    Ok(result)
}

fn materialize(
    session: &SessionHandle,
    preflight: CloudPreflight,
    fs: &dyn LiveFs,
    events: &Sender<Event>,
    generation: u64,
    should_stop: &mut dyn FnMut() -> bool,
) -> bool {
    for (member, path, bytes) in preflight.members {
        let enough_space = fs.space(&path).is_ok_and(|space| {
            let margin = CLOUD_MARGIN.max(space.capacity / 50);
            space.free >= bytes.saturating_add(margin)
        });
        if !enough_space {
            session.update_state(|state| {
                let _ = state.set_failure(
                    member,
                    FileState::NotLocal,
                    FailureReason::InsufficientSpace,
                );
            });
            let _ = events.send(Event::State {
                generation,
                member,
                state: FileState::NotLocal,
                reason: Some(FailureReason::InsufficientSpace),
            });
            continue;
        }
        session.update_state(|state| {
            let _ = state.set_state(member, FileState::Downloading);
        });
        if let Err(error) = fs.start_download(&path) {
            let reason = match error {
                DownloadError::NotUbiquitous | DownloadError::Failed(_) => {
                    FailureReason::DownloadUnsupported
                }
            };
            session.update_state(|state| {
                let _ = state.set_failure(member, FileState::NotLocal, reason);
            });
            let _ = events.send(Event::State {
                generation,
                member,
                state: FileState::NotLocal,
                reason: Some(reason),
            });
            continue;
        }
        let mut deadline =
            Instant::now() + Duration::from_secs(120 + bytes.saturating_add(999_999) / 1_000_000);
        let mut last_percent = None;
        loop {
            if should_stop() {
                session.update_state(|state| {
                    let _ =
                        state.set_failure(member, FileState::NotLocal, FailureReason::Cancelled);
                });
                let _ = events.send(Event::State {
                    generation,
                    member,
                    state: FileState::NotLocal,
                    reason: Some(FailureReason::Cancelled),
                });
                return false;
            }
            match fs.download_progress(&path) {
                Ok(DownloadProgress::Local) => {
                    session.update_state(|state| {
                        state.downloaded_count += 1;
                        state.downloaded_logical_bytes =
                            state.downloaded_logical_bytes.saturating_add(bytes);
                        let _ = state.set_state(member, FileState::Unverified);
                    });
                    let _ = events.send(Event::Downloaded {
                        generation,
                        member,
                        bytes,
                    });
                    break;
                }
                Ok(DownloadProgress::Pending { percent }) if Instant::now() < deadline => {
                    if percent.is_some() && percent != last_percent {
                        last_percent = percent;
                        deadline = Instant::now() + Duration::from_secs(120);
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                _ => {
                    session.update_state(|state| {
                        let _ = state.set_failure(
                            member,
                            FileState::NotLocal,
                            FailureReason::DownloadTimeout,
                        );
                    });
                    let _ = events.send(Event::State {
                        generation,
                        member,
                        state: FileState::NotLocal,
                        reason: Some(FailureReason::DownloadTimeout),
                    });
                    break;
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupRun {
    Done,
    Paused,
    Cancelled,
}

fn verify_member_controlled(
    session: &SessionHandle,
    member: u32,
    kind: EvidenceKind,
    fs: &dyn LiveFs,
    mounts: &dyn Mounts,
    store: &Store,
    ctl: &mut dyn FnMut(u64, u64) -> ReadControl,
) -> GroupRun {
    let (resolved, key) = match member_target(session, member, mounts, store) {
        Ok(target) => target,
        Err(file_state) => {
            session.update_state(|state| {
                let _ = state.set_state(member, file_state);
            });
            return GroupRun::Done;
        }
    };
    let before = match fs.lstat(&resolved.path) {
        Ok(stat) => stat,
        Err(_) => {
            session.update_state(|state| {
                let _ = state.set_state(member, FileState::Missing);
            });
            return GroupRun::Done;
        }
    };
    if before.dataless {
        session.update_state(|state| {
            let _ = state.set_state(member, FileState::NotLocal);
        });
        return GroupRun::Done;
    }
    if let Err(file_state) = check_snapshot(&before, &key, &resolved) {
        session.update_state(|state| {
            let _ = state.set_state(member, file_state);
        });
        return GroupRun::Done;
    }
    let handle = match fs.open_local_nofollow(&resolved.path) {
        Ok(handle) => handle,
        Err(OpenError::Dataless) => {
            session.update_state(|state| {
                let _ = state.set_state(member, FileState::NotLocal);
            });
            return GroupRun::Done;
        }
        Err(OpenError::Symlink) => {
            session.update_state(|state| {
                let _ = state.set_state(member, FileState::NonRegular);
            });
            return GroupRun::Done;
        }
        Err(OpenError::Unsupported) => {
            session.update_state(|state| {
                let _ = state.set_state(member, FileState::UnsupportedEvidence);
            });
            return GroupRun::Done;
        }
        Err(OpenError::Failed(error)) => {
            let file_state = if error.kind() == std::io::ErrorKind::PermissionDenied {
                FileState::PermissionDenied
            } else {
                FileState::ReadError
            };
            session.update_state(|state| {
                let _ = state.set_state(member, file_state);
            });
            return GroupRun::Done;
        }
    };
    let opened = match handle.stat() {
        Ok(stat) => stat,
        Err(_) => return GroupRun::Done,
    };
    if check_snapshot(&opened, &key, &resolved).is_err()
        || !matches!(handle.volume_key(), Ok(Some(ref volume)) if *volume == resolved.volume)
    {
        session.update_state(|state| {
            let _ = state.set_state(member, FileState::Replaced);
        });
        return GroupRun::Done;
    }
    if !same_live_fingerprint(&before, &opened, fs.change_precise()) {
        session.update_state(|state| {
            let _ = state.set_state(member, FileState::ChangedSinceScan);
        });
        return GroupRun::Done;
    }
    session.update_state(|state| {
        let _ = state.set_state(member, FileState::Reading(kind));
    });
    let read = read_digest_controlled(&*handle, key.size, kind, &mut |done| ctl(done, key.size));
    let result = match read {
        ControlledRead::Done(digest) => {
            let after = match handle.stat() {
                Ok(stat) => stat,
                Err(_) => {
                    session.update_state(|state| {
                        let _ = state.set_state(member, FileState::ReadError);
                    });
                    return GroupRun::Done;
                }
            };
            if let Err(file_state) = check_snapshot(&after, &key, &resolved) {
                session.update_state(|state| {
                    let _ = state.set_state(member, file_state);
                });
                return GroupRun::Done;
            }
            if !same_live_fingerprint(&opened, &after, fs.change_precise()) {
                session.update_state(|state| {
                    let _ = state.set_state(member, FileState::ChangedSinceScan);
                });
                return GroupRun::Done;
            }
            session.update_state(|state| {
                let observed_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs() as i64)
                    .unwrap_or(0);
                if state.record_evidence(member, digest, observed_at).is_ok() {
                    let _ = state.set_state(member, FileState::Unverified);
                } else {
                    let _ = state.set_state(member, FileState::ReadError);
                }
            });
            GroupRun::Done
        }
        ControlledRead::Paused => {
            session.update_state(|state| {
                let _ = state.set_state(member, FileState::Unverified);
            });
            GroupRun::Paused
        }
        ControlledRead::Cancelled => {
            session.update_state(|state| {
                let _ = state.set_failure(member, FileState::NotLocal, FailureReason::Cancelled);
            });
            GroupRun::Cancelled
        }
        ControlledRead::Failed(file_state) => {
            session.update_state(|state| {
                let _ = state.set_state(member, file_state);
            });
            GroupRun::Done
        }
    };
    drop(handle);
    result
}

fn verify_group_controlled(
    session: &SessionHandle,
    group: u32,
    fs: &dyn LiveFs,
    mounts: &dyn Mounts,
    store: &Store,
    ctl: &mut dyn FnMut(u32, EvidenceKind, u64, u64) -> ReadControl,
) -> Result<GroupRun, EvidenceAccessError> {
    loop {
        let (start, stages) = session.read_state(|state| {
            let start = state
                .discovered
                .groups
                .get(group as usize)
                .ok_or(EvidenceAccessError("duplicate group is missing"))?
                .start;
            state.group_stages(group).map(|stages| (start, stages))
        })?;
        let mut read_any = false;
        for (index, stage) in stages.into_iter().enumerate() {
            match stage {
                NextStage::Read(kind) => {
                    read_any = true;
                    let member = start + index as u32;
                    let run = verify_member_controlled(
                        session,
                        member,
                        kind,
                        fs,
                        mounts,
                        store,
                        &mut |done, total| ctl(member, kind, done, total),
                    );
                    if run != GroupRun::Done {
                        return Ok(run);
                    }
                }
                NextStage::Unpaired => session.update_state(|state| {
                    let _ = state.set_state(start + index as u32, FileState::Unpaired);
                }),
                NextStage::Wait | NextStage::Done => {}
            }
        }
        if !read_any {
            break;
        }
    }
    // Reuse the relation/final-state pass; it performs no live I/O now.
    let _ = verify_group(session, group, &|| 0, fs, mounts, store)?;
    Ok(GroupRun::Done)
}

/// Runs the shared single-stream scheduler. The lease is independent from the
/// store writer lock; publication failures block further reads.
#[allow(clippy::too_many_arguments)]
pub fn run_worker(
    mut generation: u64,
    mut session: SessionHandle,
    fs: Arc<dyn LiveFs>,
    mounts: Arc<dyn Mounts>,
    store: Store,
    mut policy: Policy,
    requests: Receiver<Request>,
    events: Sender<Event>,
    scan_busy: &(dyn Fn() -> bool + Sync),
) -> WorkerExit {
    diskdrift_platform::lower_thread_priority();
    let mut last_refresh = Instant::now()
        .checked_sub(Duration::from_secs(5))
        .unwrap_or_else(Instant::now);
    let _lease = loop {
        match store.verification_lease() {
            Ok(LeaseAttempt::Held(held)) => {
                break held;
            }
            Ok(LeaseAttempt::Busy { pid }) => {
                let _ = events.send(Event::LeaseBusy { generation, pid });
                if policy.lease == LeaseMode::FailFast {
                    return WorkerExit::LeaseBusy(pid);
                }
                if last_refresh.elapsed() >= Duration::from_secs(5) {
                    let _ = refresh_committed(&session, &store);
                    last_refresh = Instant::now();
                }
                match requests.recv_timeout(Duration::from_millis(250)) {
                    Ok(Request::Stop) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        return WorkerExit::Cancelled;
                    }
                    Ok(Request::Switch {
                        generation: next,
                        session: next_session,
                        policy: next_policy,
                    }) => {
                        generation = next;
                        session = next_session;
                        policy = next_policy;
                    }
                    _ => {}
                }
            }
            Err(_) => return WorkerExit::Failed,
        }
    };
    // This is the user's/default intent. Careful mode suppresses it temporarily
    // rather than erasing it, so turning careful mode off restores the intent.
    let mut automatic = policy.auto_on_open && policy.internal != Some(false);
    let mut stopped = false;
    let mut pending_group = None;
    let mut next_cloud_request = 1u64;
    let mut finished_sent = false;
    let mut publication_blocked = false;
    let mut pending_publications: VecDeque<(u64, SessionHandle)> = VecDeque::new();
    'worker: loop {
        loop {
            match requests.try_recv() {
                Ok(Request::Verify(group)) => session.update_state(|state| {
                    if !state.manual.contains(&group) {
                        state.manual.push_back(group);
                    }
                }),
                Ok(Request::ToggleAuto) => {
                    automatic = !automatic;
                    finished_sent = false;
                }
                Ok(Request::Start) => {
                    automatic = true;
                    finished_sent = false;
                }
                Ok(Request::CarefulChanged(on)) => policy.careful = on,
                Ok(Request::Switch {
                    generation: next,
                    session: next_session,
                    policy: next_policy,
                }) => {
                    if pending_count(&session) != 0 {
                        pending_publications.push_back((generation, session.clone()));
                    }
                    generation = next;
                    session = next_session;
                    policy = next_policy;
                    automatic = policy.auto_on_open && policy.internal != Some(false);
                    pending_group = None;
                    finished_sent = false;
                    publication_blocked = false;
                }
                Ok(Request::CloudAnswer { .. }) => {}
                Ok(Request::Stop) | Err(TryRecvError::Disconnected) => {
                    stopped = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if stopped {
            break;
        }
        while let Some((source_generation, source)) = pending_publications.front() {
            match publish_pending_inner(source, &store, true) {
                Ok(_) => {
                    publish_event(&events, *source_generation, source, false);
                    pending_publications.pop_front();
                }
                Err(_) => {
                    publish_event(&events, *source_generation, source, true);
                    publication_blocked = true;
                    break;
                }
            }
        }
        if publication_blocked {
            let _ = events.send(Event::AutoWaiting {
                generation,
                reason: WaitReason::StorageBlocked,
            });
            let request = match requests.recv_timeout(Duration::from_millis(100)) {
                Ok(request) => request,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            };
            if request == Request::Stop {
                break;
            }
            if let Request::Switch {
                generation: next,
                session: next_session,
                policy: next_policy,
            } = request
            {
                if pending_count(&session) != 0 {
                    pending_publications.push_back((generation, session.clone()));
                }
                generation = next;
                session = next_session;
                policy = next_policy;
                automatic = policy.auto_on_open && policy.internal != Some(false);
                pending_group = None;
                finished_sent = false;
                publication_blocked = !pending_publications.is_empty();
                continue;
            }
            let retry = if let Some((_, source)) = pending_publications.front() {
                publish_pending_inner(source, &store, true)
            } else {
                publish_pending_inner(&session, &store, true)
            };
            if retry.is_err() {
                continue;
            }
            if !pending_publications.is_empty() {
                pending_publications.pop_front();
            }
            publication_blocked = false;
            match request {
                Request::Verify(group) => session.update_state(|state| {
                    if !state.manual.contains(&group) {
                        state.manual.push_back(group);
                    }
                }),
                Request::ToggleAuto => automatic = !automatic,
                Request::Start => automatic = true,
                Request::CarefulChanged(on) => policy.careful = on,
                Request::Switch { .. } => unreachable!("switch handled before publication retry"),
                Request::CloudAnswer { .. } | Request::Stop => {}
            }
            continue;
        }
        let has_manual = session.read_state(|state| !state.manual.is_empty());
        let waiting = if pending_group.is_some() && !automatic && !has_manual {
            Some(WaitReason::User)
        } else if policy.careful && !has_manual {
            Some(WaitReason::Careful)
        } else if scan_busy() || store.is_busy() {
            Some(WaitReason::Scan)
        } else if !automatic
            && !has_manual
            && policy.internal == Some(false)
            && pending_group.is_none()
        {
            Some(WaitReason::External)
        } else {
            None
        };
        if let Some(reason) = waiting {
            let _ = events.send(Event::AutoWaiting { generation, reason });
            match requests.recv_timeout(Duration::from_millis(100)) {
                Ok(Request::Stop) => break,
                Ok(Request::ToggleAuto) => automatic = !automatic,
                Ok(Request::Start) => automatic = true,
                Ok(Request::CarefulChanged(on)) => policy.careful = on,
                Ok(Request::Verify(group)) => session.update_state(|state| {
                    if !state.manual.contains(&group) {
                        state.manual.push_back(group);
                    }
                }),
                Ok(Request::Switch {
                    generation: next,
                    session: next_session,
                    policy: next_policy,
                }) => {
                    if pending_count(&session) != 0 {
                        pending_publications.push_back((generation, session.clone()));
                    }
                    generation = next;
                    session = next_session;
                    policy = next_policy;
                    automatic = policy.auto_on_open && policy.internal != Some(false);
                    pending_group = None;
                    finished_sent = false;
                }
                Ok(Request::CloudAnswer { .. }) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            }
            continue;
        }
        let selected =
            session.update_state(|state| state.manual.pop_front().map(|group| (group, true)));
        let selected = selected.or_else(|| pending_group.take().map(|group| (group, false)));
        let selected = selected.or_else(|| {
            session.update_state(|state| {
                if automatic && (state.automatic_cursor as usize) < state.discovered.groups.len() {
                    let group = state.automatic_cursor;
                    state.automatic_cursor += 1;
                    Some((group, false))
                } else {
                    None
                }
            })
        });
        let Some((group, manual_run)) = selected else {
            if !finished_sent {
                let _ = events.send(Event::Finished { generation });
                finished_sent = true;
            }
            if policy.lease == LeaseMode::FailFast {
                break;
            }
            match requests.recv_timeout(Duration::from_millis(100)) {
                Ok(Request::Stop) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Ok(Request::Verify(group)) => session.update_state(|state| {
                    if !state.manual.contains(&group) {
                        state.manual.push_back(group);
                    }
                }),
                Ok(Request::ToggleAuto) => automatic = !automatic,
                Ok(Request::Start) => automatic = true,
                Ok(Request::CarefulChanged(on)) => policy.careful = on,
                Ok(Request::Switch {
                    generation: next,
                    session: next_session,
                    policy: next_policy,
                }) => {
                    if pending_count(&session) != 0 {
                        pending_publications.push_back((generation, session.clone()));
                    }
                    generation = next;
                    session = next_session;
                    policy = next_policy;
                    automatic = policy.auto_on_open && policy.internal != Some(false);
                    pending_group = None;
                }
                Ok(Request::CloudAnswer { .. })
                | Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            }
            finished_sent = false;
            continue;
        };
        finished_sent = false;
        let preflight = preflight_cloud(
            &session,
            CloudScope::Group(group),
            fs.as_ref(),
            mounts.as_ref(),
            &store,
        )
        .unwrap_or_default();
        let mut allow_cloud = policy.cloud == CloudFiles::Download;
        if preflight.count > 0 && policy.cloud == CloudFiles::Ask && policy.interactive_cloud {
            let request = next_cloud_request;
            let mut requested_switch = None;
            next_cloud_request = next_cloud_request.wrapping_add(1);
            let _ = events.send(Event::AskCloud {
                generation,
                request,
                group,
                count: preflight.count,
                bytes: preflight.logical_bytes,
                free: preflight.minimum_free,
            });
            loop {
                match requests.recv() {
                    Ok(Request::CloudAnswer {
                        generation: answer_generation,
                        request: answer_request,
                        allow,
                    }) if answer_generation == generation && answer_request == request => {
                        allow_cloud = allow;
                        break;
                    }
                    Ok(Request::Stop) | Err(_) => {
                        stopped = true;
                        break;
                    }
                    Ok(Request::Switch {
                        generation,
                        session,
                        policy,
                    }) => {
                        requested_switch = Some((generation, session, policy));
                        break;
                    }
                    _ => {}
                }
            }
            if let Some((next, next_session, next_policy)) = requested_switch {
                if pending_count(&session) != 0 {
                    pending_publications.push_back((generation, session.clone()));
                }
                generation = next;
                session = next_session;
                policy = next_policy;
                automatic = policy.auto_on_open && policy.internal != Some(false);
                pending_group = None;
                continue 'worker;
            }
        }
        if allow_cloud {
            let mut requested_switch = None;
            let mut stop_check = || match requests.try_recv() {
                Ok(Request::Switch {
                    generation,
                    session,
                    policy,
                }) => {
                    requested_switch = Some((generation, session, policy));
                    true
                }
                Ok(Request::Stop) | Err(TryRecvError::Disconnected) => true,
                _ => false,
            };
            if !materialize(
                &session,
                preflight,
                fs.as_ref(),
                &events,
                generation,
                &mut stop_check,
            ) {
                if let Some((next, next_session, next_policy)) = requested_switch {
                    if pending_count(&session) != 0 {
                        pending_publications.push_back((generation, session.clone()));
                    }
                    generation = next;
                    session = next_session;
                    policy = next_policy;
                    automatic = policy.auto_on_open && policy.internal != Some(false);
                    pending_group = None;
                    continue;
                }
                stopped = true;
            }
        } else if preflight.count > 0 {
            session.update_state(|state| {
                for (member, _, _) in &preflight.members {
                    let _ = state.set_failure(
                        *member,
                        FileState::NotLocal,
                        FailureReason::CloudSkipped,
                    );
                }
            });
        }
        if stopped {
            break;
        }
        let mut requested_switch = None;
        let mut stop_requested = false;
        let run = verify_group_controlled(
            &session,
            group,
            fs.as_ref(),
            mounts.as_ref(),
            &store,
            &mut |member, kind, done, total| {
                let _ = events.send(Event::Progress {
                    generation,
                    member,
                    kind,
                    done,
                    total,
                });
                if scan_busy() || store.is_busy() {
                    return ReadControl::Pause;
                }
                loop {
                    match requests.try_recv() {
                        Ok(Request::Stop) | Err(TryRecvError::Disconnected) => {
                            stop_requested = true;
                            return ReadControl::Cancel;
                        }
                        Ok(Request::ToggleAuto) => {
                            automatic = false;
                            return ReadControl::Pause;
                        }
                        Ok(Request::CarefulChanged(on)) => {
                            policy.careful = on;
                            if on {
                                return ReadControl::Pause;
                            }
                        }
                        Ok(Request::Verify(requested)) => {
                            session.update_state(|state| {
                                if !state.manual.contains(&requested) {
                                    state.manual.push_back(requested);
                                }
                            });
                            if !manual_run || requested != group {
                                return ReadControl::Pause;
                            }
                        }
                        Ok(Request::Start) => automatic = true,
                        Ok(Request::Switch {
                            generation,
                            session,
                            policy,
                        }) => {
                            requested_switch = Some((generation, session, policy));
                            return ReadControl::Cancel;
                        }
                        Ok(Request::CloudAnswer { .. }) => {}
                        Err(TryRecvError::Empty) => break,
                    }
                }
                ReadControl::Continue
            },
        )
        .unwrap_or(GroupRun::Cancelled);
        match run {
            GroupRun::Paused => {
                pending_group = Some(group);
                continue;
            }
            GroupRun::Cancelled => {
                if let Some((next, next_session, next_policy)) = requested_switch {
                    if pending_count(&session) != 0 {
                        pending_publications.push_back((generation, session.clone()));
                    }
                    generation = next;
                    session = next_session;
                    policy = next_policy;
                    automatic = policy.auto_on_open && policy.internal != Some(false);
                    pending_group = None;
                    continue;
                }
                stopped = stop_requested;
                if stopped {
                    break;
                }
                continue;
            }
            GroupRun::Done => {}
        }
        if let Err(error) = publish_pending_inner(&session, &store, true) {
            let pending = pending_count(&session);
            let disk =
                session.read_state(|state| state.discovered.meta.disk.clone().unwrap_or_default());
            let _ = events.send(Event::Published {
                disk,
                generation,
                pending,
                failed: true,
            });
            if policy.publication == PublicationMode::RetryOnceThenFail
                && publish_pending_inner(&session, &store, true).is_err()
            {
                let _ = error;
                return WorkerExit::PublicationFailed(pending);
            }
            if policy.publication == PublicationMode::InteractiveRetry {
                publication_blocked = true;
            }
        }
    }
    let flush_deadline = Instant::now() + Duration::from_secs(2);
    while let Some((source_generation, source)) = pending_publications.front() {
        if publish_pending_inner(source, &store, true).is_ok() {
            publish_event(&events, *source_generation, source, false);
            pending_publications.pop_front();
        } else if Instant::now() >= flush_deadline {
            publish_event(&events, *source_generation, source, true);
            break;
        } else {
            std::thread::yield_now();
        }
    }
    if stopped {
        WorkerExit::Cancelled
    } else {
        WorkerExit::Finished
    }
}

#[cfg(test)]
mod tests {
    use super::{schedule_group, verified_read};
    use crate::duplicates::live_path::ResolvedLivePath;
    use diskdrift_core::duplicates::comparator::{
        EvidenceAccess, EvidenceAccessError, FileState, MemberView, NextStage,
    };
    use diskdrift_core::duplicates::identity::{IdentityKey, VolumeKey};
    use diskdrift_core::record::{FileId, FileIdScheme, FileIdScope, Kind, TimestampResolution};
    use diskdrift_platform::live::{
        DownloadError, DownloadProgress, LiveFs, LiveHandle, LiveStat, OpenError, VolumeSpace,
    };
    use std::io;
    use std::path::Path;

    struct Fixture {
        members: Vec<MemberView>,
        samples: Vec<Option<[u8; 16]>>,
    }

    impl EvidenceAccess for Fixture {
        fn member(&self, index: usize) -> MemberView {
            self.members[index]
        }
        fn sample_digest(&self, index: usize) -> Result<Option<[u8; 16]>, EvidenceAccessError> {
            Ok(self.samples[index])
        }
        fn full_digest(&self, _: usize) -> Result<Option<[u8; 32]>, EvidenceAccessError> {
            Ok(None)
        }
    }

    #[test]
    fn only_matching_samples_progress_to_full_reads() {
        let fixture = Fixture {
            members: vec![
                MemberView {
                    state: FileState::Unverified,
                    sample: Some(1),
                    full: None,
                },
                MemberView {
                    state: FileState::Unverified,
                    sample: Some(1),
                    full: None,
                },
                MemberView {
                    state: FileState::Unverified,
                    sample: Some(2),
                    full: None,
                },
            ],
            samples: vec![Some([1; 16]), Some([1; 16]), Some([2; 16])],
        };
        assert_eq!(
            schedule_group(1_000_000, &fixture, 3).unwrap(),
            vec![
                NextStage::Read(diskdrift_core::duplicates::comparator::EvidenceKind::Full1),
                NextStage::Read(diskdrift_core::duplicates::comparator::EvidenceKind::Full1),
                NextStage::Done,
            ]
        );
    }

    #[derive(Clone)]
    struct Handle {
        stat: LiveStat,
        volume: VolumeKey,
    }

    impl LiveHandle for Handle {
        fn stat(&self) -> io::Result<LiveStat> {
            Ok(self.stat)
        }
        fn volume_key(&self) -> io::Result<Option<VolumeKey>> {
            Ok(Some(self.volume.clone()))
        }
        fn read_at(&self, _: u64, _: &mut [u8]) -> io::Result<usize> {
            panic!("a mismatched volume must be rejected before reading")
        }
    }

    struct Fs(Handle);

    impl LiveFs for Fs {
        fn lstat(&self, _: &Path) -> io::Result<LiveStat> {
            Ok(self.0.stat)
        }
        fn open_local_nofollow(&self, _: &Path) -> Result<Box<dyn LiveHandle>, OpenError> {
            Ok(Box::new(self.0.clone()))
        }
        fn space(&self, _: &Path) -> io::Result<VolumeSpace> {
            unreachable!()
        }
        fn start_download(&self, _: &Path) -> Result<(), DownloadError> {
            unreachable!()
        }
        fn download_progress(&self, _: &Path) -> io::Result<DownloadProgress> {
            unreachable!()
        }
        fn is_internal(&self, _: &Path) -> Option<bool> {
            None
        }
        fn change_precise(&self) -> bool {
            true
        }
    }

    #[test]
    fn open_handle_on_wrong_exact_volume_is_replaced() {
        let key = IdentityKey {
            volume: VolumeKey(vec![1]),
            scheme: FileIdScheme::PosixInode64,
            scope: FileIdScope::Volume,
            file_id: FileId { low: 7, high: 0 },
            size: 1,
            mtime: 2,
            mtime_nanos: 0,
            precision: TimestampResolution::Seconds,
            btime: None,
        };
        let stat = LiveStat {
            dev: 3,
            file_id: key.file_id,
            scheme: key.scheme,
            scope: key.scope,
            kind: Kind::File,
            size: key.size,
            mtime: key.mtime,
            mtime_nanos: 0,
            btime: None,
            ctime: 0,
            ctime_nanos: 0,
            dataless: false,
        };
        let fs = Fs(Handle {
            stat,
            volume: VolumeKey(vec![2]),
        });
        assert_eq!(
            verified_read(
                &fs,
                &ResolvedLivePath {
                    path: "/unused".into(),
                    volume: key.volume.clone(),
                    mount_dev: 3,
                },
                &key,
                diskdrift_core::duplicates::comparator::EvidenceKind::Full1,
            ),
            Err(FileState::Replaced)
        );
    }
}
