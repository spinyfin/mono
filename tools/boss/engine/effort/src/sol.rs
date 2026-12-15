//! Codex's automatic Sol selection: the standard model for eligible work. Explicit model and pool policies remain separate.

use boss_protocol::{
    DRIVER_SLUG_CODEX, EffortLevel, ExecutionKind, ReasoningMode, ReviewBatchPhase, ReviewProfile, TaskKind,
};

pub use boss_engine_driver::codex::{ASTRA_MODEL, SOL_MODEL};
pub const DEFAULT_SOL_PERCENTAGE: u8 = 100;

/// Investigation and design always win over revision provenance.
pub fn eligible(
    effort: Option<EffortLevel>,
    reasoning: Option<ReasoningMode>,
    kind: Option<TaskKind>,
    execution_kind: &ExecutionKind,
    created_via: &str,
) -> bool {
    if reasoning != Some(ReasoningMode::Standard)
        || matches!(
            kind,
            Some(TaskKind::Design | TaskKind::DesignPostmortem | TaskKind::Investigation)
        )
        || !matches!(
            execution_kind,
            ExecutionKind::TaskImplementation
                | ExecutionKind::ChoreImplementation
                | ExecutionKind::RevisionImplementation
                | ExecutionKind::CiRemediation
                | ExecutionKind::ConflictResolution
                | ExecutionKind::AutomationTriage
        )
    {
        return false;
    }
    let engine_revision = kind == Some(TaskKind::Revision)
        && [
            boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
            boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
            boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
        ]
        .iter()
        .any(|prefix| created_via.starts_with(prefix));
    engine_revision || matches!(effort, Some(EffortLevel::Trivial | EffortLevel::Small))
}

pub fn use_sol(eligible: bool, prior_sol_failure: bool, bucket: u8, percentage: u8) -> bool {
    eligible && !prior_sol_failure && bucket < percentage
}

/// Codex Light/Standard pre-merge review members route to Sol; post-merge
/// and Deep reviews, and non-Codex drivers, keep their tier model.
pub fn review_member_model(driver: &str, phase: ReviewBatchPhase, profile: ReviewProfile) -> Option<&'static str> {
    (driver == DRIVER_SLUG_CODEX
        && phase == ReviewBatchPhase::PreMerge
        && matches!(profile, ReviewProfile::Light | ReviewProfile::Standard))
    .then_some(SOL_MODEL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_table_covers_every_effort_reasoning_and_kind() {
        for effort in [
            EffortLevel::Trivial,
            EffortLevel::Small,
            EffortLevel::Medium,
            EffortLevel::Large,
            EffortLevel::Max,
        ] {
            for reasoning in [ReasoningMode::Standard, ReasoningMode::Investigation] {
                for kind in TaskKind::ALL {
                    let expected = reasoning == ReasoningMode::Standard
                        && matches!(effort, EffortLevel::Trivial | EffortLevel::Small)
                        && !matches!(
                            kind,
                            TaskKind::Design | TaskKind::DesignPostmortem | TaskKind::Investigation
                        );
                    assert_eq!(
                        eligible(
                            Some(effort),
                            Some(reasoning),
                            Some(kind.clone()),
                            &ExecutionKind::TaskImplementation,
                            "human"
                        ),
                        expected,
                        "{effort:?}/{reasoning:?}/{kind:?}"
                    );
                    for provenance in ["ci-fix:check", "merge-conflict:head", "pr_review:verdict"] {
                        assert_eq!(
                            eligible(
                                Some(effort),
                                Some(reasoning),
                                Some(TaskKind::Revision),
                                &ExecutionKind::RevisionImplementation,
                                provenance
                            ),
                            reasoning == ReasoningMode::Standard
                        );
                    }
                }
            }
        }
        assert!(!eligible(None, None, None, &ExecutionKind::TaskImplementation, "human"));
        for kind in [
            ExecutionKind::PrReview,
            ExecutionKind::PrReviewGuide,
            ExecutionKind::ProductDesign,
            ExecutionKind::ProjectDesign,
            ExecutionKind::InvestigationImplementation,
            ExecutionKind::AnswerAgent,
        ] {
            assert!(!eligible(
                Some(EffortLevel::Small),
                Some(ReasoningMode::Standard),
                Some(TaskKind::Task),
                &kind,
                "human"
            ));
        }
        let (effort, reasoning) = crate::automation_triage_model_defaults();
        assert!(eligible(
            Some(effort),
            Some(reasoning),
            None,
            &ExecutionKind::AutomationTriage,
            "human"
        ));
    }

    #[test]
    fn percentage_endpoints_and_failure_override() {
        for bucket in 0..100 {
            assert!(!use_sol(true, false, bucket, 0));
            assert!(use_sol(true, false, bucket, 100));
            assert!(!use_sol(true, true, bucket, 100));
            assert!(!use_sol(false, false, bucket, 100));
            assert_eq!(use_sol(true, false, bucket, 50), bucket < 50);
            assert!(use_sol(true, false, bucket, DEFAULT_SOL_PERCENTAGE));
        }
    }

    #[test]
    fn review_member_sol_applies_only_to_codex_pre_merge_light_and_standard() {
        assert_eq!(
            review_member_model("codex", ReviewBatchPhase::PreMerge, ReviewProfile::Light),
            Some(SOL_MODEL)
        );
        assert_eq!(
            review_member_model("codex", ReviewBatchPhase::PreMerge, ReviewProfile::Standard),
            Some(SOL_MODEL)
        );
        assert_eq!(
            review_member_model("codex", ReviewBatchPhase::PreMerge, ReviewProfile::Deep),
            None
        );
        assert_eq!(
            review_member_model("codex", ReviewBatchPhase::PostMerge, ReviewProfile::Light),
            None
        );
        assert_eq!(
            review_member_model("claude", ReviewBatchPhase::PreMerge, ReviewProfile::Light),
            None
        );
    }
}
