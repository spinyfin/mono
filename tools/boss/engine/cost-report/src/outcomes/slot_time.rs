//! Worker slot occupancy from persisted run boundaries, including retries.
use boss_engine_storage_values::FamilyOutcomeRecord;

/// Utility calls do not lease worker slots. Missing, live, or invalid run
/// boundaries make the family unmeasured, never cheaper by omission. Runs
/// overlapping in different slots add; a run is counted once by its id.
pub(super) fn seconds(family: &FamilyOutcomeRecord) -> Option<f64> {
    let merged_at = family.merged_at_epoch_s?;
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0i64;
    for run in &family.runs {
        if boss_usage_report::is_utility_call_kind(&run.execution_kind) || !seen.insert(&run.run_id) {
            continue;
        }
        if !super::measurement::run_is_settled(run) || run.run_status == "running" {
            return None;
        }
        let start = run.started_at_epoch_s?;
        let end = run.finished_at_epoch_s?;
        if end < start || start > merged_at {
            return None;
        }
        total = total.checked_add(end.min(merged_at).checked_sub(start)?)?;
    }
    (!seen.is_empty()).then_some(total as f64)
}

pub(super) fn samples(families: &[&FamilyOutcomeRecord]) -> Vec<f64> {
    families.iter().filter_map(|family| seconds(family)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::{CostRunRecord, RecordedLaunchArm};

    fn run(id: &str, kind: &str, start: i64, end: i64) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(id)
            .execution_id("execution")
            .work_item_id("item")
            .execution_kind(kind)
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(start)
            .started_at_epoch_s(start)
            .finished_at_epoch_s(end)
            .build()
    }
    fn family(arm: &str, runs: Vec<CostRunRecord>) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root(arm)
            .merged(true)
            .merged_at_epoch_s(1000)
            .launch_arms(vec![RecordedLaunchArm::Arm(arm.to_owned())])
            .revisions(1)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(runs)
            .build()
    }
    #[test]
    fn sums_retries_revisions_and_fixes_clips_merge_and_deduplicates() {
        let first = run("first", "chore_implementation", 0, 60);
        let mut utility = run("call", "utility_call:test", 0, 999);
        // Use the canonical utility prefix so fabricated cost rows never lease slots.
        utility.execution_kind = format!("{}test", boss_usage_report::UTILITY_CALL_KIND_PREFIX);
        let family = family(
            "treatment",
            vec![
                first.clone(),
                first,
                run("retry", "chore_implementation", 60, 120),
                run("fix", "revision_implementation", 900, 1100),
                utility,
            ],
        );
        assert_eq!(seconds(&family), Some(220.0));
    }
    #[test]
    fn missing_invalid_and_live_times_are_not_zero_savings() {
        let valid = run("first", "chore_implementation", 0, 60);
        for bad in [
            CostRunRecord {
                finished_at_epoch_s: None,
                ..valid.clone()
            },
            CostRunRecord {
                started_at_epoch_s: None,
                ..valid.clone()
            },
            CostRunRecord {
                finished_at_epoch_s: Some(-1),
                ..valid.clone()
            },
            CostRunRecord {
                run_status: "running".to_owned(),
                ..valid.clone()
            },
        ] {
            assert_eq!(seconds(&family("treatment", vec![bad])), None);
        }
        assert_eq!(seconds(&family("treatment", vec![])), None);
    }
    #[test]
    fn readout_reports_both_arms_with_coverage_and_closed_unmerged() {
        let mut treatment = family(
            "treatment",
            vec![
                run("first", "chore_implementation", 0, 60),
                run("fix", "revision_implementation", 60, 180),
            ],
        );
        treatment.ci_fix_loops = 1;
        let control = family("control", vec![run("control", "chore_implementation", 0, 600)]);
        let missing = family("treatment", vec![]);
        let mut closed = family("control", vec![]);
        closed.merged = false;
        closed.pr_outcome = Some("closed_unmerged".to_owned());
        let report = super::super::build_experiment_outcomes(
            Some("free_workers_during_ci_v1"),
            &[treatment, control, missing, closed],
        );
        assert_eq!(report.arms[0].outcomes.worker_slot_minutes_per_merged_family, Some(3.0));
        assert_eq!(report.arms[0].outcomes.worker_slot_measured_families, Some(1));
        assert_eq!(report.arms[0].outcomes.merged_families, 2);
        assert_eq!(
            report.arms[1].outcomes.worker_slot_minutes_per_merged_family,
            Some(10.0)
        );
        assert_eq!(report.arms[1].outcomes.closed_unmerged_families, Some(1));
    }
    #[test]
    fn closure_and_deltas_do_not_invent_missing_evidence() {
        let treatment = family("treatment", vec![run("first", "chore_implementation", 0, 60)]);
        let report = super::super::build_experiment_outcomes(None, std::slice::from_ref(&treatment));
        assert_eq!(report.arms[0].outcomes.closed_unmerged_families, None);
        let control = family("control", vec![run("control", "chore_implementation", 0, 600)]);
        let mut families: Vec<_> = [treatment, control]
            .into_iter()
            .flat_map(|family| {
                (0..super::super::MIN_COMPARABLE_FAMILIES_PER_ARM).map(move |index| {
                    let mut family = family.clone();
                    family.family_root = format!("{}-{index}", family.family_root);
                    family
                })
            })
            .collect();
        let report = super::super::build_experiment_outcomes(Some("free_workers_during_ci_v1"), &families);
        assert_eq!(report.deltas.unwrap().worker_slot_minutes_per_merged_family, Some(-9.0));
        families[0].runs[0].finished_at_epoch_s = None;
        let report = super::super::build_experiment_outcomes(Some("free_workers_during_ci_v1"), &families);
        assert_eq!(report.deltas.unwrap().worker_slot_minutes_per_merged_family, None);
    }
}
