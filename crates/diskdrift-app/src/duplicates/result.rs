//! Lightweight duplicate-candidate result DTOs shared by CLI and TUI.

use super::discover::Discovered;
use super::discover::VolumeBinding;
use super::spill::{MemberSlot, SpillReader};
use super::worker::SessionHandle;
use diskdrift_core::duplicates::comparator::{
    Comparator, EvidenceAccess, EvidenceAccessError, ExactBlake3, FileState, MemberView, Outcome,
};
use diskdrift_core::duplicates::group::GroupEntry;
use diskdrift_core::native::NativePath;
use std::io::{self, Write};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateSummary {
    pub snapshot: u64,
    pub candidate_group_count: usize,
    pub candidate_object_count: usize,
    pub groups: Vec<CandidateGroup>,
}

/// Lightweight verified result view. Full evidence remains in the spill; this
/// view is deliberately just the outcome and member work states needed by CLI
/// and TUI presentation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationSummary {
    pub snapshot: u64,
    pub groups_complete: bool,
    pub confirmed_group_count: usize,
    pub rejected_group_count: usize,
    pub incomplete_group_count: usize,
    pub groups: Vec<VerificationGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationGroup {
    pub size: u64,
    pub objects: u32,
    pub outcome: &'static str,
    pub duplicate_logical_bytes: u64,
    pub members: Vec<VerificationMember>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationMember {
    pub path: NativePath,
    pub state: &'static str,
}

impl VerificationSummary {
    pub fn read(session: &SessionHandle, groups_complete: bool) -> io::Result<Self> {
        session.read_state(|session| {
            let mut confirmed_group_count = 0;
            let mut rejected_group_count = 0;
            let mut incomplete_group_count = 0;
            let mut groups = Vec::with_capacity(session.discovered.groups.len());
            for (index, group) in session.discovered.groups.iter().enumerate() {
                let outcome = session
                    .group_outcome(index as u32, groups_complete)
                    .map_err(|error| io::Error::other(error.0))?;
                match outcome {
                    Outcome::Confirmed | Outcome::PartlyConfirmed | Outcome::Mixed => {
                        confirmed_group_count += 1
                    }
                    Outcome::Rejected => rejected_group_count += 1,
                    Outcome::Incomplete => incomplete_group_count += 1,
                    Outcome::Candidate => {}
                }
                let members = (group.start..group.start + group.len)
                    .map(|member| {
                        let slot = &session.discovered.slots[member as usize];
                        session
                            .discovered
                            .spill
                            .read_member(slot.path_off(), &session.discovered.volumes)
                            .map(|(path, _)| VerificationMember {
                                path,
                                state: state_name(slot.state()),
                            })
                    })
                    .collect::<io::Result<_>>()?;
                let access = SessionEvidence {
                    session,
                    start: group.start as usize,
                };
                use diskdrift_core::duplicates::comparator::{Comparator, ExactBlake3};
                let duplicate_logical_bytes = ExactBlake3
                    .relate(group.size, &access, group.len as usize)
                    .map_err(|error| io::Error::other(error.0))?
                    .subgroups
                    .into_iter()
                    .map(|subgroup| {
                        group
                            .size
                            .saturating_mul(subgroup.len().saturating_sub(1) as u64)
                    })
                    .sum();
                groups.push(VerificationGroup {
                    size: group.size,
                    objects: group.len,
                    outcome: outcome_name(outcome),
                    duplicate_logical_bytes,
                    members,
                });
            }
            Ok(Self {
                snapshot: session.discovered.meta.id,
                groups_complete,
                confirmed_group_count,
                rejected_group_count,
                incomplete_group_count,
                groups,
            })
        })
    }
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Candidate => "candidate",
        Outcome::Confirmed => "confirmed",
        Outcome::PartlyConfirmed => "partly_confirmed",
        Outcome::Mixed => "mixed",
        Outcome::Rejected => "rejected",
        Outcome::Incomplete => "incomplete",
    }
}

struct SessionEvidence<'a> {
    session: &'a super::worker::Session,
    start: usize,
}

impl EvidenceAccess for SessionEvidence<'_> {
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
            .map_err(|_| EvidenceAccessError("spill read"))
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
            .map_err(|_| EvidenceAccessError("spill read"))
    }
}

