//! Folds the per-family escape signals into an arm's rates.

use boss_engine_storage_values::FollowupSignals;
use boss_protocol::{EscapeOutcomeDeltas, EscapeOutcomes};

use super::{FamilyOutcomeRecord, delta, ratio};

/// `merged` is the arm's merged families.
pub(super) fn fold(merged: &[&FamilyOutcomeRecord]) -> EscapeOutcomes {
    let reviewed: Vec<u64> = merged
        .iter()
        .filter_map(|family| family.post_merge_high_findings)
        .collect();
    let reviewed_families = reviewed.len() as u64;
    let high_families = reviewed.iter().filter(|&&findings| findings > 0).count() as u64;
    let followups: Vec<FollowupSignals> = merged.iter().filter_map(|family| family.followup).collect();
    let observed = followups.len() as u64;
    let reverted = followups.iter().filter(|followup| followup.revert).count() as u64;
    let repaired = followups.iter().filter(|followup| followup.ci_repair).count() as u64;
    EscapeOutcomes::builder()
        .post_merge_reviewed_families(reviewed_families)
        .post_merge_high_families(high_families)
        .post_merge_high_findings(reviewed.iter().sum())
        .maybe_post_merge_high_family_rate(ratio(high_families, reviewed_families))
        .followup_observed_families(observed)
        .followup_revert_families(reverted)
        .maybe_followup_revert_rate(ratio(reverted, observed))
        .followup_ci_repair_families(repaired)
        .maybe_followup_ci_repair_rate(ratio(repaired, observed))
        .followup_unmeasured_families(merged.len() as u64 - observed)
        .build()
}

pub(super) fn deltas(
    treatment: Option<&EscapeOutcomes>,
    control: Option<&EscapeOutcomes>,
) -> Option<EscapeOutcomeDeltas> {
    let (treatment, control) = (treatment?, control?);
    Some(
        EscapeOutcomeDeltas::builder()
            .maybe_post_merge_high_family_rate(delta(
                treatment.post_merge_high_family_rate,
                control.post_merge_high_family_rate,
            ))
            .maybe_followup_revert_rate(delta(treatment.followup_revert_rate, control.followup_revert_rate))
            .maybe_followup_ci_repair_rate(delta(
                treatment.followup_ci_repair_rate,
                control.followup_ci_repair_rate,
            ))
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn family(high: Option<u64>, followup: Option<(bool, bool)>) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root("root")
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(Vec::new())
            .maybe_post_merge_high_findings(high)
            .maybe_followup(followup.map(|(revert, ci_repair)| FollowupSignals { revert, ci_repair }))
            .build()
    }

    #[test]
    fn each_rate_counts_only_the_families_that_measure_it() {
        let families = [
            family(Some(2), Some((false, false))),
            family(Some(0), None),
            family(None, Some((true, true))),
            family(None, Some((false, true))),
        ];
        let escapes = fold(&families.iter().collect::<Vec<_>>());
        assert_eq!(escapes.post_merge_reviewed_families, 2);
        assert_eq!(escapes.post_merge_high_families, 1);
        assert_eq!(escapes.post_merge_high_findings, 2);
        assert_eq!(escapes.post_merge_high_family_rate, Some(0.5));
        assert_eq!(escapes.followup_observed_families, 3);
        assert_eq!(escapes.followup_revert_families, 1);
        assert_eq!(escapes.followup_revert_rate, Some(1.0 / 3.0));
        assert_eq!(escapes.followup_ci_repair_families, 2);
        assert_eq!(escapes.followup_ci_repair_rate, Some(2.0 / 3.0));
        assert_eq!(escapes.followup_unmeasured_families, 1);
    }

    #[test]
    fn unmeasured_arms_have_no_rate_and_no_delta() {
        let unmeasured = [family(None, None)];
        let empty = fold(&unmeasured.iter().collect::<Vec<_>>());
        assert_eq!(empty.post_merge_high_family_rate, None);
        assert_eq!(empty.followup_revert_rate, None);
        assert_eq!(empty.followup_ci_repair_rate, None);
        let measured = [family(Some(1), Some((true, false)))];
        let other = fold(&measured.iter().collect::<Vec<_>>());
        let deltas = deltas(Some(&other), Some(&empty)).unwrap();
        assert_eq!(deltas.post_merge_high_family_rate, None);
        assert_eq!(deltas.followup_revert_rate, None);
        assert_eq!(deltas.followup_ci_repair_rate, None);
    }
}
