//! Add independent entries with UTC YYYYMMDD_HHMM_name ids and no legacy version.
//! Never allocate another integer or edit existing ids. See docs/database-migrations.md.
use super::*;
use migrations::Migration;

pub(super) fn all() -> Vec<Migration> {
    // Versions 1..32 were squashed into the compatibility baseline.
    let mut migrations: Vec<_> = (1..=32)
        .map(|version| Migration {
            id: format!("00000000_0000_v{version:03}_baseline"),
            legacy_version: Some(version),
            apply: |_| Ok(()),
        })
        .collect();
    // Frozen 00000000_0000_vNNN_* ids stay first in version order; named
    // entries follow by the suffix after YYYYMMDD_HHMM_. Source order is
    // only for merge-conflict locality. The runner sorts by id.
    migrations.extend([
        Migration {
            id: "00000000_0000_v033_postmortem_signals".into(),
            legacy_version: Some(33),
            apply: |conn| {
                project_postmortem::migrate_project_postmortem_signals(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v034_operator_questions".into(),
            legacy_version: Some(34),
            apply: |conn| {
                pr_flow::migrate_operator_questions(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v035_restore_reports".into(),
            legacy_version: Some(35),
            apply: |conn| {
                conn.execute_batch("CREATE TABLE execution_restore_reports (execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE, report TEXT NOT NULL)")?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v036_question_summaries".into(),
            legacy_version: Some(36),
            apply: |conn| {
                // Schema 36 refreshes existing question views with the declaring run's summary.
                pr_flow::migrate_operator_questions(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v037_personas".into(),
            legacy_version: Some(37),
            apply: |conn| {
                personas::migrate(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v038_dispatch_wait_blocker".into(),
            legacy_version: Some(38),
            apply: |conn| {
                conn.execute_batch("ALTER TABLE work_executions ADD COLUMN dispatch_wait_blocker_id TEXT")?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v039_ancestry_rearm".into(),
            legacy_version: Some(39),
            apply: |conn| {
                // Data only: restart items blocked by the false ancestry failure.
                execution_recovery_rearm::migrate(conn, execution_recovery_rearm::is_false_not_descended_blocker)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v040_queue_base".into(),
            legacy_version: Some(40),
            apply: |conn| {
                conn.execute_batch("ALTER TABLE ci_remediations ADD COLUMN queue_base_sha TEXT")?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v041_requeue_timestamp".into(),
            legacy_version: Some(41),
            apply: |conn| {
                conn.execute_batch("ALTER TABLE ci_remediations ADD COLUMN requeue_enqueued_at INTEGER")?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v042_guide_updates".into(),
            legacy_version: Some(42),
            apply: |conn| {
                review_guide_jobs::guide_updates::migrate(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v043_recovery_bookmarks".into(),
            legacy_version: Some(43),
            apply: |conn| {
                conn.execute_batch(EXECUTION_BOOKMARK_COLUMNS_43)?;
                // Restart items wedged by baseline loss or diverged pointers.
                execution_recovery_rearm::migrate(
                    conn,
                    boss_engine_recovery::execution_bookmark::is_legacy_reconcilable_blocker,
                )?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v044_pr_url_index".into(),
            legacy_version: Some(44),
            apply: |conn| {
                conn.execute_batch(TASKS_PR_URL_INDEX_SQL)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v045_pr_updated_at".into(),
            legacy_version: Some(45),
            apply: |conn| {
                conn.execute_batch(TASKS_PR_UPDATED_AT_45)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v046_critical_provenance".into(),
            legacy_version: Some(46),
            apply: |conn| {
                if !table_has_column(conn, "tasks", "critical_set_by")? {
                    conn.execute_batch(TASKS_CRITICAL_PROVENANCE_46)?;
                }
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v047_in_flight_index".into(),
            legacy_version: Some(47),
            apply: |conn| {
                conn.execute_batch(IN_FLIGHT_WORKSPACES_INDEX_SQL)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v048_attention_index".into(),
            legacy_version: Some(48),
            apply: |conn| {
                conn.execute_batch(ATTENTION_OPEN_KIND_INDEX_SQL)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v049_runtime_epoch".into(),
            legacy_version: Some(49),
            apply: |conn| {
                conn.execute_batch(BOARD_RUNTIME_EPOCH_49)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v050_semantic_turn".into(),
            legacy_version: Some(50),
            apply: |conn| {
                if !table_has_column(conn, "work_runs", "semantic_turn_condition")? {
                    conn.execute_batch(WORK_RUNS_SEMANTIC_TURN_CONDITION_50)?;
                }
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v051_ci_failure_identity".into(),
            legacy_version: Some(51),
            apply: |conn| {
                ci_failure_identity::migrate(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v052_progression_neighbourhood".into(),
            legacy_version: Some(52),
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "progression_neighbourhood")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN progression_neighbourhood TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v053_review_epoch".into(),
            legacy_version: Some(53),
            apply: |conn| {
                conn.execute_batch(BOARD_REVIEW_EPOCH_53)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v054_parent_kind_index".into(),
            legacy_version: Some(54),
            apply: |conn| {
                conn.execute_batch(TASKS_PARENT_KIND_INDEX_54)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v055_verdict_revision_index".into(),
            legacy_version: Some(55),
            apply: |conn| {
                conn.execute_batch(VERDICT_REVISION_INDEX_55)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v056_board_projection".into(),
            legacy_version: Some(56),
            apply: |conn| {
                board_projection_schema::migrate(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v057_reserved".into(),
            legacy_version: Some(57),
            apply: |_| {
                // Version 57 had no separate schema step.
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v058_board_triggers".into(),
            legacy_version: Some(58),
            apply: |conn| {
                board_projection_schema::refine_triggers(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v059_pr_anchor_rearm".into(),
            legacy_version: Some(59),
            apply: |conn| {
                execution_recovery_rearm::migrate(
                    conn,
                    execution_recovery_rearm::is_legacy_pr_anchor_blocker,
                )?;
                Ok(())
            },
        },
        Migration {
            id: "00000000_0000_v060_bookmark_prune".into(),
            legacy_version: Some(60),
            apply: |conn| {
                if !table_has_column(conn, "execution_bookmarks", "prune_checked_at")? {
                    conn.execute_batch(EXECUTION_BOOKMARK_PRUNE_COLUMNS_60)?;
                }
                Ok(())
            },
        },
        Migration {
            id: boss_activity_ledger::MIGRATION_ID.into(),
            legacy_version: None,
            apply: |conn| {
                boss_activity_ledger::migrate(conn)?;
                Ok(())
            },
        },
        Migration {
            id: "20261226_1000_activity_question_lifecycle".into(),
            legacy_version: None,
            apply: |conn| {
                boss_activity_ledger::migrate_question_lifecycle(conn)?;
                Ok(())
            },
        },
        Migration {
            id: review_drivers::AGY_REVIEWER_ROLE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_drivers::migrate_agy_reviewer_role,
        },
        Migration {
            id: comment_thread_entries::PROPOSED_EDIT_MIGRATION_ID.into(),
            legacy_version: None,
            apply: comment_thread_entries::migrate_proposed_edits,
        },
        Migration {
            id: attentions::ANSWER_ACTOR_MIGRATION_ID.into(),
            legacy_version: None,
            apply: attentions::migrate_answer_actor,
        },
        Migration {
            id: "20261201_0300_attention_bound_pr_at_raise".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_attention_items", "bound_pr_url_at_raise")? {
                    conn.execute_batch("ALTER TABLE work_attention_items ADD COLUMN bound_pr_url_at_raise TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: attentions::lifecycle::MIGRATION_ID.into(),
            legacy_version: None,
            apply: attentions::lifecycle::migrate,
        },
        Migration {
            id: "20261222_1440_attention_source_execution_id".into(),
            legacy_version: None,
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
            id: auto_merge_migration::MIGRATION_ID.into(),
            legacy_version: None,
            apply: auto_merge_migration::migrate,
        },
        Migration {
            id: "20261209_0145_auto_merge_decision_guards".into(),
            legacy_version: None,
            apply: auto_merge_migration::migrate_decision_guards,
        },
        Migration {
            id: auto_merge_migration::REVISION_HOLD_MIGRATION_ID.into(),
            legacy_version: None,
            apply: auto_merge_migration::migrate_revision_hold,
        },
        Migration {
            id: schema_automation_provenance::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_automation_provenance::migrate,
        },
        Migration {
            id: review_scope_gate::BACKFILL_MISSING_SCOPE_DECISIONS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_backfill_missing_scope_decisions,
        },
        Migration {
            id: "20261118_1200_backfill_progression_launch_failed".into(),
            legacy_version: None,
            apply: |conn| {
                // Runs that failed before the marker existed were classified by
                // their pre-start count or missing start time; record that
                // classification so the predicate no longer needs the count.
                conn.execute_batch(
                    "UPDATE work_executions SET launch_failed = 1
                     WHERE kind = 'progression' AND status = 'failed' AND launch_failed = 0
                       AND (pre_start_failure_count > 0 OR started_at IS NULL)",
                )?;
                Ok(())
            },
        },
        Migration {
            id: schema_gatekeeper::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper::migrate,
        },
        Migration {
            id: bg_coordinator::MIGRATION_ID.into(),
            legacy_version: None,
            apply: bg_coordinator::migrate,
        },
        Migration {
            id: bedrock_budget::BEDROCK_DRIVER_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: bedrock_budget::migrate_driver_indexes,
        },
        Migration {
            id: bedrock_budget::BEDROCK_MONTHLY_USAGE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: bedrock_budget::migrate,
        },
        Migration {
            id: "20261224_1327_bedrock_step_up_max_throttled_15pct".into(),
            legacy_version: None,
            apply: kiro_concurrency::migrate_bedrock_step_up_max_throttled_bps,
        },
        Migration {
            id: "20261210_0817_board_doc_pointer_index".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_tasks_board_doc_pointer ON tasks(product_id, id)
                     WHERE doc_path IS NOT NULL",
                )?;
                Ok(())
            },
        },
        Migration {
            id: "20261118_0918_board_runtime_epoch_run_finished".into(),
            legacy_version: None,
            apply: queued_display::migrate,
        },
        Migration {
            id: recurring_read_indexes::BOARD_RUNTIME_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: recurring_read_indexes::migrate_board_runtime_indexes,
        },
        Migration {
            id: cancel_provenance::MIGRATION_ID.into(),
            legacy_version: None,
            apply: cancel_provenance::migrate,
        },
        Migration {
            id: candidate_closures::MIGRATION_ID.into(),
            legacy_version: None,
            apply: candidate_closures::migrate,
        },
        Migration {
            id: "20261215_0335_candidate_owner_final".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "candidate_tasks", "owner_final")? {
                    conn.execute_batch(
                        "ALTER TABLE candidate_tasks ADD COLUMN owner_final INTEGER NOT NULL DEFAULT 0 CHECK (owner_final IN (0, 1));",
                    )?;
                }
                Ok(())
            },
        },
        Migration {
            id: crate::candidate_review::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::candidate_review::migrate,
        },
        Migration {
            id: candidate_tasks::MIGRATION_ID.into(),
            legacy_version: None,
            apply: candidate_tasks::migrate,
        },
        Migration {
            id: crate::ci_continuation::NO_REPAIR_REASON_MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::ci_continuation::migrate_no_repair_reason,
        },
        Migration {
            id: ci_coordinator_judgement::MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_coordinator_judgement::migrate,
        },
        Migration {
            id: ci_failure_classifications::MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_failure_classifications::migrate,
        },
        Migration {
            id: "20261202_1800_ci_failure_detail".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "ci_remediations", "failure_detail")? {
                    conn.execute_batch("ALTER TABLE ci_remediations ADD COLUMN failure_detail TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: "20261205_1800_ci_granted_attempt".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "ci_remediations", "human_granted")? {
                    conn.execute_batch(
                        "ALTER TABLE ci_remediations ADD COLUMN human_granted INTEGER NOT NULL DEFAULT 0",
                    )?;
                }
                Ok(())
            },
        },
        Migration {
            id: ci_main_red_wait::MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_main_red_wait::migrate,
        },
        Migration {
            id: ci_merge_rebase::MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_merge_rebase::migrate,
        },
        Migration {
            id: "20261214_0125_ci_observed_head_sha".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "tasks", "ci_observed_head_sha")? {
                    conn.execute_batch("ALTER TABLE tasks ADD COLUMN ci_observed_head_sha TEXT")?;
                }
                conn.execute_batch(
                    "UPDATE tasks
                        SET ci_observed_head_sha = pr_head_sha
                      WHERE ci_observed_head_sha IS NULL
                        AND NULLIF(TRIM(pr_head_sha), '') IS NOT NULL
                        AND ci_required_state IS NOT NULL;",
                )?;
                Ok(())
            },
        },
        Migration {
            id: merge_blocking::CI_REMEDIATIONS_BOARD_JOURNAL_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_blocking::migrate_ci_remediations_board_journal,
        },
        Migration {
            id: ci_repair_outcomes::REVISION_TASK_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_repair_outcomes::migrate_revision_task_index,
        },
        Migration {
            id: ci_repair_outcomes::MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_repair_outcomes::migrate,
        },
        Migration {
            id: unverified_local_workers::CLEAR_LEGACY_HOLD_MIGRATION_ID.into(),
            legacy_version: None,
            apply: unverified_local_workers::migrate_clear_legacy_dispatch_hold,
        },
        Migration {
            id: conflict_mismatch::MIGRATION_ID.into(),
            legacy_version: None,
            apply: conflict_mismatch::migrate,
        },
        Migration {
            id: conflict_stop::DECLARED_BLOCKER_MIGRATION_ID.into(),
            legacy_version: None,
            apply: conflict_stop::migrate_declared_blocker,
        },
        Migration {
            id: "20261112_0001_conflict_ladder_outcomes".into(),
            legacy_version: None,
            apply: conflict_ladder_telemetry::migrate,
        },
        Migration {
            id: conflict_deferral::MIGRATION_ID.into(),
            legacy_version: None,
            apply: conflict_deferral::migrate,
        },
        Migration {
            id: conflict_stop::MIGRATION_ID.into(),
            legacy_version: None,
            apply: conflict_stop::migrate,
        },
        Migration {
            id: coordinator_chat_clear::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_chat_clear::migrate,
        },
        Migration {
            id: schema_coordinator_history::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_coordinator_history::migrate,
        },
        Migration {
            id: schema_coordinator_history_import_markers::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_coordinator_history_import_markers::migrate,
        },
        Migration {
            id: schema_coordinator_history_instance::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_coordinator_history_instance::migrate,
        },
        Migration {
            id: coordinator::shared_facts::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator::shared_facts::migrate,
        },
        Migration {
            id: coordinator_threads::merge::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_threads::merge::migrate,
        },
        Migration {
            id: coordinator_threads::lifecycle::FINISHED_AT_MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_threads::lifecycle::migrate_finished_at,
        },
        Migration {
            id: schema_coordinator_threads::OVERRIDES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_coordinator_threads::migrate_overrides,
        },
        Migration {
            id: coordinator_threads::reconciliation::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_threads::reconciliation::migrate,
        },
        Migration {
            id: coordinator_threads::lifecycle::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_threads::lifecycle::migrate,
        },
        Migration {
            id: coordinator_threads::requests::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_threads::requests::migrate,
        },
        Migration {
            id: schema_coordinator_threads::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_coordinator_threads::migrate,
        },
        Migration {
            id: "20261127_2305_coordinator_usage_capture_state".into(),
            legacy_version: None,
            apply: coordinator_usage::migrate_capture_state,
        },
        Migration {
            id: coordinator_usage::CONTEXT_EVENTS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_usage::migrate_context_events,
        },
        Migration {
            id: "20261127_2215_coordinator_usage_facts".into(),
            legacy_version: None,
            apply: coordinator_usage::migrate_facts,
        },
        Migration {
            id: coordinator_usage::FACTS_TYPED_AND_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_usage::migrate_facts_typed_and_indexes,
        },
        Migration {
            id: coordinator_usage::KIND_MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_usage::migrate_kind,
        },
        Migration {
            id: coordinator_usage::MIGRATION_ID.into(),
            legacy_version: None,
            apply: coordinator_usage::migrate,
        },
        Migration {
            id: "20261029_1430_critical_requests".into(),
            legacy_version: None,
            apply: critical_requests::migrate,
        },
        Migration {
            id: crate::deferred_scope_triage::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::deferred_scope_triage::migrate,
        },
        Migration {
            id: crate::work_dependencies::cycle::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::work_dependencies::cycle::migrate,
        },
        Migration {
            id: "20261113_0633_dispatch_failure_history".into(),
            legacy_version: None,
            apply: pre_start_failure::migrate_dispatch_failure_history,
        },
        Migration {
            id: driver_quota_history::CREDITS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_quota_history::migrate_credits,
        },
        Migration {
            id: driver_quota_history::WINDOWS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_quota_history::migrate_windows,
        },
        Migration {
            id: driver_quota_history::MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_quota_history::migrate,
        },
        Migration {
            id: driver_quota_history::WINDOW_AMOUNTS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_quota_history::migrate_window_amounts,
        },
        Migration {
            id: "20261212_0503_driver_quota_window_model_scope".into(),
            legacy_version: None,
            apply: driver_quota_history::migrate_window_model_scope,
        },
        Migration {
            id: driver_quota_history::SUMMARY_MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_quota_history::migrate_window_summary,
        },
        Migration {
            id: "20261229_0455_drop_boothby_and_magic_wand_tables".into(),
            legacy_version: None,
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
            id: task_status_audit::EXECUTION_ABANDON_MIGRATION_ID.into(),
            legacy_version: None,
            apply: task_status_audit::migrate_execution_abandon,
        },
        Migration {
            id: "20261122_0432_execution_allocation_model".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "execution_driver_decisions", "model")? {
                    conn.execute_batch("ALTER TABLE execution_driver_decisions ADD COLUMN model TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: execution_launch_config::EXECUTION_AND_COORDINATOR_EFFORT_MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_launch_config::migrate_execution_and_coordinator_effort,
        },
        Migration {
            id: execution_bookmarks::HAS_RECOVERY_HEAD_MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_bookmarks::migrate_has_recovery_head,
        },
        Migration {
            id: execution_bookmarks::RETIRE_PRUNE_STATE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_bookmarks::migrate_retire_prune_state,
        },
        Migration {
            id: "20261216_2322_execution_completion_source".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "completion_source")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN completion_source TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: progression_candidates::EXECUTION_PROVENANCE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_candidates::migrate_execution_provenance,
        },
        Migration {
            id: "20261214_1630_execution_excluded_workspaces".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS execution_excluded_workspaces (
                        execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
                        workspace_id TEXT NOT NULL,
                        created_at TEXT NOT NULL,
                        PRIMARY KEY (execution_id, workspace_id)
                    )",
                )?;
                Ok(())
            },
        },
        Migration {
            id: "20261127_2050_execution_experiment_arms".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "experiment_arms")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN experiment_arms TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: "20261118_1200_execution_force_launched".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "force_launched")? {
                    conn.execute_batch(
                        "ALTER TABLE work_executions ADD COLUMN force_launched INTEGER NOT NULL DEFAULT 0",
                    )?;
                }
                Ok(())
            },
        },
        Migration {
            id: execution_guardrails::MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_guardrails::migrate,
        },
        Migration {
            id: "20261203_0643_execution_launch_evidence".into(),
            legacy_version: None,
            apply: launch_evidence::migrate,
        },
        Migration {
            id: "20261118_0258_execution_launch_failed".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "launch_failed")? {
                    conn.execute_batch(
                        "ALTER TABLE work_executions ADD COLUMN launch_failed INTEGER NOT NULL DEFAULT 0",
                    )?;
                }
                Ok(())
            },
        },
        Migration {
            id: "20261202_1800_execution_owner_started_at".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "owner_started_at")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN owner_started_at TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: cost_report_db::OWNER_TASK_MIGRATION_ID.into(),
            legacy_version: None,
            apply: cost_report_db::migrate_execution_owner_task,
        },
        Migration {
            id: "20261202_0600_execution_provider_limit_cause".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "terminal_cause")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN terminal_cause TEXT")?;
                }
                if !table_has_column(conn, "work_executions", "provider_resume_id")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN provider_resume_id TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: churn_split_exemption::MIGRATION_ID.into(),
            legacy_version: None,
            apply: churn_split_exemption::migrate,
        },
        Migration {
            id: wait_diagnostics::MIGRATION_ID.into(),
            legacy_version: None,
            apply: wait_diagnostics::migrate,
        },
        Migration {
            id: "20261122_0615_execution_superseded_by_pr".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_executions", "superseded_by_pr")? {
                    conn.execute_batch("ALTER TABLE work_executions ADD COLUMN superseded_by_pr TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: execution_wait_history::MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_wait_history::migrate,
        },
        Migration {
            id: execution_wait_resume::MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_wait_resume::migrate,
        },
        Migration {
            id: "20261029_1900_execution_waiting_human_history".into(),
            legacy_version: None,
            apply: stuck_report::migrate_wait_history,
        },
        Migration {
            id: "20261109_0451_explicit_launch_focus".into(),
            legacy_version: None,
            apply: dispatch_focus::migrate_explicit_launch,
        },
        Migration {
            id: explicit_start_queue::MIGRATION_ID.into(),
            legacy_version: None,
            apply: explicit_start_queue::migrate,
        },
        Migration {
            id: family_outcomes::FIRST_GREEN_MIGRATION_ID.into(),
            legacy_version: None,
            apply: family_outcomes::migrate_first_green_at,
        },
        Migration {
            id: file_count_allowance::MIGRATION_ID.into(),
            legacy_version: None,
            apply: file_count_allowance::migrate,
        },
        Migration {
            id: "20261204_2100_finding_decision_explanations".into(),
            legacy_version: None,
            apply: finding_decision::migrate,
        },
        Migration {
            id: finding_confirmation::MIGRATION_ID.into(),
            legacy_version: None,
            apply: finding_confirmation::migrate,
        },
        Migration {
            id: finding_identity::MIGRATION_ID.into(),
            legacy_version: None,
            apply: finding_identity::migrate,
        },
        Migration {
            id: driver_allocation::traffic_split_migration::FIVE_WAY_MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_allocation::traffic_split_migration::migrate_five_way,
        },
        Migration {
            id: schema_fleet_episodes::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_fleet_episodes::migrate,
        },
        Migration {
            id: driver_allocation::launch_flag_fold_migration::MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_allocation::launch_flag_fold_migration::migrate,
        },
        Migration {
            id: schema_gatekeeper::FOLLOWUP_MATERIALIZATIONS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper::migrate_followup_materializations,
        },
        Migration {
            id: crate::forwarded_question::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::forwarded_question::migrate,
        },
        Migration {
            id: driver_allocation::traffic_split_migration::MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_allocation::traffic_split_migration::migrate,
        },
        Migration {
            id: "20261215_0200_friendly_merge_retry".into(),
            legacy_version: None,
            apply: merge_intent::migrate_retry_display,
        },
        Migration {
            id: schema_gatekeeper::EVALUATION_ATTEMPTS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper::migrate_evaluation_attempts,
        },
        Migration {
            id: schema_gatekeeper::FOLLOWUP_PROPOSALS_TRIGGER_MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper::migrate_followup_proposals_trigger,
        },
        Migration {
            id: schema_gatekeeper_guard::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper_guard::migrate,
        },
        Migration {
            id: "20261215_0439_gatekeeper_provenance_journal".into(),
            legacy_version: None,
            apply: work_provenance::install_journal_triggers,
        },
        Migration {
            id: schema_gatekeeper_withdrawal::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper_withdrawal::migrate,
        },
        Migration {
            id: "20261206_1919_gatekeeper_scoped_notes".into(),
            legacy_version: None,
            apply: |conn| {
                // The old shared note mixed item-specific and session state;
                // its scope cannot safely be inferred. Audit rows remain intact.
                conn.execute("DELETE FROM metadata WHERE key = 'bg_coordinator.notes'", [])?;
                Ok(())
            },
        },
        Migration {
            id: "20261214_0311_gatekeeper_scoped_notes_sources".into(),
            legacy_version: None,
            apply: |conn| {
                // Remove any attribution map left behind when the legacy shared note
                // was cleared, without disturbing maps written for new `--session` notes.
                conn.execute(
                    "DELETE FROM metadata
                     WHERE key = 'bg_coordinator.notes_event_ids'
                       AND NOT EXISTS (SELECT 1 FROM metadata WHERE key = 'bg_coordinator.notes')",
                    [],
                )?;
                Ok(())
            },
        },
        Migration {
            id: crate::github_dequeue_identity::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::github_dequeue_identity::migrate,
        },
        Migration {
            id: merge_blocking::QUEUE_DEPARTURES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_blocking::migrate_github_queue_departures,
        },
        Migration {
            id: review_verdicts::HELD_BACK_FINDING_IDS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_verdicts::migrate_held_back_finding_ids,
        },
        Migration {
            id: spoke_hub::RUN_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_hub::migrate_host_commands_run_idx,
        },
        Migration {
            id: host_load_db::MIGRATION_ID.into(),
            legacy_version: None,
            apply: host_load_db::migrate,
        },
        Migration {
            id: host_timing::MIGRATION_ID.into(),
            legacy_version: None,
            apply: host_timing::migrate,
        },
        Migration {
            id: "20261206_0620_launch_evidence_instruction_channels".into(),
            legacy_version: None,
            apply: launch_evidence::migrate_instruction_channels,
        },
        Migration {
            id: "20261204_1815_launch_evidence_instructions_and_options".into(),
            legacy_version: None,
            apply: launch_evidence::migrate_instructions_and_options,
        },
        Migration {
            id: spoke_hub::LEGACY_DESTINATION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_hub::migrate_legacy_destinations,
        },
        Migration {
            id: legacy_store_cleanup::MIGRATION_ID.into(),
            legacy_version: None,
            apply: legacy_store_cleanup::migrate,
        },
        Migration {
            id: deferred_scope_owner_gate::MIGRATION_ID.into(),
            legacy_version: None,
            apply: deferred_scope_owner_gate::migrate,
        },
        Migration {
            id: merge_blocking::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_blocking::migrate,
        },
        Migration {
            id: merge_conflict_merging::CONFIRMED_REVISIONS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_conflict_merging::migrate_confirmed_revisions,
        },
        Migration {
            id: merge_conflict_handoff::OWED_FIX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_conflict_handoff::migrate_owed_fixes,
        },
        Migration {
            id: merge_evidence::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_evidence::migrate,
        },
        Migration {
            id: merge_freshness::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_freshness::migrate,
        },
        Migration {
            id: crate::merge_retry::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::merge_retry::migrate,
        },
        Migration {
            id: "20261218_1800_merge_head_bounce".into(),
            legacy_version: None,
            apply: crate::merge_head_bounce::migrate,
        },
        Migration {
            id: merge_intent_audit::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent_audit::migrate,
        },
        Migration {
            id: merge_intent::CLEAR_CONFLICT_DEQUEUE_ON_END_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent::migrate_clear_conflict_dequeue_on_end,
        },
        Migration {
            id: merge_intent::CLEAR_DEQUEUE_ON_END_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent::migrate_clear_dequeue_on_end,
        },
        Migration {
            id: merge_intent::DELTA_REVIEW_HOLD_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent::migrate_delta_review_hold,
        },
        Migration {
            id: "20261120_0657_merge_intent_dequeues".into(),
            legacy_version: None,
            apply: merge_intent::migrate_dequeue_tracking,
        },
        Migration {
            id: merge_intent::REARM_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent::migrate_rearm,
        },
        Migration {
            id: merge_intent::REVIEW_FIX_HOLD_MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent::migrate_review_fix_hold,
        },
        Migration {
            id: "20261209_0251_merge_intent_revision_cause".into(),
            legacy_version: None,
            apply: merge_intent::migrate_revision_cause,
        },
        Migration {
            id: merge_intent::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent::migrate,
        },
        Migration {
            id: "20261203_1135_merge_repair_reviews".into(),
            legacy_version: None,
            apply: crate::merge_intent_continuation::migrate_review_attempts,
        },
        Migration {
            id: crate::merge_end_withdrawal::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::merge_end_withdrawal::migrate,
        },
        Migration {
            id: crate::merge_request_ended::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::merge_request_ended::migrate,
        },
        Migration {
            id: deferred_scope::MIGRATE_ATTENTIONS_ID.into(),
            legacy_version: None,
            apply: deferred_scope::migrate_open_attentions,
        },
        Migration {
            id: "20261117_0212_no_op_completion_ready".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "worker_proposals", "no_op_completion_ready")? {
                    conn.execute_batch("ALTER TABLE worker_proposals ADD COLUMN no_op_completion_ready INTEGER NOT NULL DEFAULT 0")?;
                }
                Ok(())
            },
        },
        Migration {
            id: crate::review::non_blocking_finding_routing::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::review::non_blocking_finding_routing::migrate,
        },
        Migration {
            id: conflict_mismatch::OPERATOR_FORCED_ADMISSION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: conflict_mismatch::migrate_operator_forced_admission,
        },
        Migration {
            id: "20261215_0600_operator_question_ci_rerun".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "operator_questions", "ci_rerun_json")? {
                    conn.execute_batch("ALTER TABLE operator_questions ADD COLUMN ci_rerun_json TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: "20261117_0210_operator_question_dismissal".into(),
            legacy_version: None,
            apply: pr_flow::question_dismissal::migrate,
        },
        Migration {
            id: operator_disposition::MIGRATION_ID.into(),
            legacy_version: None,
            apply: operator_disposition::migrate,
        },
        Migration {
            id: question_dedup::MIGRATION_ID.into(),
            legacy_version: None,
            apply: question_dedup::migrate,
        },
        Migration {
            id: "20261203_0516_operator_question_promotion_notifications".into(),
            legacy_version: None,
            apply: question_dedup::migrate_promotion_notifications,
        },
        Migration {
            id: pr_flow::OPERATOR_QUESTION_STUCK_CLASSIFICATION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: pr_flow::migrate_operator_question_stuck_classification,
        },
        Migration {
            id: "20261122_0745_operator_question_supersede_close".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "operator_questions", "supersede_close_json")? {
                    conn.execute_batch("ALTER TABLE operator_questions ADD COLUMN supersede_close_json TEXT")?;
                }
                Ok(())
            },
        },
        Migration {
            id: crate::origin_gaps::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::origin_gaps::migrate,
        },
        Migration {
            id: crate::owed_nudges::DECLARATION_ID_MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::owed_nudges::migrate_declaration_id,
        },
        Migration {
            id: crate::owed_nudges::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::owed_nudges::migrate,
        },
        Migration {
            id: crate::paired_clients::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::paired_clients::migrate,
        },
        Migration {
            id: crate::park_wake::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::park_wake::migrate,
        },
        Migration {
            id: "20261108_2100_parking_cancel_provenance".into(),
            legacy_version: None,
            apply: parking_reconcile::migrate_cancel_provenance,
        },
        Migration {
            id: "20261107_0543_parking_membership".into(),
            legacy_version: None,
            apply: parking::migrate_membership,
        },
        Migration {
            id: "20261215_1200_post_start_streak_intentional_outcomes".into(),
            legacy_version: None,
            apply: crate::post_start_streak::rebuild_intentional_outcomes,
        },
        Migration {
            id: "20261216_0332_post_start_streak_reset_boundaries".into(),
            legacy_version: None,
            apply: crate::post_start_streak::add_reset_boundaries,
        },
        Migration {
            id: "20261130_1958_post_start_streak_state".into(),
            legacy_version: None,
            apply: crate::post_start_streak::migrate,
        },
        Migration {
            id: project_postmortem::TASK_CHANGED_TRIGGER_MIGRATION_ID.into(),
            legacy_version: None,
            apply: project_postmortem::migrate_task_changed_trigger_project_index,
        },
        Migration {
            id: crate::ci_continuation::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::ci_continuation::migrate,
        },
        Migration {
            id: crate::draft_publication_watch::INTENT_EXECUTION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::draft_publication_watch::migrate_intent_execution,
        },
        Migration {
            id: crate::draft_publication_watch::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::draft_publication_watch::migrate,
        },
        Migration {
            id: crate::draft_publication::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::draft_publication::migrate,
        },
        Migration {
            id: crate::pr_draft_state::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::pr_draft_state::migrate,
        },
        Migration {
            id: family_outcomes::MIGRATION_ID.into(),
            legacy_version: None,
            apply: family_outcomes::migrate,
        },
        Migration {
            id: "20261203_0721_pr_head_observation_generation".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "tasks", "pr_head_observation_generation")? {
                    conn.execute_batch("ALTER TABLE tasks ADD COLUMN pr_head_observation_generation INTEGER NOT NULL DEFAULT 0")?;
                }
                conn.execute_batch("CREATE TRIGGER IF NOT EXISTS tasks_pr_head_observation_generation
                    AFTER UPDATE OF pr_head_sha, ci_required_state, pr_status_observed_at ON tasks
                    BEGIN
                        UPDATE tasks SET pr_head_observation_generation = pr_head_observation_generation + 1
                        WHERE id = NEW.id;
                    END;")?;
                Ok(())
            },
        },
        Migration {
            id: pr_metadata_followup_baseline::MIGRATION_ID.into(),
            legacy_version: None,
            apply: pr_metadata_followup_baseline::migrate,
        },
        Migration {
            id: finding_dispositions::MIGRATION_ID.into(),
            legacy_version: None,
            apply: finding_dispositions::migrate,
        },
        Migration {
            id: "20261209_2320_prerequisite_decision_state".into(),
            legacy_version: None,
            apply: crate::prerequisite_decisions::migrate,
        },
        Migration {
            id: "20261204_2310_preserve_gatekeeper_questions".into(),
            legacy_version: None,
            apply: schema_gatekeeper::migrate_preserve_questions,
        },
        Migration {
            id: "20261109_1930_preserved_archive_cleanup".into(),
            legacy_version: None,
            apply: preserved_cleanup::migrate_archive_cleanup,
        },
        Migration {
            id: "20261103_0501_preserved_execution_tip".into(),
            legacy_version: None,
            apply: preserved_work::migrate,
        },
        Migration {
            id: progression_verbs::ACTIONS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_verbs::migrate_actions,
        },
        Migration {
            id: progression_candidates::VIEWS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_candidates::migrate_views_noop,
        },
        Migration {
            id: progression_events::COOLDOWN_EVENT_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_events::migrate_cooldown_event_indexes,
        },
        Migration {
            id: progression_events::RESET_CALIBRATED_COOLDOWN_MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_events::migrate_reset_calibrated_cooldown,
        },
        Migration {
            id: progression_candidates::GRACE_COLUMN_MIGRATION_ID.into(),
            legacy_version: None,
            apply: parking_reconcile::migrate,
        },
        Migration {
            id: parking_reconcile::MIGRATION_ID.into(),
            legacy_version: None,
            apply: parking_reconcile::migrate,
        },
        Migration {
            id: progression_ladder::MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_ladder::migrate,
        },
        Migration {
            id: progression_network::MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_network::migrate,
        },
        Migration {
            id: project_plans::EDITORIAL_REVIEW_MIGRATION_ID.into(),
            legacy_version: None,
            apply: project_plans::migrate_editorial_review,
        },
        Migration {
            id: project_plans::MERGE_SIGNOFF_MIGRATION_ID.into(),
            legacy_version: None,
            apply: project_plans::migrate_merge_signoff,
        },
        Migration {
            id: project_plans::MIGRATION_ID.into(),
            legacy_version: None,
            apply: project_plans::migrate,
        },
        Migration {
            id: project_plans::REVIEW_ATTEMPTS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: project_plans::migrate_review_attempts,
        },
        Migration {
            id: "20261110_2300_prompt_confirmation".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_runs", "prompt_confirmed")? {
                    conn.execute_batch("ALTER TABLE work_runs ADD COLUMN prompt_confirmed INTEGER")?;
                }
                Ok(())
            },
        },
        Migration {
            id: crate::schema_provider_credits::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::schema_provider_credits::migrate,
        },
        Migration {
            id: crate::schema_provider_never_reached::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::schema_provider_never_reached::migrate,
        },
        Migration {
            id: "20261127_2230_quota_token_captures".into(),
            legacy_version: None,
            apply: quota_token_captures::migrate,
        },
        Migration {
            id: reconcile_history::MIGRATION_ID.into(),
            legacy_version: None,
            apply: reconcile_history::migrate,
        },
        Migration {
            id: "20261102_2105_recovery_fresh_start".into(),
            legacy_version: None,
            apply: execution_recovery_rearm::migrate_fresh_start,
        },
        Migration {
            id: recurring_read_indexes::MIGRATION_ID.into(),
            legacy_version: None,
            apply: recurring_read_indexes::migrate,
        },
        Migration {
            id: "20261114_1800_refresh_blocked_reason_audit_trigger".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("DROP TRIGGER IF EXISTS task_status_audit_update_blocked_reason")?;
                task_status_audit::install_property_triggers(conn, "blocked_reason")
            },
        },
        Migration {
            id: "20261121_1800_refresh_blocked_reason_audit_trigger_merged_base".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("DROP TRIGGER IF EXISTS task_status_audit_update_blocked_reason")?;
                task_status_audit::install_property_triggers(conn, "blocked_reason")
            },
        },
        Migration {
            id: "20261201_0200_resolve_unclearable_pr_base_attention".into(),
            legacy_version: None,
            apply: |conn| {
                // Rows an earlier sweep filed that no producer ever resolves:
                // work-item-scoped `pr_base_refused` rows named `Cannot bind ...`
                // and `pr_binding_repair` rows on tasks whose binding the sweep
                // already cleared.
                conn.execute(
                    "UPDATE work_attention_items
                     SET status = 'resolved', resolved_at = ?1
                     WHERE status = 'open'
                       AND ((kind = 'pr_base_refused'
                             AND execution_id IS NULL
                             AND body_markdown LIKE 'Cannot bind %')
                         OR (kind = 'pr_binding_repair'
                             AND work_item_id IN (SELECT id FROM tasks WHERE COALESCE(pr_url, '') = '')))",
                    [now_string()],
                )?;
                Ok(())
            },
        },
        Migration {
            id: review_batch_quota::MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_batch_quota::migrate,
        },
        Migration {
            id: review_batch_solo::REVIEW_BATCH_SINGLE_REVIEWER_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_batch_solo::migrate_review_batch_single_reviewer,
        },
        Migration {
            id: "20261215_2258_review_driver_recovery".into(),
            legacy_version: None,
            apply: review::review_driver_recovery::migrate,
        },
        Migration {
            id: "20261214_2230_review_guide_doc_only_files".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "pr_review_guide_source_comparisons", "doc_only")? {
                    conn.execute_batch("ALTER TABLE pr_review_guide_source_comparisons ADD COLUMN doc_only INTEGER")?;
                }
                Ok(())
            },
        },
        Migration {
            id: review_guide_rejected_replies::MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_guide_rejected_replies::migrate,
        },
        Migration {
            id: review_guide_sources::RETENTION_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_guide_sources::migrate_retention_indexes,
        },
        Migration {
            id: review_guide_jobs::TERMINAL_DISPOSITION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_guide_jobs::migrate_terminal_disposition,
        },
        Migration {
            id: review_guide_jobs::TERMINAL_OBSERVATIONS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_guide_jobs::migrate_terminal_observations,
        },
        Migration {
            id: review_scope_gate::MERGE_HOLD_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_review_scope_decision_merge_hold,
        },
        Migration {
            id: review_scope_gate::PR_LINKS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_review_scope_decision_pr_links,
        },
        Migration {
            id: "20261130_1630_review_scope_decisions".into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_review_scope_decisions,
        },
        Migration {
            id: "20261202_0929_review_scope_unbind_chores".into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_scope_chore_bindings,
        },
        Migration {
            id: "20261221_2321_review_skip_reason".into(),
            legacy_version: None,
            apply: crate::review_skip_policy::migrate_verdict_skip_reason,
        },
        Migration {
            id: crate::github_dequeue_identity::REVISION_CI_FIX_TARGET_MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::github_dequeue_identity::migrate_revision_ci_fix_target,
        },
        Migration {
            id: route_decisions::MIGRATION_ID.into(),
            legacy_version: None,
            apply: route_decisions::migrate,
        },
        Migration {
            id: run_rows::RUN_CONTEXT_SHAPE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: run_rows::migrate_run_context_shape,
        },
        Migration {
            id: execution_launch_config::RUN_EXPERIMENT_MATCHES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_launch_config::migrate_run_experiment_matches,
        },
        Migration {
            id: crate::schema_provider_requests::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::schema_provider_requests::migrate,
        },
        Migration {
            id: run_rows::RUN_READABLE_TEXT_ARRIVED_MIGRATION_ID.into(),
            legacy_version: None,
            apply: run_rows::migrate_run_readable_text_arrived,
        },
        Migration {
            id: run_rows::RUN_TOOL_CLASSES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: run_rows::migrate_run_tool_classes,
        },
        Migration {
            id: turn_timing::MIGRATION_ID.into(),
            legacy_version: None,
            apply: turn_timing::migrate,
        },
        Migration {
            id: "20261120_1630_run_usage_unavailable".into(),
            legacy_version: None,
            apply: |conn| {
                if !table_has_column(conn, "work_runs", "usage_unavailable")? {
                    let sql = format!(
                        "ALTER TABLE work_runs ADD COLUMN usage_unavailable TEXT DEFAULT '{}';
                         UPDATE work_runs SET usage_unavailable = NULL WHERE input_tokens IS NOT NULL",
                        boss_protocol::DEFAULT_NO_TOKEN_USAGE_REASON
                    );
                    conn.execute_batch(&sql)?;
                }
                Ok(())
            },
        },
        Migration {
            id: "20261223_1700_scope_decision_board_invalidation".into(),
            legacy_version: None,
            apply: crate::review_waiting::migrate_scope_decision_invalidation,
        },
        Migration {
            id: "20261030_0900_sol_default_full_share".into(),
            legacy_version: None,
            apply: driver_allocation::sol_selection::migrate_default_full_share,
        },
        Migration {
            id: "20261029_0420_sol_selection".into(),
            legacy_version: None,
            apply: driver_allocation::sol_selection::migrate,
        },
        Migration {
            id: spoke_projection::APPLIED_WRITES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_projection::migrate_applied_writes,
        },
        Migration {
            id: spoke_custody::MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_custody::migrate,
        },
        Migration {
            id: spoke_hub::MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_hub::migrate,
        },
        Migration {
            id: spoke_ingress::MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_ingress::migrate,
        },
        Migration {
            id: spoke_projection::MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_projection::migrate,
        },
        Migration {
            id: spoke_projection::TURN_STATE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: spoke_projection::migrate_turn_state,
        },
        Migration {
            id: crate::auto_stop_notice::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::auto_stop_notice::migrate,
        },
        Migration {
            id: task_status_audit::DEFERRED_MIGRATION_ID.into(),
            legacy_version: None,
            apply: task_status_audit::migrate_deferred,
        },
        Migration {
            id: task_status_audit::HISTORY_OBSERVATION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: task_status_audit::migrate_history_observations,
        },
        Migration {
            id: parking::MIGRATION_ID.into(),
            legacy_version: None,
            apply: parking::migrate,
        },
        Migration {
            id: task_status_audit::PR_OBSERVATION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: task_status_audit::migrate_pr_observations,
        },
        Migration {
            id: task_status_audit::MIGRATION_ID.into(),
            legacy_version: None,
            apply: task_status_audit::migrate,
        },
        Migration {
            id: stuck_snapshot::MIGRATION_ID.into(),
            legacy_version: None,
            apply: stuck_snapshot::migrate,
        },
        Migration {
            id: recurring_read_indexes::MERGE_QUEUE_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: recurring_read_indexes::migrate_merge_queue_index,
        },
        Migration {
            id: recurring_read_indexes::PRODUCT_STATUS_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: recurring_read_indexes::migrate_product_status_index,
        },
        Migration {
            id: crate::utility_call_usage::MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::utility_call_usage::migrate,
        },
        Migration {
            id: "20261110_0730_wait_input_invalidation".into(),
            legacy_version: None,
            apply: board_projection_schema::refine_triggers,
        },
        Migration {
            id: attachments::REPLAY_KEY_MIGRATION_ID.into(),
            legacy_version: None,
            apply: attachments::migrate_caption_replay_key,
        },
        Migration {
            id: recurring_read_indexes::PERIODIC_SWEEP_MIGRATION_ID.into(),
            legacy_version: None,
            apply: recurring_read_indexes::migrate_periodic_sweep,
        },
        Migration {
            id: cost_report_db::DURATION_WINDOW_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: cost_report_db::migrate_duration_window_index,
        },
        Migration {
            id: cost_report_db::EXPERIMENT_DURATION_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: cost_report_db::migrate_experiment_duration_indexes,
        },
        Migration {
            id: "20261029_0735_work_executions_item_kind_status_finished_idx".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch(WORK_EXECUTIONS_ITEM_KIND_STATUS_FINISHED_INDEX)?;
                Ok(())
            },
        },
        Migration {
            id: work_provenance::MIGRATION_ID.into(),
            legacy_version: None,
            apply: work_provenance::migrate,
        },
        Migration {
            id: creation_triggers::MIGRATION_ID.into(),
            legacy_version: None,
            apply: creation_triggers::migrate,
        },
        Migration {
            id: work_item_history_timestamps::MIGRATION_ID.into(),
            legacy_version: None,
            apply: work_item_history_timestamps::migrate,
        },
        Migration {
            id: bg_cross_product_target::MIGRATION_ID.into(),
            legacy_version: None,
            apply: bg_cross_product_target::migrate,
        },
        Migration {
            id: cost_report_db::USAGE_WINDOW_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: cost_report_db::migrate_usage_window_index,
        },
        Migration {
            id: recurring_read_indexes::WORK_RUNS_CREATED_AT_INDEX_MIGRATION_ID.into(),
            legacy_version: None,
            apply: recurring_read_indexes::migrate_work_runs_created_at_index,
        },
        Migration {
            id: quota_token_captures::USAGE_UPDATED_AT_MIGRATION_ID.into(),
            legacy_version: None,
            apply: quota_token_captures::migrate_usage_updated_at,
        },
        Migration {
            id: "20261229_0431_worker_stops".into(),
            legacy_version: None,
            apply: execution::worker_stops::migrate,
        },
        Migration {
            id: "20261104_1700_workspace_lease_boundary".into(),
            legacy_version: None,
            apply: preserved_work::migrate_lease_boundary,
        },
        Migration {
            id: "20261105_1200_workspace_lease_generation".into(),
            legacy_version: None,
            apply: preserved_work::migrate_lease_generation,
        },
    ]);
    migrations
}

#[cfg(test)]
mod tests {
    use crate::WorkDbTestCreators;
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
        assert_eq!(migration.legacy_version, None);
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
    fn head_observation_generation_upgrades_and_counts_identical_observations() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "PR owner");
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TRIGGER tasks_pr_head_observation_generation;
                 ALTER TABLE tasks DROP COLUMN pr_head_observation_generation;
                 DELETE FROM schema_migrations WHERE id = '20261203_0721_pr_head_observation_generation';",
            )
            .unwrap();
        }
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        assert_eq!(db.pr_head_observation_generation(&task.id).unwrap(), 0);
        for expected in 1..=2 {
            db.set_pr_status_observation(&task.id, "mergeable", None, Some("head-a"), "123")
                .unwrap();
            assert_eq!(db.pr_head_observation_generation(&task.id).unwrap(), expected);
        }
    }

    #[test]
    fn force_launch_migration_preserves_existing_admissions() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE work_executions (id TEXT PRIMARY KEY); INSERT INTO work_executions VALUES ('existing')",
        )
        .unwrap();
        let migration = super::all()
            .into_iter()
            .find(|migration| migration.id == "20261118_1200_execution_force_launched")
            .unwrap();
        assert_eq!(migration.legacy_version, None);
        (migration.apply)(&conn).unwrap();
        let flag = || {
            conn.query_row(
                "SELECT force_launched FROM work_executions WHERE id = 'existing'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(flag(), 0, "existing admissions must remain ordinary");
        conn.execute(
            "UPDATE work_executions SET force_launched = 1 WHERE id = 'existing'",
            [],
        )
        .unwrap();
        (migration.apply)(&conn).unwrap();
        assert_eq!(flag(), 1, "a restored stamp must survive migration replay");
        conn.execute("INSERT INTO work_executions (id) VALUES ('new')", [])
            .unwrap();
        let new_flag: i64 = conn
            .query_row(
                "SELECT force_launched FROM work_executions WHERE id = 'new'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(new_flag, 0, "new admissions default to ordinary dispatch");
    }

    #[test]
    fn run_context_shape_migration_adds_unknown_columns_without_inventing_values() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        const COLUMNS: [&str; 4] = [
            "first_call_context_tokens",
            "first_call_cache_write_tokens",
            "peak_context_tokens",
            "compactions",
        ];
        {
            let conn = db.connect().unwrap();
            for column in COLUMNS {
                assert!(
                    super::super::table_has_column(&conn, "work_runs", column).unwrap(),
                    "the current fixture already includes {column}"
                );
            }
            conn.execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                    VALUES ('p', 'p', 'p', 'active', '1', '1');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                    VALUES ('t', 'p', 'chore', 't', 'done', '1', '1');
                 INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                    VALUES ('e', 't', 'chore_implementation', 'completed', 'r', '1');
                 INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
                    VALUES ('r', 'e', 'a', 'completed', '1');
                 ALTER TABLE work_runs DROP COLUMN first_call_context_tokens;
                 ALTER TABLE work_runs DROP COLUMN first_call_cache_write_tokens;
                 ALTER TABLE work_runs DROP COLUMN peak_context_tokens;
                 ALTER TABLE work_runs DROP COLUMN compactions;
                 DELETE FROM schema_migrations WHERE id = '20261127_2052_run_context_shape';",
            )
            .unwrap();
            for column in COLUMNS {
                assert!(
                    !super::super::table_has_column(&conn, "work_runs", column).unwrap(),
                    "the upgrade fixture must start from main's schema without {column}"
                );
            }
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        for column in COLUMNS {
            assert!(
                super::super::table_has_column(&conn, "work_runs", column).unwrap(),
                "opening an older database must add {column}"
            );
        }
        let shape: (Option<i64>, Option<i64>, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT first_call_context_tokens, first_call_cache_write_tokens, peak_context_tokens, compactions
                 FROM work_runs WHERE id = 'r'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            shape,
            (None, None, None, None),
            "an existing run is unknown, not zero compactions"
        );
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261127_2052_run_context_shape'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }

    #[test]
    fn run_tool_classes_migration_adds_nullable_column_without_inventing_values() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_has_column(&conn, "work_runs", "tool_calls_json").unwrap(),
                "the current fixture already includes tool_calls_json"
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
                 ALTER TABLE work_runs DROP COLUMN tool_calls_json;
                 DELETE FROM schema_migrations WHERE id = '20261128_2019_run_tool_classes';",
            )
            .unwrap();
            assert!(
                !super::super::table_has_column(&conn, "work_runs", "tool_calls_json").unwrap(),
                "upgrade fixture must start without tool_calls_json"
            );
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(
            super::super::table_has_column(&conn, "work_runs", "tool_calls_json").unwrap(),
            "opening an older database must add tool_calls_json"
        );
        let value: Option<String> = conn
            .query_row("SELECT tool_calls_json FROM work_runs WHERE id = 'r'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, None, "existing rows must remain NULL, never backfilled");
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261128_2019_run_tool_classes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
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
    fn force_launch_migration_upgrades_a_current_database_without_the_column() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_has_column(&conn, "work_executions", "force_launched").unwrap(),
                "the current fixture already includes force_launched"
            );
            conn.execute_batch(
                "ALTER TABLE work_executions DROP COLUMN force_launched;
                 DELETE FROM schema_migrations WHERE id = '20261118_1200_execution_force_launched';",
            )
            .unwrap();
            assert!(
                !super::super::table_has_column(&conn, "work_executions", "force_launched").unwrap(),
                "the upgrade fixture must start from main's schema without force_launched"
            );
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(
            super::super::table_has_column(&conn, "work_executions", "force_launched").unwrap(),
            "opening a current database that never received force_launched must add the column"
        );
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261118_1200_execution_force_launched'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }

    #[test]
    fn review_batch_single_reviewer_migration_defaults_existing_batches_to_zero_and_upgrades_cleanly() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_has_column(&conn, "pr_review_batches", "single_reviewer").unwrap(),
                "fresh schema must include pr_review_batches.single_reviewer"
            );
            assert!(
                super::super::table_has_column(&conn, "pr_review_batches", "delta_rereview_arm").unwrap(),
                "fresh schema must include pr_review_batches.delta_rereview_arm"
            );
            conn.execute_batch(
                "ALTER TABLE pr_review_batches DROP COLUMN single_reviewer;
                 ALTER TABLE pr_review_batches DROP COLUMN delta_rereview_arm;
                 DELETE FROM schema_migrations WHERE id = '20261127_2200_review_batch_single_reviewer';",
            )
            .unwrap();
            assert!(!super::super::table_has_column(&conn, "pr_review_batches", "single_reviewer").unwrap());
            assert!(!super::super::table_has_column(&conn, "pr_review_batches", "delta_rereview_arm").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_has_column(&conn, "pr_review_batches", "single_reviewer").unwrap());
        assert!(super::super::table_has_column(&conn, "pr_review_batches", "delta_rereview_arm").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261127_2200_review_batch_single_reviewer'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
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
    fn review_scope_decisions_migration_creates_table_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_exists(&conn, "pr_review_scope_decisions").unwrap(),
                "fresh DB must include pr_review_scope_decisions"
            );
            conn.execute_batch(
                "DROP TABLE pr_review_scope_decisions;
                 DELETE FROM schema_migrations WHERE id = '20261130_1630_review_scope_decisions';",
            )
            .unwrap();
            assert!(!super::super::table_exists(&conn, "pr_review_scope_decisions").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(
            super::super::table_exists(&conn, "pr_review_scope_decisions").unwrap(),
            "opening an older DB must create pr_review_scope_decisions"
        );
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261130_1630_review_scope_decisions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }

    #[test]
    fn conflict_declared_blocker_migration_adds_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(super::super::table_has_column(&conn, "conflict_resolutions", "observed_base_sha").unwrap());
            assert!(super::super::table_has_column(&conn, "conflict_resolutions", "declared_blocker").unwrap());
            assert!(super::super::table_has_column(&conn, "work_executions", "last_failed_command").unwrap());
            conn.execute_batch(
                "ALTER TABLE conflict_resolutions DROP COLUMN observed_base_sha;
                 ALTER TABLE conflict_resolutions DROP COLUMN declared_blocker;
                 ALTER TABLE work_executions DROP COLUMN last_failed_command;
                 DELETE FROM schema_migrations WHERE id = '20261203_1945_conflict_declared_blocker';",
            )
            .unwrap();
            assert!(!super::super::table_has_column(&conn, "conflict_resolutions", "observed_base_sha").unwrap());
            assert!(!super::super::table_has_column(&conn, "conflict_resolutions", "declared_blocker").unwrap());
            assert!(!super::super::table_has_column(&conn, "work_executions", "last_failed_command").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_has_column(&conn, "conflict_resolutions", "observed_base_sha").unwrap());
        assert!(super::super::table_has_column(&conn, "conflict_resolutions", "declared_blocker").unwrap());
        assert!(super::super::table_has_column(&conn, "work_executions", "last_failed_command").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261203_1945_conflict_declared_blocker'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn review_batch_driver_park_migration_adds_nullable_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_has_column(&conn, "pr_review_batches", "quota_parked_reason").unwrap(),
                "fresh schema must include pr_review_batches.quota_parked_reason"
            );
            assert!(
                super::super::table_has_column(&conn, "pr_review_batches", "quota_parked_until").unwrap(),
                "fresh schema must include pr_review_batches.quota_parked_until"
            );
            conn.execute_batch(
                "DROP TRIGGER review_driver_batch_wait_epoch;
                 ALTER TABLE pr_review_batches DROP COLUMN quota_parked_reason;
                 ALTER TABLE pr_review_batches DROP COLUMN quota_parked_until;
                 DELETE FROM schema_migrations WHERE id = '20261215_2258_review_driver_recovery';
                 DELETE FROM schema_migrations WHERE id = '20261204_2230_review_batch_driver_park';",
            )
            .unwrap();
            assert!(!super::super::table_has_column(&conn, "pr_review_batches", "quota_parked_reason").unwrap());
            assert!(!super::super::table_has_column(&conn, "pr_review_batches", "quota_parked_until").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_has_column(&conn, "pr_review_batches", "quota_parked_reason").unwrap());
        assert!(super::super::table_has_column(&conn, "pr_review_batches", "quota_parked_until").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261204_2230_review_batch_driver_park'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1, "the upgrade must record the named migration");
        drop(dir);
    }

    #[test]
    fn launch_evidence_instructions_and_options_migration_adds_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "instruction_payload").unwrap());
            assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "launch_options").unwrap());
            conn.execute_batch(
                "ALTER TABLE worker_launch_evidence DROP COLUMN instruction_payload;
                 ALTER TABLE worker_launch_evidence DROP COLUMN launch_options;
                 DELETE FROM schema_migrations WHERE id = '20261204_1815_launch_evidence_instructions_and_options';",
            )
            .unwrap();
            assert!(!super::super::table_has_column(&conn, "worker_launch_evidence", "instruction_payload").unwrap());
            assert!(!super::super::table_has_column(&conn, "worker_launch_evidence", "launch_options").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "instruction_payload").unwrap());
        assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "launch_options").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261204_1815_launch_evidence_instructions_and_options'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn operator_question_ci_rerun_migration_adds_column_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(
                super::table_has_column(&conn, "operator_questions", "ci_rerun_json").unwrap(),
                "fresh DB should have operator_questions.ci_rerun_json"
            );
            conn.execute_batch(
                "ALTER TABLE operator_questions DROP COLUMN ci_rerun_json;
                 DELETE FROM schema_migrations WHERE id = '20261215_0600_operator_question_ci_rerun';",
            )
            .unwrap();
            assert!(!super::table_has_column(&conn, "operator_questions", "ci_rerun_json").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::table_has_column(&conn, "operator_questions", "ci_rerun_json").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261215_0600_operator_question_ci_rerun'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn ci_failure_classifications_migration_creates_table_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_failure_classifications'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1);
            conn.execute_batch(
                "DROP TABLE ci_failure_classifications;
                 DELETE FROM schema_migrations WHERE id = '20261206_0515_ci_failure_classifications';",
            )
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_failure_classifications'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261206_0515_ci_failure_classifications'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn ci_remediations_revision_task_index_migration_creates_index_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'ci_remediations_revision_task_idx'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1);
            conn.execute_batch(&format!(
                "DROP INDEX ci_remediations_revision_task_idx;
                 DELETE FROM schema_migrations WHERE id = '{}';",
                super::super::ci_repair_outcomes::REVISION_TASK_INDEX_MIGRATION_ID,
            ))
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'ci_remediations_revision_task_idx'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [super::super::ci_repair_outcomes::REVISION_TASK_INDEX_MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn ci_coordinator_judgement_migration_creates_table_and_enforces_one_grant_per_pr() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_coordinator_extra_attempts'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1);
            conn.execute_batch(
                "DROP TABLE ci_coordinator_extra_attempts;
                 DELETE FROM schema_migrations WHERE id = '20261207_0045_ci_coordinator_judgement';",
            )
            .unwrap();
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'ci_coordinator_extra_attempts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
        conn.execute(
            "INSERT INTO ci_coordinator_extra_attempts (
                id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                granted, focus, reason, consumed_attempt_id, created_at
             ) VALUES ('1', 'prod', 'task', 'https://github.com/spinyfin/mono/pull/1', 'sha1', 'gk1', 1, 'focus', 'reason', NULL, '1')",
            [],
        )
        .unwrap();
        let dup = conn.execute(
            "INSERT INTO ci_coordinator_extra_attempts (
                id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                granted, focus, reason, consumed_attempt_id, created_at
             ) VALUES ('2', 'prod', 'task', 'https://github.com/spinyfin/mono/pull/1', 'sha2', 'gk2', 1, 'focus2', 'reason2', NULL, '2')",
            [],
        );
        assert!(
            dup.is_err(),
            "partial unique index must reject a second granted extra attempt on the same PR"
        );
        drop(dir);
    }

    #[test]
    fn launch_evidence_instruction_channels_migration_adds_columns_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "instruction_payloads").unwrap());
            assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "experiment_directives").unwrap());
            conn.execute_batch(
                "ALTER TABLE worker_launch_evidence DROP COLUMN instruction_payloads;
                 ALTER TABLE worker_launch_evidence DROP COLUMN experiment_directives;
                 DELETE FROM schema_migrations WHERE id = '20261206_0620_launch_evidence_instruction_channels';",
            )
            .unwrap();
            assert!(!super::super::table_has_column(&conn, "worker_launch_evidence", "instruction_payloads").unwrap());
            assert!(!super::super::table_has_column(&conn, "worker_launch_evidence", "experiment_directives").unwrap());
        }
        drop(db);
        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "instruction_payloads").unwrap());
        assert!(super::super::table_has_column(&conn, "worker_launch_evidence", "experiment_directives").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261206_0620_launch_evidence_instruction_channels'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        drop(dir);
    }

    #[test]
    fn migrate_deferred_scope_attentions_converts_open_items_into_gated_followups_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let product = crate::test_support::create_test_product(&db);
        let origin = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Origin PR")
                    .description("Origin brief")
                    .build(),
            )
            .unwrap();
        let exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&origin.id)
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .repo_remote_url(crate::test_support::TEST_REPO_REMOTE_URL)
                    .build(),
            )
            .unwrap();
        let file_attention = |db: &crate::WorkDb, execution_id: &str, summary: &str| {
            db.create_attention_item(boss_protocol::CreateAttentionItemInput {
                execution_id: Some(execution_id.to_owned()),
                work_item_id: None,
                kind: boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_ATTENTION_KIND.into(),
                status: None,
                title: "Worker deferred scope".into(),
                body_markdown: format!("[deferred-scope] summary=\"{summary}\" reason=\"Split PR\""),
                resolved_at: None,
            })
            .unwrap()
        };
        // Three historical rows on an unfinished origin, plus one whose
        // origin already merged — the common incident shape, where most
        // migrated items had no chain left to gate them.
        let open_attentions = [
            file_attention(&db, &exec.id, "Remaining geometry"),
            file_attention(&db, &exec.id, "Second historical gap"),
            file_attention(&db, &exec.id, "Third historical gap"),
        ];
        let merged_origin = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Already merged origin")
                    .build(),
            )
            .unwrap();
        let merged_exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&merged_origin.id)
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .repo_remote_url(crate::test_support::TEST_REPO_REMOTE_URL)
                    .build(),
            )
            .unwrap();
        let merged_attention = file_attention(&db, &merged_exec.id, "Post-merge historical gap");
        let bad_origin = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Historical invalid repository override")
                    .build(),
            )
            .unwrap();
        let bad_exec = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&bad_origin.id)
                    .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                    .repo_remote_url(crate::test_support::TEST_REPO_REMOTE_URL)
                    .build(),
            )
            .unwrap();
        let bad_attention = db
            .create_attention_item(boss_protocol::CreateAttentionItemInput {
                execution_id: Some(bad_exec.id),
                work_item_id: None,
                kind: boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_ATTENTION_KIND.into(),
                status: None,
                title: "Unconvertible historical deferral".into(),
                body_markdown: "[deferred-scope] summary=\"Historical scope\" reason=\"Split review\"".into(),
                resolved_at: None,
            })
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET repo_remote_url = 'https://github.com/other/repo' WHERE id = ?1",
                [&bad_origin.id],
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&merged_origin.id])
                .unwrap();
            conn.execute(
                "DELETE FROM schema_migrations WHERE id = ?1",
                [crate::deferred_scope::MIGRATE_ATTENTIONS_ID],
            )
            .unwrap();
        }
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path).unwrap();
        let still_open = upgraded.get_attention_item(&bad_attention.id).unwrap();
        assert_eq!(still_open.status, "open");
        assert!(still_open.converted_task_id.is_none());

        // Every migratable historical row converts to a held item: autostart
        // off and the deferred/awaiting-approval hold on, with zero executions
        // created up front — including the row whose origin already merged.
        let mut migrated = Vec::new();
        for attention in open_attentions.iter().chain([&merged_attention]) {
            let updated = upgraded.get_attention_item(&attention.id).unwrap();
            assert_eq!(updated.status, "converted");
            let followup_id = updated.converted_task_id.expect("converted_task_id must be set");
            let (boss_protocol::WorkItem::Task(followup) | boss_protocol::WorkItem::Chore(followup)) =
                upgraded.get_work_item(&followup_id).unwrap()
            else {
                panic!("expected converted follow-up task");
            };
            assert!(
                !followup.autostart,
                "migrated follow-up must start held with autostart off"
            );
            assert!(
                followup.deferred,
                "migrated follow-up must use the deferred Backlog hold"
            );
            assert!(
                upgraded.list_executions(Some(&followup.id)).unwrap().is_empty(),
                "the migration must not create an execution for {}",
                followup.id
            );
            migrated.push(followup);
        }
        assert_eq!(migrated.len(), 4);
        // The unfinished origin still gates its converted rows.
        assert_eq!(migrated[0].status, boss_protocol::TaskStatus::Blocked);
        assert_eq!(migrated[0].blocked_reason.as_deref(), Some("dependency"));
        assert!(migrated[0].name.contains("Remaining geometry"));
        assert!(migrated[0].description.contains("Split PR"));
        assert!(migrated[0].description.contains("pull/999"));
        // A merged origin leaves its row in Backlog (`todo`), still held.
        assert_eq!(migrated[3].status, boss_protocol::TaskStatus::Todo);
        assert!(migrated[3].name.contains("Post-merge historical gap"));

        // The ordinary product reconcile that follows startup must not mint an
        // execution for any held migrated row either.
        upgraded.reconcile_product_executions(&product.id).unwrap();
        for followup in &migrated {
            assert!(
                upgraded.list_executions(Some(&followup.id)).unwrap().is_empty(),
                "migrated follow-up {} must stay held through the post-migration reconcile",
                followup.id
            );
        }

        // A live declaration made after the upgrade keeps the ordinary live
        // behaviour: it is held for deferred-scope triage, not by the
        // migration's deferred/Backlog hold.
        let live_attention = file_attention(&upgraded, &exec.id, "Live post-upgrade gap");
        let (_, live_followup) = upgraded
            .create_task_from_deferred_scope_attention(&live_attention.id)
            .unwrap();
        assert!(
            !live_followup.autostart,
            "live follow-up must start held for deferred-scope triage"
        );
        assert!(
            !live_followup.deferred,
            "live follow-up must not use the migration hold"
        );
        assert_eq!(live_followup.status, boss_protocol::TaskStatus::Todo);
        let review_verdict: Option<String> = upgraded
            .connect()
            .unwrap()
            .query_row(
                "SELECT verdict FROM deferred_scope_reviews WHERE task_id = ?1",
                [&live_followup.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            review_verdict, None,
            "live follow-up must be awaiting a coordinator verdict"
        );
        upgraded.reconcile_product_executions(&product.id).unwrap();
        assert!(
            upgraded
                .latest_execution_for_work_item(&live_followup.id)
                .unwrap()
                .is_none(),
            "a live follow-up must not dispatch before its triage verdict"
        );
        for followup in &migrated {
            let review_rows: i64 = upgraded
                .connect()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM deferred_scope_reviews WHERE task_id = ?1",
                    [&followup.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                review_rows, 0,
                "migrated follow-up {} must use the deferred hold, not triage",
                followup.id
            );
        }

        // Once the coordinator releases the live follow-up, its origin
        // dependency still gates it, and the origin merge makes only the
        // live follow-up ready — migrated rows stay held for owner review.
        {
            let conn = upgraded.connect().unwrap();
            conn.execute(
                "UPDATE deferred_scope_reviews SET verdict = 'START' WHERE task_id = ?1",
                [&live_followup.id],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET autostart = 1 WHERE id = ?1", [&live_followup.id])
                .unwrap();
        }
        upgraded.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(
            upgraded
                .latest_execution_for_work_item(&live_followup.id)
                .unwrap()
                .unwrap()
                .status,
            boss_protocol::ExecutionStatus::WaitingDependency,
            "released live follow-up must wait on its unfinished origin"
        );

        // Once the origin merges, only the live follow-up becomes ready; the
        // migrated ones remain held for owner review.
        upgraded
            .update_work_item(
                &origin.id,
                boss_protocol::WorkItemPatch::builder().status("done").build(),
            )
            .unwrap();
        upgraded.reconcile_product_executions(&product.id).unwrap();
        assert_eq!(
            upgraded
                .latest_execution_for_work_item(&live_followup.id)
                .unwrap()
                .unwrap()
                .status,
            boss_protocol::ExecutionStatus::Ready
        );
        for followup in &migrated {
            assert!(
                upgraded.list_executions(Some(&followup.id)).unwrap().is_empty(),
                "migrated follow-up {} must stay held after its origin merges",
                followup.id
            );
        }
        drop(dir);
    }

    #[test]
    fn route_decisions_migration_creates_table_and_indexes_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        let expected_indexes = [
            "idx_route_decisions_execution_id",
            "idx_route_decisions_decided_at",
            "idx_route_decisions_snapshot_retention",
        ];
        {
            let conn = db.connect().unwrap();
            assert!(
                super::super::table_exists(&conn, "route_decisions").unwrap(),
                "fresh DB must include route_decisions"
            );
            conn.execute_batch(&format!(
                "DROP TABLE route_decisions;
                 DELETE FROM schema_migrations WHERE id = '{}';",
                super::super::route_decisions::MIGRATION_ID,
            ))
            .unwrap();
            assert!(!super::super::table_exists(&conn, "route_decisions").unwrap());
        }
        drop(db);

        let upgraded = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        {
            let conn = upgraded.connect().unwrap();
            assert!(
                super::super::table_exists(&conn, "route_decisions").unwrap(),
                "opening an older DB must create route_decisions"
            );
            for index in expected_indexes {
                let exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                        [index],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(exists, 1, "expected index {index} after upgrade");
            }
            let applied: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                    [super::super::route_decisions::MIGRATION_ID],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(applied, 1, "the upgrade must record the named migration");
        }
        drop(upgraded);

        // Re-opening must be idempotent and keep the recorded ledger entry.
        let reopened = crate::test_support::open_with_cached_schema(path).unwrap();
        let conn = reopened.connect().unwrap();
        assert!(super::super::table_exists(&conn, "route_decisions").unwrap());
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [super::super::route_decisions::MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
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
