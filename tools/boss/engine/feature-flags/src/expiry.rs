//! Kill-switch lifecycle classification and the 7-day expiry evaluator.
//!
//! The legacy registry is frozen: every name in [`crate::REGISTRY`] is in
//! exactly one of [`FIRST_CLEANUP_FLAGS`], [`CLASSIFIED_LEGACY_KILL_SWITCHES`]
//! or [`PROTECTED_NON_KILL_SWITCH_FLAGS`]. Only typed `KillSwitch` declarations
//! and the classified legacy switches are eligible for automatic removal, and
//! only after seven continuous days on.

use crate::FlagDate;

/// Seven continuous days on: the automatic kill-switch expiry threshold.
pub const KILL_SWITCH_EXPIRY_SECS: i64 = 7 * 86_400;
/// `bossctl flags list` highlights switches on longer than this.
pub const OVERDUE_KILL_SWITCH_SECS: i64 = 21 * 86_400;
/// A default-on switch must be off this long before the owner decision chore.
pub const DEFAULT_OFF_DECISION_MIN_OFF_SECS: i64 = 7 * 86_400;
/// ...and this far past `added_on`.
pub const DEFAULT_OFF_DECISION_MIN_AGE_SECS: i64 = 30 * 86_400;
/// `mono-integrity` fails a default-on typed switch this far past `added_on`.
pub const TYPED_KILL_SWITCH_INTEGRITY_SECS: i64 = 45 * 86_400;
/// Maximum expired switches in one automatic cleanup chore.
pub const CLEANUP_BATCH_MAX_FLAGS: usize = 10;
/// Estimated non-deleted files allowed in one automatic cleanup chore.
pub const CLEANUP_BATCH_MAX_FILES: usize = 35;
/// Estimated non-deleted files one flag removal touches (registration,
/// consumer code, tests).
pub const ESTIMATED_FILES_PER_FLAG: usize = 3;
/// At most this many automatic cleanup chores are active at once.
pub const MAX_ACTIVE_AUTO_FLAG_CLEANUPS: usize = 1;

