use crate::duplicates::sample::SAMPLE_THRESHOLD;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceKind {
    Sample1,
    Full1,
}

impl EvidenceKind {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Sample1 => "sample/1",
            Self::Full1 => "full/1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Digest {
    Sample([u8; 16]),
    Full([u8; 32]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidenceAccessError(pub &'static str);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    Unverified,
    Queued,
    Downloading,
    Reading(EvidenceKind),
    Distinct,
    Confirmed,
    ConfirmedUnsaved,
    DiskUnavailable,
    Missing,
    Replaced,
    NonRegular,
    PermissionDenied,
    ReadError,
    ChangedSinceScan,
    NotLocal,
    Unpaired,
    UnsupportedEvidence,
}

impl FileState {
    pub const fn is_resolved(self) -> bool {
        matches!(
            self,
            Self::Distinct | Self::Confirmed | Self::ConfirmedUnsaved
        )
    }
    pub const fn is_terminal_unresolved(self) -> bool {
        matches!(
            self,
            Self::DiskUnavailable
                | Self::Missing
                | Self::Replaced
                | Self::NonRegular
                | Self::PermissionDenied
                | Self::ReadError
                | Self::ChangedSinceScan
                | Self::NotLocal
                | Self::Unpaired
                | Self::UnsupportedEvidence
        )
    }
    pub const fn is_in_progress(self) -> bool {
        matches!(self, Self::Queued | Self::Downloading | Self::Reading(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberView {
    pub state: FileState,
    pub sample: Option<u64>,
    pub full: Option<u64>,
}

pub trait EvidenceAccess {
    fn member(&self, index: usize) -> MemberView;
    fn sample_digest(&self, index: usize) -> Result<Option<[u8; 16]>, EvidenceAccessError>;
    fn full_digest(&self, index: usize) -> Result<Option<[u8; 32]>, EvidenceAccessError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupStats {
    members: Vec<usize>,
    partners: Vec<bool>,
    samples_finished: bool,
}

impl GroupStats {
    pub fn build(_size: u64, members: impl Iterator<Item = usize>) -> Self {
        let members: Vec<_> = members.collect();
        Self {
            partners: vec![false; members.len()],
            members,
            samples_finished: false,
        }
    }
    pub fn finish_samples(
        &mut self,
        evidence: &dyn EvidenceAccess,
    ) -> Result<(), EvidenceAccessError> {
        let mut digests = Vec::new();
        for (index, &slot) in self.members.iter().enumerate() {
            let member = evidence.member(slot);
            if !member.state.is_terminal_unresolved()
                && let Some(digest) = evidence.sample_digest(slot)?
            {
                digests.push((digest, index));
            }
        }
        digests.sort_unstable();
        self.partners.fill(false);
        for pair in digests.windows(2) {
            if pair[0].0 == pair[1].0 {
                self.partners[pair[0].1] = true;
                self.partners[pair[1].1] = true;
            }
        }
        self.samples_finished = true;
        Ok(())
    }
    fn member(&self, index: usize, evidence: &dyn EvidenceAccess) -> MemberView {
        evidence.member(self.members[index])
    }
    fn has_unsampled_partner(&self, index: usize, evidence: &dyn EvidenceAccess) -> bool {
        self.members.iter().enumerate().any(|(other, &slot)| {
            let member = evidence.member(slot);
            other != index && !member.state.is_terminal_unresolved() && member.sample.is_none()
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Candidate,
    Confirmed,
    PartlyConfirmed,
    Mixed,
    Rejected,
    Incomplete,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relation {
    pub subgroups: Vec<Vec<usize>>,
    pub distinct: Vec<usize>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateStrategy {
    EqualLogicalSize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextStage {
    Read(EvidenceKind),
    Wait,
    Unpaired,
    Done,
}

pub trait Comparator {
    fn id(&self) -> &'static str;
    fn candidate_strategy(&self) -> CandidateStrategy;
    fn relate(
        &self,
        size: u64,
        evidence: &dyn EvidenceAccess,
        len: usize,
    ) -> Result<Relation, EvidenceAccessError>;
    fn next_stage(
        &self,
        size: u64,
        index: usize,
        evidence: &dyn EvidenceAccess,
        stats: &GroupStats,
    ) -> NextStage;
    fn outcome(
        &self,
        evidence: &dyn EvidenceAccess,
        len: usize,
        rel: &Relation,
        run_attempted_all: bool,
    ) -> Result<Outcome, EvidenceAccessError>;
}

pub struct ExactBlake3;

impl Comparator for ExactBlake3 {
    fn id(&self) -> &'static str {
        "exact-blake3/1"
    }
    fn candidate_strategy(&self) -> CandidateStrategy {
        CandidateStrategy::EqualLogicalSize
    }
    fn relate(
        &self,
        _size: u64,
        evidence: &dyn EvidenceAccess,
        len: usize,
    ) -> Result<Relation, EvidenceAccessError> {
        let mut complete_groups: Vec<([u8; 32], Vec<usize>)> = Vec::new();
        let mut distinct = Vec::new();
        for index in 0..len {
            let Some(digest) = evidence.full_digest(index)? else {
                continue;
            };
            if let Some((_, group)) = complete_groups
                .iter_mut()
                .find(|(known, _)| *known == digest)
            {
                group.push(index);
            } else {
                complete_groups.push((digest, vec![index]));
            }
        }
        let mut subgroups: Vec<_> = complete_groups
            .into_iter()
            .map(|(_, group)| group)
            .collect();
        for group in &subgroups {
            if group.len() == 1 {
                distinct.push(group[0]);
            }
        }
        subgroups.retain(|group| group.len() > 1);
        Ok(Relation {
            subgroups,
            distinct,
        })
    }
    fn next_stage(
        &self,
        size: u64,
        index: usize,
        evidence: &dyn EvidenceAccess,
        stats: &GroupStats,
    ) -> NextStage {
        let me = stats.member(index, evidence);
        if me.state.is_resolved() || me.state.is_terminal_unresolved() {
            return NextStage::Done;
        }
        // A full digest is sufficient for relation and outcome; its final member
        // state depends on the rest of the group, not on another read.
        if me.full.is_some() {
            return NextStage::Done;
        }
        if size > SAMPLE_THRESHOLD && me.sample.is_none() {
            return NextStage::Read(EvidenceKind::Sample1);
        }
        if size > SAMPLE_THRESHOLD {
            if !stats.samples_finished || stats.has_unsampled_partner(index, evidence) {
                return NextStage::Wait;
            }
            if stats.partners.get(index).copied().unwrap_or(false) {
                return NextStage::Read(EvidenceKind::Full1);
            }
            return NextStage::Done;
        }
        NextStage::Read(EvidenceKind::Full1)
    }
    fn outcome(
        &self,
        evidence: &dyn EvidenceAccess,
        len: usize,
        rel: &Relation,
        run_attempted_all: bool,
    ) -> Result<Outcome, EvidenceAccessError> {
        if rel.subgroups.len() == 1 && rel.subgroups[0].len() == len {
            return Ok(Outcome::Confirmed);
        }
        if !rel.subgroups.is_empty() {
            return Ok(if rel.distinct.is_empty() {
                Outcome::PartlyConfirmed
            } else {
                Outcome::Mixed
            });
        }
        let unresolved =
            (0..len).any(|index| evidence.member(index).state.is_terminal_unresolved());
        if rel.distinct.len() == len {
            Ok(Outcome::Rejected)
        } else if unresolved && run_attempted_all {
            Ok(Outcome::Incomplete)
        } else {
            Ok(Outcome::Candidate)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CandidateStrategy, Comparator, EvidenceAccess, EvidenceAccessError, EvidenceKind,
        ExactBlake3, FileState, GroupStats, MemberView, NextStage, Outcome,
    };

    struct Fixture {
        members: Vec<MemberView>,
        samples: Vec<Option<[u8; 16]>>,
        full: Vec<Option<[u8; 32]>>,
    }

    impl EvidenceAccess for Fixture {
        fn member(&self, index: usize) -> MemberView {
            self.members[index]
        }
        fn sample_digest(&self, index: usize) -> Result<Option<[u8; 16]>, EvidenceAccessError> {
            Ok(self.samples[index])
        }
        fn full_digest(&self, index: usize) -> Result<Option<[u8; 32]>, EvidenceAccessError> {
            Ok(self.full[index])
        }
    }

    fn member(state: FileState, sample: Option<u64>, full: Option<u64>) -> MemberView {
        MemberView {
            state,
            sample,
            full,
        }
    }

    fn fixture(
        samples: Vec<Option<[u8; 16]>>,
        full: Vec<Option<[u8; 32]>>,
        states: Vec<FileState>,
    ) -> Fixture {
        let members = states
            .into_iter()
            .zip(samples.iter())
            .zip(full.iter())
            .map(|((state, sample), full)| {
                member(
                    state,
                    sample.map(|digest| u64::from_le_bytes(digest[..8].try_into().unwrap())),
                    full.map(|digest| u64::from_le_bytes(digest[..8].try_into().unwrap())),
                )
            })
            .collect();
        Fixture {
            members,
            samples,
            full,
        }
    }

    #[test]
    fn candidate_strategy_is_equal_logical_size() {
        assert_eq!(
            ExactBlake3.candidate_strategy(),
            CandidateStrategy::EqualLogicalSize
        );
    }

    #[test]
    fn file_state_categories_are_disjoint() {
        assert!(FileState::Confirmed.is_resolved());
        assert!(FileState::Missing.is_terminal_unresolved());
        assert!(FileState::Reading(EvidenceKind::Full1).is_in_progress());
        assert!(!FileState::Unverified.is_resolved());
        assert!(!FileState::Unverified.is_terminal_unresolved());
    }

    #[test]
    fn sample_waits_for_possible_partner_then_schedules_exact_matches() {
        let samples = vec![Some([1; 16]), Some([1; 16]), Some([2; 16])];
        let mut evidence = fixture(samples, vec![None; 3], vec![FileState::Unverified; 3]);
        let mut stats = GroupStats::build(1_000_000, 0..evidence.members.len());
        assert_eq!(
            ExactBlake3.next_stage(1_000_000, 0, &evidence, &stats),
            NextStage::Wait
        );
        stats.finish_samples(&evidence).unwrap();
        assert_eq!(
            ExactBlake3.next_stage(1_000_000, 0, &evidence, &stats),
            NextStage::Read(EvidenceKind::Full1)
        );
        assert_eq!(
            ExactBlake3.next_stage(1_000_000, 2, &evidence, &stats),
            NextStage::Done
        );
        evidence.members[2].state = FileState::Distinct;
    }

    #[test]
    fn small_files_skip_sample_and_unpaired_files_are_not_read() {
        let evidence = fixture(
            vec![None, None],
            vec![None, None],
            vec![FileState::Unverified, FileState::Missing],
        );
        let stats = GroupStats::build(1_000, 0..evidence.members.len());
        assert_eq!(
            ExactBlake3.next_stage(1_000, 0, &evidence, &stats),
            NextStage::Read(EvidenceKind::Full1)
        );
        let large = GroupStats::build(1_000_000, 0..evidence.members.len());
        assert_eq!(
            ExactBlake3.next_stage(1_000_000, 0, &evidence, &large),
            NextStage::Read(EvidenceKind::Sample1)
        );
    }

    #[test]
    fn joined_full_evidence_never_schedules_another_read() {
        let full = [9; 32];
        let evidence = fixture(
            vec![None, None],
            vec![Some(full), Some(full)],
            vec![FileState::Unverified; 2],
        );
        for size in [1_000, 1_000_000] {
            let stats = GroupStats::build(size, 0..evidence.members.len());
            assert_eq!(
                ExactBlake3.next_stage(size, 0, &evidence, &stats),
                NextStage::Done
            );
        }
    }

    #[test]
    fn group_stats_reads_member_state_from_slots() {
        let evidence = fixture(
            vec![Some([1; 16]), Some([1; 16]), None],
            vec![None; 3],
            vec![FileState::Unverified; 3],
        );
        let mut stats = GroupStats::build(1_000_000, [1, 0].into_iter());

        stats.finish_samples(&evidence).unwrap();

        assert_eq!(
            ExactBlake3.next_stage(1_000_000, 0, &evidence, &stats),
            NextStage::Read(EvidenceKind::Full1)
        );
    }

    #[test]
    fn full_digests_not_prefixes_determine_subgroups_and_outcomes() {
        let mut x = [0; 32];
        x[..8].copy_from_slice(&7u64.to_le_bytes());
        x[8] = 1;
        let mut y = [0; 32];
        y[..8].copy_from_slice(&7u64.to_le_bytes());
        y[8] = 2;
        let evidence = fixture(
            vec![None, None],
            vec![Some(x), Some(y)],
            vec![FileState::Unverified; 2],
        );
        let relation = ExactBlake3.relate(10, &evidence, 2).unwrap();
        assert!(relation.subgroups.is_empty());
        assert_eq!(relation.distinct, vec![0, 1]);
        assert_eq!(
            ExactBlake3.outcome(&evidence, 2, &relation, true).unwrap(),
            Outcome::Rejected
        );
    }

    #[test]
    fn outcome_table() {
        let x = [1; 32];
        let y = [2; 32];
        let confirmed = fixture(
            vec![None; 3],
            vec![Some(x); 3],
            vec![FileState::Unverified; 3],
        );
        let rel = ExactBlake3.relate(1, &confirmed, 3).unwrap();
        assert_eq!(
            ExactBlake3.outcome(&confirmed, 3, &rel, true).unwrap(),
            Outcome::Confirmed
        );
        let partial = fixture(
            vec![None; 3],
            vec![Some(x), Some(x), None],
            vec![
                FileState::Unverified,
                FileState::Unverified,
                FileState::Missing,
            ],
        );
        let rel = ExactBlake3.relate(1, &partial, 3).unwrap();
        assert_eq!(
            ExactBlake3.outcome(&partial, 3, &rel, true).unwrap(),
            Outcome::PartlyConfirmed
        );
        let mixed = fixture(
            vec![None; 3],
            vec![Some(x), Some(x), Some(y)],
            vec![FileState::Unverified; 3],
        );
        let rel = ExactBlake3.relate(1, &mixed, 3).unwrap();
        assert_eq!(
            ExactBlake3.outcome(&mixed, 3, &rel, true).unwrap(),
            Outcome::Mixed
        );
    }
}
