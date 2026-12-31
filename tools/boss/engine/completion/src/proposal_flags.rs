//! The feature flags a worker proposal is applied under, read in one place so
//! a report the engine files itself is judged by the same rules as a worker's.

use boss_feature_flags::FeatureFlagsStore;
use boss_work_db::ProposalApplyFlags;

/// Read every flag proposal application depends on.
pub fn proposal_apply_flags(flags: &FeatureFlagsStore) -> ProposalApplyFlags {
    ProposalApplyFlags {
        candidate_tasks: flags.is_enabled("candidate_tasks"),
        // The shared terminal policy, or the legacy master AND seam on
        // rollback, as at the prompt-composition call site. See
        // `proposal_apply::apply_pr_created` for why it is gated.
        pr_created_proposals_seam: flags.worker_terminal_policy().pr_created,
        background_coordinator: flags.is_enabled("background_coordinator"),
        bg_coordinator_followup_triage: flags.is_enabled(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG),
        auto_apply_effort_escalation: flags.is_enabled("auto_apply_effort_escalation"),
        worker_effort_escalation_caps_at_large: flags
            .is_enabled(boss_feature_flags::WORKER_EFFORT_ESCALATION_CAPS_AT_LARGE_FLAG),
        file_count_small_overage_allowance: flags
            .is_enabled(boss_feature_flags::FILE_COUNT_SMALL_OVERAGE_ALLOWANCE_FLAG),
        major_deferred_scope_owner_gate: flags.is_enabled(boss_feature_flags::MAJOR_DEFERRED_SCOPE_OWNER_GATE_FLAG),
        design_plan_completion_gate: flags.is_enabled("design_plan_completion_gate"),
        project_plan_submission_gate: flags.is_enabled(boss_feature_flags::PROJECT_PLAN_SUBMISSION_GATE_FLAG),
        deferred_scope_classified_routing: flags.is_enabled(boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG),
        planner_mechanical_refactor_file_count_bypass: flags
            .is_enabled(boss_feature_flags::PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG),
        post_merge_pr_metadata_followup_completion: flags
            .is_enabled(boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG),
        review_required_change_accounting: flags.is_enabled(boss_feature_flags::REVIEW_REQUIRED_CHANGE_ACCOUNTING_FLAG),
        run_report_limit_resolution: flags.is_enabled(boss_feature_flags::RUN_REPORT_LIMIT_RESOLUTION_FLAG),
        engine_report_at_limit: false,
    }
}