/// Kill switches the 17 First Cleanup PRs delete. The sweep ignores these names; an already-deleted name is harmless.
pub const FIRST_CLEANUP_FLAGS: &[&str] = &[
    "agent_bazel_config",
    "agy_helium_default",
    "agy_overflow_output_reads",
    "append_fix_commits",
    "attentions_questions_backstop",
    "auto_apply_effort_escalation",
    "automation_outcome_proposals_seam",
    "bedrock_adaptive_concurrency",
    "bedrock_throttle_telemetry",
    "bedrock_usage_capture",
    "bg_coordinator_ci_verbs",
    "bg_coordinator_conversation_read",
    "bg_coordinator_dependency_removal",
    "bg_coordinator_followup_triage",
    "bg_coordinator_infra_ci_rerun",
    "bg_coordinator_pr_binding",
    "bg_coordinator_pr_file_read",
    "bg_coordinator_resume_answers",
    "bg_coordinator_workspace_retry",
    "bg_cross_product_creation",
    "candidate_decisions",
    "candidate_tasks",
    "checkleft_no_progress_ui",
    "ci_bg_coordinator_judgement",
    "ci_classifier_early_failure_lines",
    "ci_fix_failing_test_lines",
    "ci_fix_main_red_wait",
    "ci_flaky_test_history",
    "ci_infra_failure_retry",
    "claude_noninteractive_workers",
    "claude_quota_phased_probe",
    "codex_child_launch_mode",
    "codex_coordinator_inline_handoff_write",
    "completion_respects_declared_wait",
    "conflict_divergence_repair",
    "conflict_ladder_mechanical_rebase",
    "conflict_resolution_deferral",
    "coordinator_attach_during_history_import",
    "coordinator_codex_routine_access",
    "coordinator_codex_usage",
    "coordinator_config_writes",
    "coordinator_persistent_history",
    "coordinator_replacement_recovery",
    "coordinator_threads",
    "cost_review_attribution",
    "cross_product_dependencies",
    "cube_fetch_coalescing",
    "current_conditions_feed",
    "declared_incomplete_decisions",
    "declared_wait_resume",
    "deferred_scope_classified_routing",
    "design_plan_completion_gate",
    "detect_pr_cold_fallback",
    "driver_cli_admission",
    "driver_credential_availability",
    "driver_short_window_pacing",
    "driver_traffic_levels",
    "end_turn_while_waiting",
    "engine_upgrade_handoff_gate",
    "experiment_completed_run_verdict",
    "experiment_readout_intervals",
    "expired_bookmark_cleanup",
    "file_count_small_overage_allowance",
    "followup_proposals_seam",
    "forwarded_question_rewrites",
    "gatekeeper_card_effect_guard",
    "gatekeeper_closed_item_card_guard",
    "gatekeeper_over_limit_split_guard",
    "github_api_traffic",
    "github_repo_admin_guard",
    "human_prerequisite_answers",
    "hung_wait_probe_interrupt",
    "hung_wait_probe_retry_escalate",
    "interleaved_app_frames",
    "kiro_native_turn_attribution",
    "kiro_probe_delivery",
    "kiro_throttle_turn_recovery",
    "kiro_verified_resume",
    "kiro_workspace_reclamation",
    "light_review_agy_fallback",
    "major_deferred_scope_owner_gate",
    "merge_bounce_auto_review",
    "merge_click_history",
    "merge_conflict_engine_owned",
    "merge_flow_event_bus",
    "merge_flow_review_wakeup",
    "merge_intent_board",
    "merge_intent_compare_renames",
    "merge_intent_delta_ai_review",
    "merge_intent_durable_repair_evidence",
    "merge_intent_end_reconciliation",
    "merge_intent_keep_minor_review_fix",
    "merge_intent_lockfile_verification",
    "merge_intent_main_aware_review",
    "merge_main_snapshot_recovery",
    "merge_mutation_rate_limit_guard",
    "merge_repair_return_to_ready",
    "merge_request_current_head_review",
    "merge_request_state_reconciliation",
    "merge_review_standing_request_readmission",
    "merge_transient_retry",
    "merge_workspace_snapshots",
    "native_command_waiting",
    "native_diff_moves",
    "native_diff_viewer",
    "owner_approved_ci_rerun",
    "owner_question_placement",
    "paged_done_history",
    "planner_mechanical_refactor_file_count_bypass",
    "post_start_streak_intentional_outcomes",
    "pr_created_proposals_seam",
    "pr_diff_rpc",
    "pr_file_contents_rpc",
    "progression_sweep_split_transaction",
    "project_plan_keep_approved_entries",
    "project_plan_review_delivery",
    "project_plan_scope_review",
    "project_plan_submission_gate",
    "project_plan_value_review",
    "project_postmortem_sweep",
    "queue_ci_unkeyed_job_resolution",
    "reconcile_parent_on_active_revision",
    "recovery_divergence_split",
    "resolve_comments_on_review_release",
    "review_current_pair_fallback",
    "review_driver_recovery",
    "review_guide_concise_format",
    "review_guide_conflicting_ready",
    "review_guide_doc_only_files",
    "review_guide_manual_skip_override",
    "review_prompt_omit_repo_guidance",
    "review_skip_settlement",
    "run_budget_alarm",
    "run_done_proposals_seam",
    "run_done_stuck_run_backstop",
    "scoped_home_buildkite_cli",
    "speculative_conflict_prediction",
    "spoke_driver_owned_hook_refusal",
    "stacked_pr_auto_structuring",
    "stored_plan_merge_validation",
    "token_usage_paging",
    "traffic_split_host_capability",
    "transient_recovery_sweep_deadline",
    "unpin_automation_triage",
    "usage_credit_refusal_recovery",
    "utility_call_usage_recording",
    "work_item_history_rpc",
    "work_item_provenance",
    "worker_ci_log",
    "worker_proposals",
    "worker_terminal_protocol",
    "zero_share_capability_fallback",
    "zero_share_failure_streak_reset",
];

