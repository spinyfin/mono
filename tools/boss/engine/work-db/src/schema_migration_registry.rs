//! Closed pre-cutover migration table plus build-generated discovery of
//! `src/migrations/<YYYYMMDD_HHMM_name>.rs` modules.
//!
//! Do NOT add new entries or tests to this file — `frozen_historical` is sealed
//! by `schema_migration_tests` so concurrent PRs never edit a shared registry
//! file. To add a migration, create `src/migrations/<YYYYMMDD_HHMM_name>.rs`
//! exporting `pub(super) const MIGRATION: super::MigrationSpec` along with its
//! co-located `#[cfg(test)]` upgrade test. See `tools/boss/docs/database-migrations.md`.
use super::*;
use migrations::{Migration, MigrationSpec};

mod generated {
    pub(super) use super::MigrationSpec;
    include!(env!("BOSS_WORK_DB_GENERATED_MIGRATIONS_RS"));
}

#[cfg(test)]
pub(super) const fn module_count() -> usize {
    generated::MODULE_COUNT
}

pub(super) fn module_migrations() -> &'static [(&'static str, MigrationSpec)] {
    generated::MODULE_MIGRATIONS
}

pub(super) fn validate_module_migrations() -> Result<()> {
    let entries = module_migrations();
    anyhow::ensure!(
        generated::MODULE_COUNT == entries.len(),
        "generated migration count {} disagrees with slice length {}",
        generated::MODULE_COUNT,
        entries.len()
    );
    for (stem, spec) in entries {
        anyhow::ensure!(
            *stem == spec.id,
            "migration module src/migrations/{stem}.rs declares mismatched MigrationSpec.id {:?}; filename stem and id must match",
            spec.id
        );
        migrations::validate_named_migration_id(spec.id)?;
    }
    Ok(())
}

pub(super) fn all() -> Vec<Migration> {
    let mut migrations = frozen_historical();
    migrations.extend(module_migrations().iter().map(|(_, spec)| Migration {
        id: spec.id.to_owned(),
        legacy_version: None,
        apply: spec.apply,
    }));
    migrations
}

/// Pre-cutover migrations frozen when build-generated `src/migrations/*.rs`
/// discovery took over. Never append new migrations here; extract existing
/// entries into `src/migrations/<id>.rs` if migrating historical entries.
pub(super) fn frozen_historical() -> Vec<Migration> {
    // Versions 1..32 were squashed into the compatibility baseline.
    let mut migrations: Vec<_> = (1..=32)
        .map(|version| Migration {
            id: format!("00000000_0000_v{version:03}_baseline"),
            legacy_version: Some(version),
            apply: |_| Ok(()),
        })
        .collect();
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
            id: "20261118_0918_board_runtime_epoch_run_finished".into(),
            legacy_version: None,
            apply: queued_display::migrate,
        },
        Migration {
            id: cancel_provenance::MIGRATION_ID.into(),
            legacy_version: None,
            apply: cancel_provenance::migrate,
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
            id: ci_merge_rebase::MIGRATION_ID.into(),
            legacy_version: None,
            apply: ci_merge_rebase::migrate,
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
            id: progression_candidates::EXECUTION_PROVENANCE_MIGRATION_ID.into(),
            legacy_version: None,
            apply: progression_candidates::migrate_execution_provenance,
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
            id: "20261203_0643_execution_launch_evidence".into(),
            legacy_version: None,
            apply: launch_evidence::migrate,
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
            id: driver_allocation::traffic_split_migration::MIGRATION_ID.into(),
            legacy_version: None,
            apply: driver_allocation::traffic_split_migration::migrate,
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
            id: schema_gatekeeper_withdrawal::MIGRATION_ID.into(),
            legacy_version: None,
            apply: schema_gatekeeper_withdrawal::migrate,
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
            id: merge_evidence::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_evidence::migrate,
        },
        Migration {
            id: merge_intent_audit::MIGRATION_ID.into(),
            legacy_version: None,
            apply: merge_intent_audit::migrate,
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
            id: conflict_mismatch::OPERATOR_FORCED_ADMISSION_MIGRATION_ID.into(),
            legacy_version: None,
            apply: conflict_mismatch::migrate_operator_forced_admission,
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
            id: project_postmortem::TASK_CHANGED_TRIGGER_MIGRATION_ID.into(),
            legacy_version: None,
            apply: project_postmortem::migrate_task_changed_trigger_project_index,
        },
        Migration {
            id: family_outcomes::MIGRATION_ID.into(),
            legacy_version: None,
            apply: family_outcomes::migrate,
        },
        Migration {
            id: finding_dispositions::MIGRATION_ID.into(),
            legacy_version: None,
            apply: finding_dispositions::migrate,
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
            id: review_guide_sources::RETENTION_INDEXES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_guide_sources::migrate_retention_indexes,
        },
        Migration {
            id: review_guide_jobs::TERMINAL_OBSERVATIONS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_guide_jobs::migrate_terminal_observations,
        },
        Migration {
            id: review_scope_gate::PR_LINKS_MIGRATION_ID.into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_review_scope_decision_pr_links,
        },
        Migration {
            id: "20261202_0929_review_scope_unbind_chores".into(),
            legacy_version: None,
            apply: review_scope_gate::migrate_scope_chore_bindings,
        },
        Migration {
            id: crate::github_dequeue_identity::REVISION_CI_FIX_TARGET_MIGRATION_ID.into(),
            legacy_version: None,
            apply: crate::github_dequeue_identity::migrate_revision_ci_fix_target,
        },
        Migration {
            id: execution_launch_config::RUN_EXPERIMENT_MATCHES_MIGRATION_ID.into(),
            legacy_version: None,
            apply: execution_launch_config::migrate_run_experiment_matches,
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
            id: parking::MIGRATION_ID.into(),
            legacy_version: None,
            apply: parking::migrate,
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
            id: "20261110_0730_wait_input_invalidation".into(),
            legacy_version: None,
            apply: board_projection_schema::refine_triggers,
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
            id: "20261029_0735_work_executions_item_kind_status_finished_idx".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch(WORK_EXECUTIONS_ITEM_KIND_STATUS_FINISHED_INDEX)?;
                Ok(())
            },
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
