//! Add independent entries with UTC YYYYMMDD_HHMM_name ids.
//! Never allocate another integer or edit existing ids. See docs/database-migrations.md.
use super::*;
use migrations::Migration;

/// Migrations at or below the compatibility floor whose functions have been
/// deleted. Every supported database records these ids without running them;
/// they stay known so a database that applied them still opens.
pub(super) const SQUASHED: &[&str] = &[
    "00000000_0000_v033_postmortem_signals",
    "00000000_0000_v034_operator_questions",
    "00000000_0000_v035_restore_reports",
    "00000000_0000_v036_question_summaries",
    "00000000_0000_v037_personas",
    "00000000_0000_v038_dispatch_wait_blocker",
    "00000000_0000_v039_ancestry_rearm",
    "00000000_0000_v040_queue_base",
    "00000000_0000_v041_requeue_timestamp",
    "00000000_0000_v042_guide_updates",
    "00000000_0000_v043_recovery_bookmarks",
    "00000000_0000_v044_pr_url_index",
    "00000000_0000_v045_pr_updated_at",
    "00000000_0000_v046_critical_provenance",
    "00000000_0000_v047_in_flight_index",
    "00000000_0000_v048_attention_index",
    "00000000_0000_v049_runtime_epoch",
    "00000000_0000_v050_semantic_turn",
    "00000000_0000_v051_ci_failure_identity",
    "00000000_0000_v052_progression_neighbourhood",
    "00000000_0000_v053_review_epoch",
    "00000000_0000_v054_parent_kind_index",
    "00000000_0000_v055_verdict_revision_index",
    "00000000_0000_v056_board_projection",
    "00000000_0000_v057_reserved",
    "00000000_0000_v058_board_triggers",
    "00000000_0000_v059_pr_anchor_rearm",
    "00000000_0000_v060_bookmark_prune",
    "20261009_1445_host_load_samples",
    "20261029_0314_task_status_audit",
    "20261029_0420_sol_selection",
    "20261029_0735_work_executions_item_kind_status_finished_idx",
    "20261029_1430_critical_requests",
    "20261029_1807_operator_question_stuck_classification",
    "20261029_1900_execution_waiting_human_history",
    "20261030_0900_sol_default_full_share",
    "20261102_1500_conflict_architectural_mismatch",
    "20261102_2105_recovery_fresh_start",
    "20261103_0501_preserved_execution_tip",
    "20261103_1200_task_stuck_daily_snapshots",
    "20261103_1800_execution_wait_history",
    "20261103_1800_operator_forced_admission",
    "20261104_0145_task_parking",
    "20261104_1700_workspace_lease_boundary",
    "20261105_1200_workspace_lease_generation",
    "20261106_1200_progression_grace_waived_at",
    "20261106_1205_execution_created_via",
    "20261106_1210_progression_candidate_views",
    "20261106_1500_spoke_hub_assignments_and_outbox",
    "20261107_0543_parking_membership",
    "20261107_0815_execution_bookmark_has_recovery_head",
    "20261107_1600_host_commands_run_idx",
    "20261107_1730_progression_grace_waived_at",
    "20261108_2100_legacy_destination_claims",
    "20261108_2100_parking_cancel_provenance",
    "20261109_0451_explicit_launch_focus",
    "20261109_1500_conflict_workspace_recovery",
    "20261109_1500_execution_bookmark_retire_prune_state",
    "20261109_1800_spoke_ingress_journal",
    "20261109_1930_preserved_archive_cleanup",
    "20261110_0730_wait_input_invalidation",
    "20261110_0755_legacy_store_cleanup",
    "20261110_1600_progression_actions",
    "20261110_1800_progression_ladder",
    "20261110_2300_prompt_confirmation",
    "20261111_1900_conflict_resolution_deferral",
    "20261111_2350_four_way_driver_split",
    "20261112_0001_conflict_ladder_outcomes",
    "20261112_1400_spoke_projection",
    "20261112_1900_spoke_turn_state",
    "20261112_1900_task_deferred_audit",
    "20261112_2315_spoke_applied_writes",
    "20261112_2330_spoke_custody",
    "20261113_0633_dispatch_failure_history",
    "20261114_1800_refresh_blocked_reason_audit_trigger",
    "20261115_0110_merge_evidence",
    "20261117_0210_operator_question_dismissal",
    "20261117_0212_no_op_completion_ready",
    "20261118_0258_execution_launch_failed",
    "20261118_0600_execution_state_transitions",
    "20261118_0918_board_runtime_epoch_run_finished",
    "20261118_1030_answer_proposed_edits",
    "20261118_1200_backfill_progression_launch_failed",
    "20261118_1200_execution_force_launched",
    "20261118_1200_merge_confirmed_revisions",
    "20261118_1530_execution_abandon_audit",
    "20261118_1700_task_auto_stop_ack",
    "20261118_2035_merge_intents",
    "20261120_0657_merge_intent_dequeues",
    "20261120_1032_cancel_provenance_columns",
    "20261120_1630_run_usage_unavailable",
    "20261120_2240_progression_cooldown_reset",
    "20261121_1651_task_pr_observation_audit",
    "20261121_1800_recurring_read_indexes",
    "20261121_1800_refresh_blocked_reason_audit_trigger_merged_base",
    "20261121_2000_fold_launch_flags_into_shares",
    "20261121_2100_postmortem_task_project_index",
    "20261122_0320_dependency_cycle_members",
    "20261122_0423_reconcile_history",
    "20261122_0432_execution_allocation_model",
    "20261122_0515_review_guide_retention_indexes",
    "20261122_0615_execution_superseded_by_pr",
    "20261122_0630_work_db_periodic_sweep_indexes",
    "20261122_0745_operator_question_supersede_close",
    "20261122_1600_tasks_merge_queue_live_idx",
    "20261123_1622_review_guide_terminal_observations",
    "20261123_1625_ci_merge_rebases",
    "20261123_1830_work_runs_created_at_epoch_idx",
    "20261127_2035_coordinator_usage_slices",
    "20261127_2050_execution_experiment_arms",
    "20261127_2052_driver_quota_snapshots",
    "20261127_2052_run_context_shape",
    "20261127_2130_execution_owner_task",
    "20261127_2200_pr_family_outcomes",
    "20261127_2200_review_batch_single_reviewer",
    "20261127_2215_coordinator_usage_facts",
    "20261127_2230_quota_token_captures",
    "20261127_2305_coordinator_usage_capture_state",
    "20261128_0230_operator_question_dispositions",
    "20261128_0235_coordinator_usage_facts_typed_and_indexes",
    "20261128_2019_run_tool_classes",
    "20261130_1500_coordinator_usage_context_events",
    "20261130_1510_pr_review_finding_dispositions",
    "20261130_1630_review_scope_decisions",
    "20261130_1700_clear_local_dispatch_hold",
    "20261130_1800_agy_reviewer_role",
    "20261130_1900_finding_disposition_confirmation_question",
    "20261130_1940_work_runs_created_at_idx",
    "20261130_1958_post_start_streak_state",
    "20261130_2100_progression_network_verification",
    "20261201_0200_resolve_unclearable_pr_base_attention",
    "20261201_0300_attention_bound_pr_at_raise",
    "20261201_0520_merge_intent_rearm",
    "20261201_0600_review_scope_decision_pr_links",
    "20261201_1800_held_back_finding_ids",
    "20261201_2300_explicit_start_queue",
    "20261202_0600_execution_provider_limit_cause",
    "20261202_0725_attention_group_lifecycle_cleanup",
    "20261202_0725_operator_question_links",
    "20261202_0929_review_scope_unbind_chores",
    "20261202_1300_attention_answer_actor",
    "20261202_1600_ci_repair_outcomes",
    "20261202_1800_ci_failure_detail",
    "20261202_1800_execution_owner_started_at",
    "20261202_1800_merge_blocking_board_journal",
    "20261202_2200_github_queue_departures",
    "20261203_0100_family_outcomes_first_green_at",
    "20261203_0516_operator_question_promotion_notifications",
    "20261203_0643_execution_launch_evidence",
    "20261203_0653_run_experiment_matches",
    "20261203_0721_pr_head_observation_generation",
    "20261203_1135_merge_repair_reviews",
    "20261203_1612_provider_credits",
    "20261203_1757_merge_intent_audit",
    "20261203_1945_conflict_declared_blocker",
    "20261203_2105_background_coordinator_gatekeeper",
    "20261204_0007_github_dequeue_identity",
    "20261204_0355_revision_ci_fix_target",
    "20261204_0800_gatekeeper_mutation_context",
    "20261204_1729_execution_guardrails",
    "20261204_1815_launch_evidence_instructions_and_options",
    "20261204_1824_background_coordinator_session_index",
    "20261204_1845_ci_remediations_board_journal",
    "20261204_2100_finding_decision_explanations",
    "20261204_2230_review_batch_driver_park",
    "20261204_2310_preserve_gatekeeper_questions",
    "20261205_1800_ci_granted_attempt",
    "20261205_1800_coordinator_usage_kind",
    "20261205_2230_five_way_driver_split",
    "20261206_0051_finding_identity",
    "20261206_0408_host_timing",
    "20261206_0415_work_executions_duration_window_idx",
    "20261206_0515_ci_failure_classifications",
    "20261206_0620_launch_evidence_instruction_channels",
    "20261206_1600_gatekeeper_evaluation_attempts",
    "20261206_1730_file_count_small_overage_allowances",
    "20261206_1919_gatekeeper_scoped_notes",
    "20261207_0015_migrate_deferred_scope_attentions",
    "20261207_0028_gatekeeper_question_withdrawal",
    "20261207_0045_ci_coordinator_judgement",
    "20261209_0022_auto_merge",
    "20261209_0145_auto_merge_decision_guards",
    "20261209_0251_merge_intent_revision_cause",
    "20261209_0415_gatekeeper_followup_proposals_trigger",
    "20261209_0430_followup_materializations",
    "20261209_2320_prerequisite_decision_state",
    "20261209_2358_execution_and_coordinator_effort",
    "20261210_0025_run_turn_timing",
    "20261210_0240_driver_quota_snapshot_windows",
    "20261210_0241_work_runs_usage_updated_at",
    "20261210_0454_automation_provenance_survives_deletion",
    "20261210_0545_merge_intent_review_fix_hold",
    "20261210_0817_board_doc_pointer_index",
    "20261211_0410_auto_merge_revision_hold",
    "20261211_1948_candidate_tasks",
    "20261211_2022_candidate_closures",
    "20261211_2100_deferred_scope_triage",
    "20261211_2132_project_plan_proposals",
    "20261211_2345_candidate_review",
    "20261212_0236_driver_quota_window_summary",
    "20261212_0503_driver_quota_window_model_scope",
    "20261212_1900_project_plan_editorial_review",
    "20261213_0000_project_plan_review_attempts",
    "20261213_0340_major_deferred_scope_owner_gate",
    "20261213_0345_merge_intent_clear_dequeue_on_end",
    "20261213_0500_origin_gaps",
    "20261213_2100_merge_intent_delta_review_hold",
    "20261213_2200_merge_github_retries",
    "20261214_0125_ci_observed_head_sha",
    "20261214_0125_work_executions_experiment_duration_indexes",
    "20261214_0311_gatekeeper_scoped_notes_sources",
    "20261214_0417_ci_remediations_revision_task_idx",
    "20261214_0437_board_runtime_indexes",
    "20261214_0710_route_decisions",
    "20261214_0730_ci_main_red_waits",
    "20261214_1200_merge_intent_clear_conflict_dequeue_on_end",
    "20261214_1200_progression_cooldown_event_indexes",
    "20261214_1630_execution_excluded_workspaces",
    "20261214_1920_task_history_observations",
    "20261214_2000_work_item_creation_provenance",
    "20261214_2120_merge_request_ended",
    "20261214_2230_review_guide_doc_only_files",
    "20261215_0200_friendly_merge_retry",
    "20261215_0335_candidate_owner_final",
    "20261215_0403_coordinator_history",
    "20261215_0439_gatekeeper_provenance_journal",
    "20261215_0535_work_item_history_timestamps",
    "20261215_0600_operator_question_ci_rerun",
    "20261215_0639_coordinator_threads",
    "20261215_0930_merge_conflict_owed_fixes",
    "20261215_1200_post_start_streak_intentional_outcomes",
    "20261215_1200_review_guide_terminal_disposition",
    "20261215_1200_utility_call_usage",
    "20261215_1609_fleet_episodes",
    "20261215_1827_driver_quota_credit_state",
    "20261215_2258_review_driver_recovery",
    "20261216_0332_post_start_streak_reset_boundaries",
    "20261216_2110_coordinator_thread_reconciliation",
    "20261216_2322_execution_completion_source",
    "20261217_1200_work_item_creation_triggers",
    "20261218_0700_execution_wait_resume",
    "20261218_1400_forwarded_question_rewrites",
    "20261218_1800_merge_head_bounce",
    "20261219_1400_work_item_target_repo",
];