/// Legacy `src/flags/` kill switches eligible for the 7-day sweep. Includes the four dark-launched `off` switches and the two switches soaking before removal.
pub const CLASSIFIED_LEGACY_KILL_SWITCHES: &[&str] = &[
    "acp_skip_ended_run_takeover",
    "activity_events",
    "activity_feed",
    "agy_file_safe_calls_do_not_block_no_op",
    "agy_running_commands_persist_no_op_block",
    "app_human_step_completion",
    "bedrock_opencode_skip_low_reasoning_effort",
    "bedrock_request_confirmed_crediting",
    "bg_coordinator_cross_product_edge_removal",
    "bg_coordinator_evidence_parking_policy",
    "bg_coordinator_human_gates",
    "bg_coordinator_resume_question_repair",
    "bounded_tool_hang_probe",
    "churn_guard_ignores_accepted_splits",
    "ci_retry_requires_repair",
    "ci_rollup_pagination_completeness",
    "ci_stall_detection",
    "client_agent_roster",
    "client_answer_owner_questions",
    "client_api_limits",
    "client_merge_when_ready",
    "client_operator_api",
    "client_owner_questions",
    "client_review_guide",
    "client_work_item_document",
    "client_work_item_screenshots",
    "coalesce_rejected_work_tree_refetch",
    "codex_batched_command_results",
    "coordinator_accepted_send_cap",
    "coordinator_chat_agent_status_clock",
    "coordinator_chat_bottom_visibility",
    "coordinator_chat_clear",
    "coordinator_codex_steering",
    "coordinator_handoff_cas",
    "coordinator_incremental_history_import",
    "coordinator_launch_ahead_of_history_import",
    "coordinator_message_withdrawal",
    "coordinator_recreate_handoff",
    "coordinator_research_workspace_leases",
    "coordinator_send_idempotency",
    "coordinator_shutdown_takeover_drain",
    "coordinator_structured_handoff",
    "coordinator_thread_completion",
    "coordinator_thread_followup_classifier",
    "coordinator_thread_hide_until_named",
    "coordinator_thread_lifecycle_sweep",
    "coordinator_thread_per_request",
    "coordinator_thread_topic_grouping",
    "coordinator_turn_cancellation",
    "coordinator_work_notice_provenance",
    "defer_project_plan_review_probe_expiry",
    "description_edit_runtime_push",
    "design_doc_review_revision",
    "design_plan_answer_restart",
    "doc_link_doc_only_prs",
    "draft_pr_adoption_branch_gate",
    "draft_pr_engine_rebase_carry_forward",
    "ended_pr_review_recovery",
    "engine_coordinator_prompt_render",
    "experiment_verdict_tolerant_guards",
    "family_first_ci_watch",
    "finding_decision_propose_agent",
    "fleet_episode_review",
    "followup_keep_origin_project",
    "forwarded_card_decision",
    "gatekeeper_pickup_deadlines",
    "hold_design_worker_while_plan_pending",
    "honor_blocked_declarations",
    "human_answer_guards",
    "human_gate_question_guard",
    "interpreter_exit_action_classification",
    "keyed_card_refresh",
    "kiro_early_compaction",
    "kiro_home_retention",
    "left_out_work_outcomes",
    "local_only_driver_host_placement",
    "mac_shared_merge_gates",
    "macos_explicit_shadow_paths",
    "macos_static_progress",
    "macos_suspend_hidden_animations",
    "merge_base_freshness_update",
    "merge_intent_background_review",
    "merge_intent_remediation_diff_review",
    "merge_intent_review_fix_settlement",
    "merge_intent_review_propose_agent",
    "merge_intent_scope_hold_veto",
    "merge_poller_error_backoff",
    "merge_request_end_withdraws_submission",
    "merge_running_repair_cards",
    "native_background_worker_activity",
    "native_diff_proto_highlighting",
    "non_blocking_review_finding_routing",
    "opencode_durable_progress_root",
    "opencode_text_progress_batching",
    "operator_app_update",
    "operator_host_provisioning",
    "operator_retention_pass",
    "ordinary_revision_skip_mergeability_gate",
    "park_until_wake",
    "post_merge_pr_metadata_followup_completion",
    "pr_checks_workspace_head",
    "pr_draft_state_observation",
    "pr_inference_recovery_only",
    "project_plan_convergence_review",
    "project_plan_decision_summaries",
    "project_plan_merge_approval",
    "project_plan_target_repository",
    "project_plan_unrequested_scope_review",
    "project_plan_worker_recovery",
    "prompt_cache_ci_wait_cap",
    "proposal_only_pr_reports",
    "provider_limit_pane_and_nudge_requeue",
    "reconcile_final_cost_capture",
    "refuse_delivered_without_pr_report",
    "remote_coordinator_instances",
    "restricted_posture_driver_gate",
    "reveal_board_showability",
    "review_batch_head_freshness",
    "review_fix_hold_withdraws_trunk_submission",
    "review_guide_single_call_correction",
    "review_quota_hold",
    "review_required_change_accounting",
    "review_waiting_on_person_in_ready",
    "run_report_limit_resolution",
    "secondary_idle_watch",
    "shell_noexec_and_literal_for",
    "split_prerequisite_resume",
    "stale_worker_awake_idle",
    "stranded_nudge_recovery",
    "terminal_run_closure",
    "utility_haiku_5_5",
    "utility_sonnet_5_6",
    "work_item_history_attempt_story",
    "work_item_history_plain_timeline",
    "worker_ci_continuation",
    "worker_conversation_feed",
    "worker_effort_escalation_caps_at_large",
    "worker_pr_draft_publication",
    "worker_run_lifetime",
    "worker_stop_provenance",
    "zero_share_spawn_failure_streak_reset",
];