pub fn state_name(state: FileState) -> &'static str {
    match state {
        FileState::Unverified => "unverified",
        FileState::Queued => "queued",
        FileState::Downloading => "downloading",
        FileState::Reading(_) => "reading",
        FileState::Distinct => "distinct",
        FileState::Confirmed => "confirmed",
        FileState::ConfirmedUnsaved => "confirmed_unsaved",
        FileState::DiskUnavailable => "disk_unavailable",
        FileState::Missing => "missing",
        FileState::Replaced => "replaced",
        FileState::NonRegular => "non_regular",
        FileState::PermissionDenied => "permission_denied",
        FileState::ReadError => "read_error",
        FileState::ChangedSinceScan => "changed_since_scan",
        FileState::NotLocal => "not_local",
        FileState::Unpaired => "unpaired",
        FileState::UnsupportedEvidence => "unsupported_evidence",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trailer {
    pub cancelled: bool,
    pub publication_complete: bool,
    pub output_complete: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct GroupWire {
    size: u64,
    objects: u32,
    outcome: &'static str,
    subgroups: Vec<SubgroupWire>,
    members: Vec<MemberWire>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SubgroupWire {
    members: Vec<u32>,
    duplicate_logical_bytes: u64,
    bytes_label: &'static str,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberWire {
    #[serde(flatten)]
    path: NativePath,
    aliases: Vec<NativePath>,
    aliases_outside_scope: u32,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    evidence: Vec<EvidenceWire>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct EvidenceWire {
    kind: &'static str,
    digest: String,
    prefix: u64,
    content_observed_at: i64,
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

fn reason_name(reason: super::policy::FailureReason) -> &'static str {
    match reason {
        super::policy::FailureReason::InsufficientSpace => "insufficient_space",
        super::policy::FailureReason::CloudSkipped => "cloud_skipped",
        super::policy::FailureReason::DownloadUnsupported => "download_unsupported",
        super::policy::FailureReason::DownloadTimeout => "download_timeout",
        super::policy::FailureReason::Cancelled => "cancelled",
    }
}

fn group_wire(page: &GroupPage, run_attempted_all: bool) -> io::Result<GroupWire> {
    let outcome = page.outcome(run_attempted_all)?;
    let group = page.group;
    let mut members = Vec::with_capacity(group.len as usize);
    for (local, slot) in page.slots.iter().enumerate() {
        let member = group.start + local as u32;
        let (path, _) = page.spill.read_member(slot.path_off(), &page.volumes)?;
        let aliases = page
            .aliases
            .iter()
            .filter(|(owner, _)| *owner == member)
            .map(|(_, offset)| page.spill.read_alias(*offset))
            .collect::<io::Result<Vec<_>>>()?;
        let aliases_outside_scope = page
            .outside_aliases
            .iter()
            .filter(|(owner, _)| *owner == member)
            .map(|(_, count)| *count)
            .sum();
        let evidence = if slot.evidence_off() == 0 {
            super::spill::MemberEvidence::default()
        } else {
            page.spill.read_evidence(slot.evidence_off())?
        };
        let mut evidence_wire = Vec::new();
        if let Some((digest, observed_at)) = evidence.sample {
            evidence_wire.push(EvidenceWire {
                kind: "sample1",
                digest: hex(&digest),
                prefix: slot.view().sample.unwrap_or(0),
                content_observed_at: observed_at,
            });
        }
        if let Some((digest, observed_at)) = evidence.full {
            evidence_wire.push(EvidenceWire {
                kind: "full1",
                digest: hex(&digest),
                prefix: slot.view().full.unwrap_or(0),
                content_observed_at: observed_at,
            });
        }
        members.push(MemberWire {
            path,
            aliases,
            aliases_outside_scope,
            state: state_name(slot.state()),
            error: evidence.reason.map(reason_name),
            evidence: evidence_wire,
        });
    }
    let relation = ExactBlake3
        .relate(group.size, page, group.len as usize)
        .map_err(|error| io::Error::other(error.0))?;
    let subgroups = relation
        .subgroups
        .into_iter()
        .map(|subgroup| SubgroupWire {
            duplicate_logical_bytes: group
                .size
                .saturating_mul(subgroup.len().saturating_sub(1) as u64),
            members: subgroup
                .into_iter()
                .map(|index| group.start + index as u32)
                .collect(),
            bytes_label: "logical duplicate data",
        })
        .collect();
    Ok(GroupWire {
        size: group.size,
        objects: group.len,
        outcome: outcome_name(outcome),
        subgroups,
        members,
    })
}

struct GroupPage {
    group: GroupEntry,
    slots: Vec<MemberSlot>,
    aliases: Vec<(u32, u64)>,
    outside_aliases: Vec<(u32, u32)>,
    volumes: Vec<Option<VolumeBinding>>,
    spill: SpillReader,
}

impl GroupPage {
    fn outcome(&self, run_attempted_all: bool) -> io::Result<Outcome> {
        let relation = ExactBlake3
            .relate(self.group.size, self, self.slots.len())
            .map_err(|error| io::Error::other(error.0))?;
        ExactBlake3
            .outcome(self, self.slots.len(), &relation, run_attempted_all)
            .map_err(|error| io::Error::other(error.0))
    }
}

impl EvidenceAccess for GroupPage {
    fn member(&self, index: usize) -> MemberView {
        self.slots[index].view()
    }

    fn sample_digest(&self, index: usize) -> Result<Option<[u8; 16]>, EvidenceAccessError> {
        let slot = &self.slots[index];
        if slot.evidence_off() == 0 {
            return Ok(None);
        }
        self.spill
            .read_evidence(slot.evidence_off())
            .map(|evidence| evidence.sample.map(|(digest, _)| digest))
            .map_err(|_| EvidenceAccessError("spill read"))
    }

    fn full_digest(&self, index: usize) -> Result<Option<[u8; 32]>, EvidenceAccessError> {
        let slot = &self.slots[index];
        if slot.evidence_off() == 0 {
            return Ok(None);
        }
        self.spill
            .read_evidence(slot.evidence_off())
            .map(|evidence| evidence.full.map(|(digest, _)| digest))
            .map_err(|_| EvidenceAccessError("spill read"))
    }
}

fn group_page(session: &SessionHandle, index: usize) -> io::Result<GroupPage> {
    session.read_state(|state| {
        let group = *state
            .discovered
            .groups
            .get(index)
            .ok_or_else(|| io::Error::other("duplicate group is missing"))?;
        let range = group.start as usize..(group.start + group.len) as usize;
        Ok(GroupPage {
            group,
            slots: state.discovered.slots[range].to_vec(),
            aliases: state
                .discovered
                .aliases
                .iter()
                .filter(|(owner, _)| *owner >= group.start && *owner < group.start + group.len)
                .copied()
                .collect(),
            outside_aliases: state
                .discovered
                .outside_aliases
                .iter()
                .filter(|(owner, _)| *owner >= group.start && *owner < group.start + group.len)
                .copied()
                .collect(),
            volumes: state.discovered.volumes.clone(),
            spill: state.discovered.spill.reader()?,
        })
    })
}

/// Streams a stable JSON object. Each group is serialized independently so the
/// candidate set is never duplicated in memory.
pub fn write_json(
    writer: &mut dyn Write,
    session: &SessionHandle,
    groups_complete: bool,
    run_attempted_all: bool,
    trailer: &Trailer,
) -> io::Result<()> {
    let (snapshot, group_count, object_count, downloaded_count, downloaded_logical_bytes) = session
        .read_state(|state| {
            (
                state.discovered.meta.id,
                state.discovered.groups.len(),
                state.discovered.slots.len(),
                state.downloaded_count,
                state.downloaded_logical_bytes,
            )
        });
    let mut confirmed_subgroup_count = 0usize;
    let mut confirmed_object_count = 0usize;
    let mut rejected_group_count = 0usize;
    let mut incomplete_group_count = 0usize;
    for index in 0..group_count {
        let wire = group_wire(&group_page(session, index)?, run_attempted_all)?;
        confirmed_subgroup_count += wire.subgroups.len();
        confirmed_object_count += wire
            .subgroups
            .iter()
            .map(|subgroup| subgroup.members.len())
            .sum::<usize>();
        match wire.outcome {
            "rejected" => rejected_group_count += 1,
            "incomplete" => incomplete_group_count += 1,
            _ => {}
        }
    }
    write!(
        writer,
        "{{\"comparator\":\"exact-blake3/1\",\"snapshot\":{},\"discoveryState\":\"complete\",\"groupsComplete\":{},\"candidateGroupCount\":{},\"candidateObjectCount\":{},\"confirmedSubgroupCount\":{},\"confirmedObjectCount\":{},\"rejectedGroupCount\":{},\"incompleteGroupCount\":{},\"groups\":[",
        snapshot,
        groups_complete,
        group_count,
        object_count,
        confirmed_subgroup_count,
        confirmed_object_count,
        rejected_group_count,
        incomplete_group_count
    )?;
    for index in 0..group_count {
        if index != 0 {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(
            &mut *writer,
            &group_wire(&group_page(session, index)?, run_attempted_all)?,
        )?;
    }
    writeln!(
        writer,
        "],\"cancelled\":{},\"publicationComplete\":{},\"downloadedCount\":{},\"downloadedLogicalBytes\":{},\"outputComplete\":{}}}",
        trailer.cancelled,
        trailer.publication_complete,
        downloaded_count,
        downloaded_logical_bytes,
        trailer.output_complete
    )
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateGroup {
    pub size: u64,
    pub objects: u32,
    pub members: Vec<NativePath>,
}

impl CandidateSummary {
    pub fn read(discovered: &Discovered) -> io::Result<Self> {
        Ok(Self {
            snapshot: discovered.meta.id,
            candidate_group_count: discovered.groups.len(),
            candidate_object_count: discovered.slots.len(),
            groups: discovered
                .groups
                .iter()
                .map(|group| {
                    Ok(CandidateGroup {
                        size: group.size,
                        objects: group.len,
                        members: (group.start..group.start + group.len)
                            .map(|slot| {
                                discovered
                                    .spill
                                    .read_member(
                                        discovered.slots[slot as usize].path_off(),
                                        &discovered.volumes,
                                    )
                                    .map(|(path, _)| path)
                            })
                            .collect::<io::Result<_>>()?,
                    })
                })
                .collect::<io::Result<_>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duplicates::spill::Spill;
    use crate::duplicates::worker::Session;
    use diskdrift_core::native::NativeRoot;
    use diskdrift_core::testutil::TestDir;
    use diskdrift_storage::{
        ScanOptions, SnapshotMeta, Status, VolumeIdentity, meta::META_FORMAT_VERSION,
    };

    fn session(name: &str) -> (TestDir, SessionHandle) {
        let temp = TestDir::new(name);
        let mut spill = Spill::create(temp.path()).unwrap();
        spill.finish().unwrap();
        let discovered = Discovered {
            meta: SnapshotMeta {
                format_version: META_FORMAT_VERSION,
                id: 7,
                name: "result".into(),
                root: "/r".into(),
                root_native: Some(NativeRoot::posix(b"/r".to_vec())),
                disk: None,
                root_in_volume: None,
                root_in_volume_native: None,
                status: Status::Completed,
                started_at: "2026-01-01T00:00:00Z".into(),
                finished_at: Some("2026-01-01T00:00:01Z".into()),
                volume: VolumeIdentity::default(),
                volumes: Vec::new(),
                options: ScanOptions::default(),
                space_before: None,
                space_after: None,
                storage: Default::default(),
                counts: None,
                error: None,
                diskdrift_version: "test".into(),
            },
            volumes: Vec::new(),
            groups: Vec::new(),
            slots: Vec::new(),
            aliases: Vec::new(),
            outside_aliases: Vec::new(),
            spill,
        };
        (temp, SessionHandle::new(Session::new(discovered)))
    }

    #[test]
    fn json_field_order_header_groups_trailer() {
        let (_temp, session) = session("duplicate-json-field-order");
        let mut output = Vec::new();
        write_json(
            &mut output,
            &session,
            true,
            false,
            &Trailer {
                output_complete: true,
                publication_complete: true,
                ..Default::default()
            },
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap();
        let fields = [
            "\"comparator\"",
            "\"snapshot\"",
            "\"discoveryState\"",
            "\"groupsComplete\"",
            "\"candidateGroupCount\"",
            "\"groups\"",
            "\"cancelled\"",
            "\"publicationComplete\"",
            "\"downloadedCount\"",
            "\"outputComplete\"",
        ];
        let mut prior = 0;
        for field in fields {
            let offset = text.find(field).unwrap();
            assert!(offset >= prior, "{field} was out of order");
            prior = offset;
        }
    }

    #[test]
    fn json_writes_without_holding_the_session_read_lock() {
        struct UpdatingWriter {
            session: SessionHandle,
            bytes: Vec<u8>,
            updated: bool,
        }
        impl Write for UpdatingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if !self.updated {
                    self.session
                        .update_state(|state| state.downloaded_count = 9);
                    self.updated = true;
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (_temp, session) = session("duplicate-json-unlocked");
        let mut writer = UpdatingWriter {
            session: session.clone(),
            bytes: Vec::new(),
            updated: false,
        };
        write_json(&mut writer, &session, true, false, &Trailer::default()).unwrap();
        assert!(writer.updated);
    }
}