pub(super) fn all() -> Vec<Migration> {
    // Versions 1..32 were squashed into the compatibility baseline.
    let mut migrations: Vec<_> = (1..=32)
        .map(|version| Migration {
            id: format!("00000000_0000_v{version:03}_baseline"),
            apply: |_| Ok(()),
        })
        .collect();
    migrations.extend(SQUASHED.iter().map(|id| Migration {
        id: (*id).into(),
        apply: |_| Ok(()),
    }));
    // Entries are ordered by the suffix after YYYYMMDD_HHMM_. Source order is
    // only for merge-conflict locality. The runner sorts by id.
    migrations.extend([
        Migration {
            id: boss_activity_ledger::MIGRATION_ID.into(),
            apply: |conn| {
                boss_activity_ledger::migrate(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "20261226_1000_activity_question_lifecycle".into(),
            apply: |conn| {
                boss_activity_ledger::migrate_question_lifecycle(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "20261222_1440_attention_source_execution_id".into(),
            apply: |conn| {
                if !table_has_column(conn, "work_attention_items", "source_execution_id")? {
                    conn.execute_batch(
                        "ALTER TABLE work_attention_items ADD COLUMN source_execution_id TEXT REFERENCES work_executions(id) ON DELETE SET NULL;",
                    )?;
                }
                Ok(())
            },
        },
        Migration {
            id: review_scope_gate::BACKFILL_MISSING_SCOPE_DECISIONS_MIGRATION_ID.into(),
            apply: review_scope_gate::migrate_backfill_missing_scope_decisions,
        },
        Migration {
            id: bedrock_budget::BEDROCK_DRIVER_INDEXES_MIGRATION_ID.into(),
            apply: bedrock_budget::migrate_driver_indexes,
        },
        Migration {
            id: bedrock_budget::BEDROCK_MONTHLY_USAGE_MIGRATION_ID.into(),
            apply: bedrock_budget::migrate,
        },
        Migration {
            id: "20261224_1327_bedrock_step_up_max_throttled_15pct".into(),
            apply: kiro_concurrency::migrate_bedrock_step_up_max_throttled_bps,
        },
        Migration {
            id: board_journal_scope::MIGRATION_ID.into(),
            apply: board_journal_scope::migrate,
        },
        Migration {
            id: crate::ci_continuation::NO_REPAIR_REASON_MIGRATION_ID.into(),
            apply: crate::ci_continuation::migrate_no_repair_reason,
        },
        Migration {
            id: "20261228_2240_ci_merge_preparation".into(),
            apply: crate::merge::merge_preparation::migrate,
        },
        Migration {
            id: comments::COMMENT_REVISION_FAILURES_MIGRATION_ID.into(),
            apply: comments::migrate_comment_revision_failures,
        },
        Migration {
            id: coordinator_chat_clear::MIGRATION_ID.into(),
            apply: coordinator_chat_clear::migrate,
        },
        Migration {
            id: schema_coordinator_history_import_markers::MIGRATION_ID.into(),
            apply: schema_coordinator_history_import_markers::migrate,
        },
        Migration {
            id: schema_coordinator_history_instance::MIGRATION_ID.into(),
            apply: schema_coordinator_history_instance::migrate,
        },
        Migration {
            id: coordinator::shared_facts::MIGRATION_ID.into(),
            apply: coordinator::shared_facts::migrate,
        },
        Migration {
            id: coordinator_threads::merge::MIGRATION_ID.into(),
            apply: coordinator_threads::merge::migrate,
        },
        Migration {
            id: coordinator_threads::lifecycle::FINISHED_AT_MIGRATION_ID.into(),
            apply: coordinator_threads::lifecycle::migrate_finished_at,
        },
        Migration {
            id: schema_coordinator_threads::OVERRIDES_MIGRATION_ID.into(),
            apply: schema_coordinator_threads::migrate_overrides,
        },
        Migration {
            id: coordinator_threads::lifecycle::MIGRATION_ID.into(),
            apply: coordinator_threads::lifecycle::migrate,
        },
        Migration {
            id: coordinator_threads::requests::MIGRATION_ID.into(),
            apply: coordinator_threads::requests::migrate,
        },
        Migration {
            id: coordinator::working_notes::MIGRATION_ID.into(),
            apply: coordinator::working_notes::migrate,
        },
        Migration {
            id: schema_design_question_cards::BINDING_MIGRATION_ID.into(),
            apply: schema_design_question_cards::migrate_binding,
        },
        Migration {
            id: schema_design_question_cards::MIGRATION_ID.into(),
            apply: schema_design_question_cards::migrate,
        },
        Migration {
            id: schema_design_question_lifecycle::MIGRATION_ID.into(),
            apply: schema_design_question_lifecycle::migrate,
        },
        Migration {
            id: driver_quota_history::WINDOW_AMOUNTS_MIGRATION_ID.into(),
            apply: driver_quota_history::migrate_window_amounts,
        },
        Migration {
            id: "20261229_0455_drop_boothby_and_magic_wand_tables".into(),
            apply: |conn| {
                conn.execute_batch(
                    "DROP TABLE IF EXISTS boothby_actions;
                     DROP TABLE IF EXISTS boothby_findings;
                     DROP TABLE IF EXISTS boothby_cursors;
                     DROP TABLE IF EXISTS boothby_passes;
                     DROP TABLE IF EXISTS magic_wand_dispatches;",
                )?;
                Ok(())
            },
        },
        Migration {
            id: execution::execution_pr_heads::MIGRATION_ID.into(),
            apply: execution::execution_pr_heads::migrate,
        },
        Migration {
            id: churn_split_exemption::MIGRATION_ID.into(),
            apply: churn_split_exemption::migrate,
        },
        Migration {
            id: explicit_start_requester::MIGRATION_ID.into(),
            apply: explicit_start_requester::migrate,
        },
        Migration {
            id: schema_forwarded_question_projection::MIGRATION_ID.into(),
            apply: schema_forwarded_question_projection::migrate,
        },
        Migration {
            id: host_timing::BRACKET_END_INDEX_MIGRATION_ID.into(),
            apply: host_timing::migrate_bracket_end_idx,
        },
        Migration {
            id: "20261230_0600_left_out_proposed_outcome".into(),
            apply: crate::left_out_work::migrate_proposed_outcome,
        },
        Migration {
            id: merge_freshness::MIGRATION_ID.into(),
            apply: merge_freshness::migrate,
        },
        Migration {
            id: "20261229_0000_merge_intent_review_runs".into(),
            apply: crate::merge::merge_intent_review_runs::migrate,
        },
        Migration {
            id: "20270101_1304_merge_intents_clear_dequeue_on_end_drop_flag".into(),
            apply: |conn| {
                if !table_exists(conn, "merge_intents")? || !table_exists(conn, "tasks")? {
                    return Ok(());
                }
                conn.execute_batch(
                    "DROP TRIGGER IF EXISTS merge_intents_clear_dequeue_on_end;
                     CREATE TRIGGER merge_intents_clear_dequeue_on_end
                     AFTER UPDATE OF status ON merge_intents
                     WHEN OLD.status = 'active' AND NEW.status != 'active'
                     BEGIN
                         UPDATE tasks
                         SET github_dequeue_reason = NULL,
                             github_dequeue_pr_url = NULL,
                             github_dequeue_at = NULL, github_dequeue_head_sha = NULL
                         WHERE id = NEW.work_item_id
                           AND github_dequeue_reason = 'merge_conflict'
                           AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = NEW.pr_url);
                     END;",
                )?;
                Ok(())
            },
        },
        Migration {
            id: crate::merge::merge_priority_label::MIGRATION_ID.into(),
            apply: crate::merge::merge_priority_label::migrate,
        },
        Migration {
            id: crate::ci::ci_queue_requeues::MIGRATION_ID.into(),
            apply: crate::ci::ci_queue_requeues::migrate,
        },
        Migration {
            id: crate::merge_end_withdrawal::MIGRATION_ID.into(),
            apply: crate::merge_end_withdrawal::migrate,
        },
        Migration {
            id: crate::review::non_blocking_finding_routing::MIGRATION_ID.into(),
            apply: crate::review::non_blocking_finding_routing::migrate,
        },
        Migration {
            id: crate::openrouter_run_index::MIGRATION_ID.into(),
            apply: crate::openrouter_run_index::migrate,
        },
        Migration {
            id: crate::owed_nudges::DECLARATION_ID_MIGRATION_ID.into(),
            apply: crate::owed_nudges::migrate_declaration_id,
        },
        Migration {
            id: crate::owed_nudges::MIGRATION_ID.into(),
            apply: crate::owed_nudges::migrate,
        },
        Migration {
            id: crate::paired_clients::MIGRATION_ID.into(),
            apply: crate::paired_clients::migrate,
        },
        Migration {
            id: crate::park_wake::BASIS_MIGRATION_ID.into(),
            apply: crate::park_wake::migrate_basis,
        },
        Migration {
            id: crate::park_wake::MIGRATION_ID.into(),
            apply: crate::park_wake::migrate,
        },
        Migration {
            id: crate::ci_continuation::MIGRATION_ID.into(),
            apply: crate::ci_continuation::migrate,
        },
        Migration {
            id: crate::draft_publication_watch::INTENT_EXECUTION_MIGRATION_ID.into(),
            apply: crate::draft_publication_watch::migrate_intent_execution,
        },
        Migration {
            id: crate::draft_publication_watch::MIGRATION_ID.into(),
            apply: crate::draft_publication_watch::migrate,
        },
        Migration {
            id: crate::draft_publication::MIGRATION_ID.into(),
            apply: crate::draft_publication::migrate,
        },
        Migration {
            id: crate::pr_draft_state::MIGRATION_ID.into(),
            apply: crate::pr_draft_state::migrate,
        },
        Migration {
            id: pr_metadata_followup_baseline::MIGRATION_ID.into(),
            apply: pr_metadata_followup_baseline::migrate,
        },
        Migration {
            id: project_plans::CORRECTION_MIGRATION_ID.into(),
            apply: project_plans::migrate_correction,
        },
        Migration {
            id: project_plans::MERGE_SIGNOFF_MIGRATION_ID.into(),
            apply: project_plans::migrate_merge_signoff,
        },
        Migration {
            id: crate::schema_provider_never_reached::MIGRATION_ID.into(),
            apply: crate::schema_provider_never_reached::migrate,
        },
        Migration {
            id: human_setup::MIGRATION_ID.into(),
            apply: human_setup::migrate,
        },
        Migration {
            id: review_guide_rejected_replies::MIGRATION_ID.into(),
            apply: review_guide_rejected_replies::migrate,
        },
        Migration {
            id: review_scope_gate::MERGE_HOLD_MIGRATION_ID.into(),
            apply: review_scope_gate::migrate_review_scope_decision_merge_hold,
        },
        Migration {
            id: "20261221_2321_review_skip_reason".into(),
            apply: crate::review_skip_policy::migrate_verdict_skip_reason,
        },
        Migration {
            id: crate::schema_provider_requests::MIGRATION_ID.into(),
            apply: crate::schema_provider_requests::migrate,
        },
        Migration {
            id: run_rows::RUN_READABLE_TEXT_ARRIVED_MIGRATION_ID.into(),
            apply: run_rows::migrate_run_readable_text_arrived,
        },
        Migration {
            id: run_report_limit::MIGRATION_ID.into(),
            apply: run_report_limit::migrate,
        },
        Migration {
            id: crate::runbook_schema::MIGRATION_ID.into(),
            apply: crate::runbook_schema::migrate,
        },
        Migration {
            id: "20261223_1700_scope_decision_board_invalidation".into(),
            apply: crate::review_waiting::migrate_scope_decision_invalidation,
        },
        Migration {
            id: "20261229_0635_sol_triggers_ignore_owner_question".into(),
            apply: driver_allocation::sol_selection::refresh_triggers,
        },
        Migration {
            id: recurring_read_indexes::PRODUCT_STATUS_INDEX_MIGRATION_ID.into(),
            apply: recurring_read_indexes::migrate_product_status_index,
        },
        Migration {
            id: attachments::REPLAY_KEY_MIGRATION_ID.into(),
            apply: attachments::migrate_caption_replay_key,
        },
        Migration {
            id: "20261229_0431_worker_stops".into(),
            apply: execution::worker_stops::migrate,
        },
    ]);
    migrations
}

#[cfg(test)]
mod tests {
    #[test]
    fn merge_intents_clear_dequeue_on_end_upgrade_ignores_retired_flag() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS merge_intents_clear_dequeue_on_end;
                 CREATE TRIGGER merge_intents_clear_dequeue_on_end
                 AFTER UPDATE OF status ON merge_intents
                 WHEN OLD.status = 'active' AND NEW.status != 'active'
                 BEGIN
                     UPDATE tasks
                     SET github_dequeue_reason = NULL,
                         github_dequeue_pr_url = NULL,
                         github_dequeue_at = NULL, github_dequeue_head_sha = NULL
                     WHERE id = NEW.work_item_id
                       AND github_dequeue_reason = 'merge_conflict'
                       AND COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_intent_end_reconciliation'), 1)
                       AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = NEW.pr_url);
                 END;
                 INSERT OR REPLACE INTO metadata (key, value) VALUES ('merge_intent_end_reconciliation', 'false');
                 DELETE FROM schema_migrations WHERE id = '20270101_1304_merge_intents_clear_dequeue_on_end_drop_flag';
                 INSERT INTO products (id, name, slug, status, created_at, updated_at)
                     VALUES ('p', 'p', 'p', 'active', '1', '1');
                 INSERT INTO tasks (id, product_id, kind, name, status, pr_url, github_dequeue_reason, github_dequeue_pr_url, github_dequeue_at, github_dequeue_head_sha, created_at, updated_at)
                     VALUES ('t', 'p', 'chore', 't', 'in_review', 'https://github.com/o/r/pull/1', 'merge_conflict', 'https://github.com/o/r/pull/1', '1', 'abc', '1', '1');
                 INSERT INTO merge_intents (id, work_item_id, pr_url, status, origin, approved_head_sha, created_at)
                     VALUES ('mi', 't', 'https://github.com/o/r/pull/1', 'active', 'human', 'abc', '1');",
            )
            .unwrap();
        }
        drop(db);

        let reopened = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = reopened.connect().unwrap();
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20270101_1304_merge_intents_clear_dequeue_on_end_drop_flag'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);

        conn.execute(
            "UPDATE merge_intents SET status = 'cancelled', ended_at = '2' WHERE id = 'mi'",
            [],
        )
        .unwrap();
        let reason: Option<String> = conn
            .query_row("SELECT github_dequeue_reason FROM tasks WHERE id = 't'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            reason, None,
            "ending the intent must clear merge_conflict dequeue state even when the retired metadata key is 'false'"
        );
        drop(conn);
        drop(dir);
    }

    #[test]
    fn drop_boothby_migration_removes_legacy_tables_and_is_repeatable() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE boothby_passes (id TEXT PRIMARY KEY);
             CREATE TABLE boothby_actions (id TEXT PRIMARY KEY, pass_id TEXT REFERENCES boothby_passes(id));
             CREATE TABLE boothby_findings (id TEXT PRIMARY KEY);
             CREATE TABLE boothby_cursors (source TEXT PRIMARY KEY);
             CREATE TABLE magic_wand_dispatches (id TEXT PRIMARY KEY);",
        )
        .unwrap();
        let migration = super::all()
            .into_iter()
            .find(|migration| migration.id == "20261229_0455_drop_boothby_and_magic_wand_tables")
            .unwrap();
        for _ in 0..2 {
            (migration.apply)(&conn).unwrap();
            let remaining: i64 = conn
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(remaining, 0);
        }
    }

    #[test]
    fn run_readable_text_arrived_migration_adds_nullable_column_without_inventing_values() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_has_column(&conn, "work_runs", "readable_text_arrived").unwrap(),
                "the current fixture already includes readable_text_arrived"
            );
            conn.execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                    VALUES ('p', 'p', 'p', 'active', '1', '1');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                    VALUES ('t', 'p', 'chore', 't', 'done', '1', '1');
                 INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                    VALUES ('e', 't', 'chore_implementation', 'completed', 'r', '1');
                 INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
                    VALUES ('r', 'e', 'a', 'completed', '1');
                 ALTER TABLE work_runs DROP COLUMN readable_text_arrived;
                 DELETE FROM schema_migrations WHERE id = '20261226_1232_run_readable_text_arrived';",
            )
            .unwrap();
            assert!(
                !super::super::table_has_column(&conn, "work_runs", "readable_text_arrived").unwrap(),
                "upgrade fixture must start without readable_text_arrived"
            );
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(
            super::super::table_has_column(&conn, "work_runs", "readable_text_arrived").unwrap(),
            "opening an older database must add readable_text_arrived"
        );
        let value: Option<i64> = conn
            .query_row(
                "SELECT readable_text_arrived FROM work_runs WHERE id = 'r'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(value, None, "existing rows must remain NULL, never backfilled");
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261226_1232_run_readable_text_arrived'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }

    #[test]
    fn review_scope_merge_hold_migration_adds_column_on_upgrade() {
        let id = super::super::review_scope_gate::MERGE_HOLD_MIGRATION_ID;
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch("ALTER TABLE pr_review_scope_decisions DROP COLUMN holds_merge_intent")
                .unwrap();
            conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [id])
                .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_has_column(&conn, "pr_review_scope_decisions", "holds_merge_intent").unwrap());
        drop(dir);
    }

    #[test]
    fn paired_clients_migration_creates_tables_and_indexes_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let schema = |conn: &rusqlite::Connection| {
            let mut statement = conn
                .prepare(
                    "SELECT type, name, sql FROM sqlite_master
                 WHERE tbl_name IN ('paired_client_invites', 'paired_clients')
                 ORDER BY type, name",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let expected_schema = schema(&db.connect().unwrap());
        {
            let conn = db.connect().unwrap();
            assert!(super::super::table_exists(&conn, "paired_client_invites").unwrap());
            assert!(super::super::table_exists(&conn, "paired_clients").unwrap());
            conn.execute_batch(&format!(
                "DROP TABLE paired_clients;
                 DROP TABLE paired_client_invites;
                 DELETE FROM schema_migrations WHERE id = '{}';",
                super::super::paired_clients::MIGRATION_ID,
            ))
            .unwrap();
            assert!(!super::super::table_exists(&conn, "paired_client_invites").unwrap());
            assert!(!super::super::table_exists(&conn, "paired_clients").unwrap());
        }
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        {
            let conn = upgraded.connect().unwrap();
            assert!(super::super::table_exists(&conn, "paired_client_invites").unwrap());
            assert!(super::super::table_exists(&conn, "paired_clients").unwrap());
            assert_eq!(schema(&conn), expected_schema);
            let applied: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                    [super::super::paired_clients::MIGRATION_ID],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(applied, 1, "the upgrade must record the named migration");
        }
        let invite = upgraded
            .create_paired_client_invite(
                &crate::CreatePairedClientInviteInput::builder()
                    .invite_id("upgrade-invite")
                    .label("Phone")
                    .secret_sha256([1; 32])
                    .created_at(100)
                    .expires_at(200)
                    .build(),
            )
            .unwrap();
        let outcome = upgraded
            .redeem_paired_client_invite(
                &crate::RedeemPairedClientInviteInput::builder()
                    .secret_sha256(invite.secret_sha256)
                    .device_id("upgrade-device")
                    .device_name("Phone")
                    .platform("ios")
                    .token_sha256([2; 32])
                    .now_epoch_s(110)
                    .max_failed_attempts(5)
                    .build(),
            )
            .unwrap();
        assert!(matches!(outcome, crate::RedeemPairedClientInviteOutcome::Redeemed(_)));
        assert_eq!(
            upgraded.revoke_paired_client("upgrade-device", 120).unwrap(),
            crate::RevokePairedClientOutcome::Revoked
        );
        drop(upgraded);

        let reopened = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = reopened.connect().unwrap();
        assert!(super::super::table_exists(&conn, "paired_client_invites").unwrap());
        assert!(super::super::table_exists(&conn, "paired_clients").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [super::super::paired_clients::MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        assert_eq!(schema(&conn), expected_schema);
        drop(conn);
        assert_eq!(
            reopened
                .get_paired_client("upgrade-device")
                .unwrap()
                .unwrap()
                .revoked_at,
            Some(120)
        );
        assert_eq!(
            reopened
                .get_paired_client_invite("upgrade-invite")
                .unwrap()
                .unwrap()
                .redeemed_at,
            Some(110)
        );
        drop(dir);
    }
}