/// Flags that must never auto-expire: every `LastingOption`, `ExperimentFlag`, `RouteTrialFlag`, app-local option, and flag awaiting an owner decision.
pub const PROTECTED_NON_KILL_SWITCH_FLAGS: &[&str] = &[
    "openrouter_model_scoped_holds",
    "openrouter_response_host_check",
    "openrouter_week_scoped_spend_read",
    "agy_credit_aware",
    "auto_flag_cleanup",
    "background_coordinator",
    "bedrock_concurrency_cap",
    "bedrock_monthly_budget",
    "bedrock_opencode_trial_5pct",
    "bedrock_traffic_allocation",
    "blocking_waits",
    "blocking_waits_ab_split",
    "boss.engine.lockRecovery",
    "boss.uiStalls.monitoring",
    "ci_as_checkleft",
    "ci_as_checkleft_ab_split",
    "ci_fix_standard_tier_v2",
    "ci_fix_standard_tier_v2_ab_split",
    "claude_credit_aware",
    "client_network_api",
    "codex_credit_aware",
    "codex_reasoning_effort",
    "codex_reasoning_effort_ab_split",
    "codex_sandbox_enforced",
    "compact_build_output_v1",
    "compact_build_output_v1_ab_split",
    "containing_project_slim_v2",
    "containing_project_slim_v2_ab_split",
    "coordinator_autocompact",
    "coordinator_codex_auto_review",
    "coordinator_native_chat",
    "coordinator_size_rotation",
    "db_schema_floor_check",
    "driver_quota_background_sample",
    "editorial_controls",
    "exploration_subagent",
    "exploration_subagent_ab_split",
    "free_workers_during_ci_v1",
    "free_workers_during_ci_v1_ab_split",
    "kiro_experiment_enrolment",
    "merge_poller_sweep",
    "openrouter_opencode_acp",
    "openrouter_traffic_allocation",
    "openrouter_weekly_budget",
    "post_merge_followup_bar_v2",
    "post_merge_followup_bar_v2_ab_split",
    "post_merge_size_eligibility",
    "post_merge_size_eligibility_ab_split",
    "progression_agents",
    "remote_screenshot_capture",
    "review_fix_evidence_v1",
    "review_fix_evidence_v1_ab_split",
    "review_fix_severity_bar",
    "review_fix_severity_bar_ab_split",
    "review_guide_single_call_v4",
    "review_guide_single_call_v4_ab_split",
    "route_trial_fixture",
    "router_shadow",
    "single_review_pass",
    "single_review_pass_ab_split",
    "token_experiments",
    "worker_rpc_tier",
];

