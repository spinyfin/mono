//! Tokens per pre-merge review round: what each round's reviewers spent and
//! what implementing its findings spent.

use std::collections::BTreeMap;

use boss_protocol::{ReviewRoundTokens, ReviewYieldPhase};

use super::{FamilyOutcomeRecord, measurement, run_stage};

/// Fold the merged families that have a complete token measurement, the same
/// set the per-family token means use. Empty when no run carries a round.
pub(super) fn fold(merged: &[&FamilyOutcomeRecord]) -> Vec<ReviewRoundTokens> {
    let mut families = 0u64;
    let mut rounds: BTreeMap<ReviewYieldPhase, (i64, i64)> = BTreeMap::new();
    for family in merged {
        if measurement::measure_family(family).is_none() {
            continue;
        }
        families += 1;
        for run in &family.runs {
            let Some(round) = run.review_round.filter(|round| *round != ReviewYieldPhase::PostMerge) else {
                continue;
            };
            let Some(measured) = measurement::measure_run(run) else {
                continue;
            };
            let (review, revision) = rounds.entry(round).or_default();
            if matches!(run_stage(run), "pre_merge_review" | "review_supervisor") {
                *review += measured.tokens;
            } else {
                *revision += measured.tokens;
            }
        }
    }
    rounds
        .into_iter()
        .map(|(round, (review, revision))| {
            let review_tokens = u64::try_from(review).unwrap_or_default();
            let revision_tokens = u64::try_from(revision).unwrap_or_default();
            ReviewRoundTokens {
                round,
                review_tokens,
                revision_tokens,
                mean_review_tokens_per_merged_family: review_tokens as f64 / families as f64,
                mean_revision_tokens_per_merged_family: revision_tokens as f64 / families as f64,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use boss_engine_storage_values::CostRunRecord;

    use super::*;

    fn run(id: &str, stage: &str, round: Option<ReviewYieldPhase>, tokens: i64) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(id)
            .execution_id(format!("exec-{id}"))
            .work_item_id("item")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(10)
            .model("model")
            .input_tokens(tokens)
            .output_tokens(0)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .pipeline_stage(stage)
            .maybe_review_round(round)
            .build()
    }

    fn family(runs: Vec<CostRunRecord>) -> FamilyOutcomeRecord {
        FamilyOutcomeRecord::builder()
            .family_root("root")
            .merged(true)
            .revisions(0)
            .review_batches(0)
            .findings(0)
            .followups(0)
            .runs(runs)
            .build()
    }

    #[test]
    fn rounds_split_reviewer_from_revision_tokens_and_average_over_all_families() {
        use ReviewYieldPhase::{PostMerge, PreMergeRound1, PreMergeRound2};
        let reviewed_twice = family(vec![
            run("impl", "filed_work", None, 1_000),
            run("review-1", "pre_merge_review", Some(PreMergeRound1), 100),
            run("supervisor-1", "review_supervisor", Some(PreMergeRound1), 20),
            run("fix-1", "review_finding_revision", Some(PreMergeRound1), 300),
            run("review-2", "pre_merge_review", Some(PreMergeRound2), 60),
            run("post", "post_merge_review", Some(PostMerge), 500),
        ]);
        let unreviewed = family(vec![run("impl-2", "filed_work", None, 1_000)]);

        let rows = fold(&[&reviewed_twice, &unreviewed]);

        assert_eq!(
            rows,
            vec![
                ReviewRoundTokens {
                    round: PreMergeRound1,
                    review_tokens: 120,
                    revision_tokens: 300,
                    mean_review_tokens_per_merged_family: 60.0,
                    mean_revision_tokens_per_merged_family: 150.0,
                },
                ReviewRoundTokens {
                    round: PreMergeRound2,
                    review_tokens: 60,
                    revision_tokens: 0,
                    mean_review_tokens_per_merged_family: 30.0,
                    mean_revision_tokens_per_merged_family: 0.0,
                },
            ]
        );
    }

    #[test]
    fn a_family_with_an_unmeasured_run_contributes_to_neither_sum_nor_mean() {
        let mut partial = run(
            "fix",
            "review_finding_revision",
            Some(ReviewYieldPhase::PreMergeRound1),
            1,
        );
        partial.input_tokens = None;
        partial.output_tokens = None;
        partial.cache_creation_tokens = None;
        partial.cache_read_tokens = None;
        let unmeasured = family(vec![
            run(
                "review",
                "pre_merge_review",
                Some(ReviewYieldPhase::PreMergeRound1),
                100,
            ),
            partial,
        ]);

        assert!(fold(&[&unmeasured]).is_empty());
    }
}
