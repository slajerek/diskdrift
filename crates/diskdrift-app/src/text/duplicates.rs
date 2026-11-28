use crate::duplicates::result::{CandidateSummary, VerificationSummary};

/// Plain-text candidate summary. These are candidates until a live verifier
/// supplies full evidence, so this intentionally avoids reclaimability claims.
pub fn candidates(summary: &CandidateSummary) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "{} candidate groups; {} candidate objects.\n",
        summary.candidate_group_count, summary.candidate_object_count
    );
    for (index, group) in summary.groups.iter().enumerate() {
        let _ = writeln!(
            out,
            "\nGroup {}: {} bytes · {} objects · candidate",
            index + 1,
            group.size,
            group.objects
        );
        for path in &group.members {
            let _ = writeln!(out, "  {}", path.display());
        }
    }
    out
}

/// Plain-text verification outcome. Duplicate logical data is intentionally
/// never described as reclaimable storage.
pub fn verification(summary: &VerificationSummary) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "{} confirmed groups; {} rejected groups; {} incomplete groups.\n",
        summary.confirmed_group_count, summary.rejected_group_count, summary.incomplete_group_count
    );
    for (index, group) in summary.groups.iter().enumerate() {
        let _ = writeln!(
            out,
            "\nGroup {}: {} bytes · {} objects · {} · {} logical duplicate data",
            index + 1,
            group.size,
            group.objects,
            group.outcome,
            group.duplicate_logical_bytes
        );
        for member in &group.members {
            let _ = writeln!(out, "  [{}] {}", member.state, member.path.display());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::candidates;
    use crate::duplicates::result::{CandidateGroup, CandidateSummary};

    #[test]
    fn candidate_text_never_claims_reclaimable_space() {
        let text = candidates(&CandidateSummary {
            snapshot: 1,
            candidate_group_count: 1,
            candidate_object_count: 2,
            groups: vec![CandidateGroup {
                size: 1_000,
                objects: 2,
                members: Vec::new(),
            }],
        });
        assert!(text.starts_with("1 candidate groups; 2 candidate objects.\n"));
        assert!(!text.contains("reclaim"));
        assert!(!text.contains("free"));
    }
}