/// One expired kill switch and the recorded start of its current `on` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredKillSwitch {
    pub name: String,
    /// Unix epoch seconds when the switch entered (or was first observed in)
    /// its current `on` state.
    pub state_since_epoch_s: i64,
    /// `false` when the timestamp is an "on since at least" lower bound.
    pub state_since_exact: bool,
}

impl ExpiredKillSwitch {
    pub fn days_on(&self, now_epoch_s: i64) -> i64 {
        now_epoch_s.saturating_sub(self.state_since_epoch_s) / 86_400
    }
}

impl PartialEq<&str> for ExpiredKillSwitch {
    fn eq(&self, other: &&str) -> bool {
        self.name == *other
    }
}

impl PartialEq<ExpiredKillSwitch> for &str {
    fn eq(&self, other: &ExpiredKillSwitch) -> bool {
        *self == other.name
    }
}

impl AsRef<str> for ExpiredKillSwitch {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

/// Whether `name` is one of the flags the sweep must never expire.
pub fn is_protected_non_kill_switch(name: &str) -> bool {
    PROTECTED_NON_KILL_SWITCH_FLAGS.contains(&name)
}

/// Whether `name` is a legacy switch the sweep may expire.
pub fn is_classified_legacy_kill_switch(name: &str) -> bool {
    CLASSIFIED_LEGACY_KILL_SWITCHES.contains(&name)
}

/// Whether `name` belongs to a First Cleanup PR and is therefore outside the
/// sweep's scope.
pub fn is_first_cleanup_flag(name: &str) -> bool {
    FIRST_CLEANUP_FLAGS.contains(&name)
}

/// Whether `name` is any known kill switch (typed declarations are supplied by
/// the final program and checked separately).
pub fn is_legacy_kill_switch(name: &str) -> bool {
    is_classified_legacy_kill_switch(name) || is_first_cleanup_flag(name)
}

/// UTC epoch seconds at midnight on `date`.
pub fn flag_date_epoch_s(date: FlagDate) -> i64 {
    let year = i64::from(date.year);
    let month = i64::from(date.month);
    let day = i64::from(date.day);
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    days * 86_400
}

/// Whether a default-on typed kill switch has been off long enough, and is old
/// enough, for the owner decision chore.
pub fn default_off_decision_due(
    now_epoch_s: i64,
    added_on: FlagDate,
    default_enabled: bool,
    enabled: bool,
    state_since_epoch_s: Option<i64>,
) -> bool {
    default_enabled
        && !enabled
        && state_since_epoch_s
            .is_some_and(|since| now_epoch_s.saturating_sub(since) >= DEFAULT_OFF_DECISION_MIN_OFF_SECS)
        && now_epoch_s.saturating_sub(flag_date_epoch_s(added_on)) >= DEFAULT_OFF_DECISION_MIN_AGE_SECS
}

/// Whether a default-on typed kill switch is past the integrity backstop.
pub fn typed_kill_switch_is_overdue(now_epoch_s: i64, default_enabled: bool, added_on: FlagDate) -> bool {
    default_enabled && now_epoch_s.saturating_sub(flag_date_epoch_s(added_on)) > TYPED_KILL_SWITCH_INTEGRITY_SECS
}

/// UTC calendar date containing `epoch_s`.
pub fn flag_date_from_epoch_s(epoch_s: i64) -> FlagDate {
    let days = epoch_s.div_euclid(86_400);
    let shifted = days + 719_468;
    let era = if shifted >= 0 { shifted } else { shifted - 146_096 } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    FlagDate {
        year: year as u16,
        month: month as u8,
        day: day as u8,
    }
}
