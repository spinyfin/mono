//! `FrontendRequest` handlers for the auto-populate operator surface
//! (§2 "Reusability" #2 of
//! `auto-populate-project-tasks-on-design-pr-merge.md`).
//!
//! These exercise the reusable Planner/Materializer ([`boss_engine_runtime::populator`])
//! from outside the design-PR-merge trigger: `boss project plan` (with
//! `--force` / `--dry-run`), `boss project release`, `boss project
//! unpopulate`, and `boss project plan-runs`.

use boss_protocol::{PLANNER_OUTCOME_APPLIED, PLANNER_OUTCOME_STAGED, UnpopulatePreservedTask, WorkItemPatch};

use boss_engine_runtime::populator::{
    DEFAULT_MAX_TASKS, LivePopulatorSteps, PopulateOutcome, Populator, PreviewOutcome,
};
use boss_work_db::PlannerRunPatch;

use super::*;

pub(super) async fn handle_list_planner_runs(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListPlannerRuns { project_id } = req else {
        unreachable!()
    };
    match work_db.list_planner_runs_for_project(&project_id) {
        Ok(runs) => {
            let project_plan = match work_db.project_plan_for_project(&project_id) {
                Ok(plan) => plan,
                Err(err) => {
                    tracing::warn!(project_id = %project_id, ?err, "list_planner_runs: failed to load stored project plan");
                    None
                }
            };
            send_response(
                &sink,
                &request_id,
                FrontendEvent::PlannerRunsList {
                    project_id,
                    runs,
                    project_plan,
                },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub(super) async fn handle_plan_project(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::PlanProject {
        project_id,
        force,
        dry_run,
        cap,
    } = req
    else {
        unreachable!()
    };

    // Operator `--cap` overrides the default guardrail; absent keeps the
    // engine constant so behaviour is unchanged when the flag is omitted.
    let max_tasks = cap.unwrap_or(DEFAULT_MAX_TASKS);

    let steps = LivePopulatorSteps {
        project_plan_worker_recovery_enabled: server_state.feature_flags.is_enabled("project_plan_worker_recovery"),
        background_coordinator_enabled: server_state.feature_flags.is_enabled("background_coordinator"),
        stored_plan_merge_validation_enabled: server_state
            .feature_flags
            .is_enabled(boss_feature_flags::STORED_PLAN_MERGE_VALIDATION_FLAG),
        mechanical_refactor_file_count_bypass_enabled: server_state
            .feature_flags
            .is_enabled(boss_feature_flags::PLANNER_MECHANICAL_REFACTOR_FILE_COUNT_BYPASS_FLAG),
    };

    if dry_run {
        match Populator::preview(&work_db, &steps, &project_id, max_tasks, force).await {
            Ok(preview) => send_response(&sink, &request_id, preview_to_event(project_id, preview)),
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }

    match Populator::run_operator(
        &work_db,
        &steps,
        &project_id,
        max_tasks,
        force,
        server_state.publisher.as_ref(),
    )
    .await
    {
        Ok(outcome) => {
            let (created, edges, skipped) = match &outcome {
                PopulateOutcome::Staged {
                    created,
                    edges,
                    skipped,
                    ..
                } => (*created, *edges, *skipped),
                _ => (0, 0, 0),
            };
            let staged = matches!(outcome, PopulateOutcome::Staged { .. });
            let run_id = if staged {
                work_db
                    .live_planner_run_for_project(&project_id)
                    .ok()
                    .flatten()
                    .map(|run| run.id)
            } else {
                None
            };
            let (tag, message) = describe_populate_outcome(&outcome, steps.project_plan_worker_recovery_enabled);
            let event = FrontendEvent::PlanProjectResult {
                project_id: project_id.clone(),
                outcome: tag,
                message,
                created,
                edges,
                skipped,
                run_id,
                proposal: None,
            };
            if staged || matches!(outcome, PopulateOutcome::DesignRequested { .. }) {
                let product_id = work_db.get_project(&project_id).ok().map(|project| project.product_id);
                let revision = publish_work_invalidation(
                    &server_state,
                    &session_id,
                    &request_id,
                    product_id
                        .as_deref()
                        .map(|product_id| vec![work_product_topic(product_id)])
                        .unwrap_or_default(),
                    "project_planned",
                    product_id,
                    vec![project_id],
                )
                .await;
                send_response_with_revision(&sink, &request_id, revision, event);
            } else {
                send_response(&sink, &request_id, event);
            }
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub(super) async fn handle_release_project(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::ReleaseProject { project_id } = req else {
        unreachable!()
    };

    let run = match work_db.live_planner_run_for_project(&project_id) {
        Ok(Some(run)) => run,
        Ok(None) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: "no staged planner run for this project — nothing to release".to_owned(),
                },
            );
            return;
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };

    if run.outcome != PLANNER_OUTCOME_STAGED {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkError {
                message: format!(
                    "planner run {} for this project is not staged (outcome: {}); nothing to release",
                    run.id, run.outcome
                ),
            },
        );
        return;
    }

    let task_ids = match work_db.list_task_ids_for_planner_run(&run.id) {
        Ok(ids) => ids,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };

    let actor = resolve_status_actor(&server_state, peer_pid);
    let basis = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, "rpc:release_project").await;
    let mut released = 0usize;
    for task_id in &task_ids {
        let patch = WorkItemPatch {
            autostart: Some(true),
            ..WorkItemPatch::default()
        };
        match work_db.update_work_item_with_basis(task_id, patch, actor, &basis) {
            Ok(_) => released += 1,
            Err(err) => {
                tracing::warn!(task_id, ?err, "release_project: failed to flip autostart");
            }
        }
    }

    if let Err(err) = work_db.update_planner_run(
        &run.id,
        PlannerRunPatch::builder().outcome(PLANNER_OUTCOME_APPLIED).build(),
    ) {
        tracing::warn!(run_id = %run.id, ?err, "release_project: failed to mark planner run applied");
    }

    let revision = publish_work_invalidation(
        &server_state,
        &session_id,
        &request_id,
        vec![work_product_topic(&run.product_id)],
        "project_released",
        Some(run.product_id.clone()),
        task_ids,
    )
    .await;

    send_response_with_revision(
        &sink,
        &request_id,
        revision,
        FrontendEvent::ReleaseProjectResult {
            project_id,
            run_id: run.id,
            released,
        },
    );
}

pub(super) async fn handle_unpopulate_project(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::UnpopulateProject { project_id, run_id } = req else {
        unreachable!()
    };

    let run = match work_db.get_planner_run(&run_id) {
        Ok(Some(run)) => run,
        Ok(None) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: format!("unknown planner run: {run_id}"),
                },
            );
            return;
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    if run.project_id != project_id {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkError {
                message: format!("planner run {run_id} does not belong to project {project_id}"),
            },
        );
        return;
    }

    let task_ids = match work_db.list_task_ids_for_planner_run(&run_id) {
        Ok(ids) => ids,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };

    // Worker panes do not descend from `boss_pid`, so `resolve_status_actor`
    // would report them as `human`; classify them as `engine` explicitly.
    let status_actor = if server_state.classify_peer(peer_pid).is_worker() {
        boss_protocol::LAST_STATUS_ACTOR_ENGINE
    } else {
        resolve_status_actor(&server_state, peer_pid)
    };

    let mut deleted = Vec::new();
    let mut preserved = Vec::new();
    for task_id in &task_ids {
        // Only a task with no execution yet was never released and
        // dispatched — safe to delete. Preserve (never destroy) anything we
        // can't positively confirm is execution-free.
        let has_executions = match work_db.list_executions(Some(task_id)) {
            Ok(executions) => !executions.is_empty(),
            Err(err) => {
                tracing::warn!(
                    task_id,
                    ?err,
                    "unpopulate_project: failed to check executions; preserving task"
                );
                true
            }
        };
        if has_executions {
            let name = task_name_for_id(&work_db, task_id);
            preserved.push(UnpopulatePreservedTask {
                id: task_id.clone(),
                name,
            });
            continue;
        }
        match work_db.delete_work_item_as_actor(task_id, status_actor) {
            Ok(tombstoned_ids) => {
                boss_engine_runtime::audit::record_event(
                    "work_item_deleted",
                    &serde_json::json!({
                        "work_item_id": task_id,
                        "cascade_deleted_ids": tombstoned_ids.iter().filter(|tid| *tid != task_id).collect::<Vec<_>>(),
                        "actor": status_actor,
                        "reason": "unpopulate_project",
                    }),
                );
                // A revision cascade-deleted alongside `task_id` carries its
                // own execution independent of the parent's, and the
                // `has_executions` guard above only ever checked the
                // top-level id — so a parent with no executions of its own
                // but a revision that does have a live one would otherwise
                // slip through undetected. Mirror `handle_delete_work_item`:
                // tear down every cascade-deleted id's live worker, not just
                // the one this loop started from.
                for tombstoned_id in &tombstoned_ids {
                    let Some(execution_id) = live_execution_for_task_id(&work_db, tombstoned_id) else {
                        continue;
                    };
                    let handler = server_state.completion_handler.clone();
                    let id_for_cancel = tombstoned_id.clone();
                    boss_task_scope::spawn(async move {
                        handler
                            .cancel_and_release(
                                &id_for_cancel,
                                &execution_id,
                                "work item deleted while a worker was active",
                            )
                            .await;
                    });
                }
                deleted.push(task_id.clone());
            }
            Err(err) => {
                let name = task_name_for_id(&work_db, task_id);
                tracing::warn!(task_id, ?err, "unpopulate_project: failed to delete task");
                preserved.push(UnpopulatePreservedTask {
                    id: task_id.clone(),
                    name,
                });
            }
        }
    }

    if let Err(err) = work_db.delete_planner_run(&run_id) {
        tracing::warn!(run_id, ?err, "unpopulate_project: failed to delete planner_runs row");
    }

    let revision = publish_work_invalidation(
        &server_state,
        &session_id,
        &request_id,
        vec![work_product_topic(&run.product_id)],
        "project_unpopulated",
        Some(run.product_id.clone()),
        deleted.clone(),
    )
    .await;

    send_response_with_revision(
        &sink,
        &request_id,
        revision,
        FrontendEvent::UnpopulateProjectResult {
            project_id,
            run_id,
            deleted,
            preserved,
        },
    );
}

/// Best-effort task name lookup for the `preserved` report — falls back to
/// the id itself if the row can't be read (should not happen for a task we
/// just resolved via `list_task_ids_for_planner_run`).
fn task_name_for_id(work_db: &WorkDb, task_id: &str) -> String {
    match work_db.get_work_item(task_id) {
        Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => task.name,
        _ => task_id.to_owned(),
    }
}

/// Human-readable `(outcome_tag, message)` for a completed
/// [`PopulateOutcome`] — used by [`handle_plan_project`]'s real (non-dry-run)
/// path. Mirrors the attention-item text [`boss_engine_runtime::populator::Populator`]
/// raises, condensed for a CLI response.
fn describe_populate_outcome(outcome: &PopulateOutcome, recovery_enabled: bool) -> (String, String) {
    match outcome {
        PopulateOutcome::SkippedAlreadyPopulated => (
            outcome.tag().to_owned(),
            "A planner run is already in flight or already completed for this project.".to_owned(),
        ),
        PopulateOutcome::SkippedPreSeeded { existing, tasks } => (
            outcome.tag().to_owned(),
            format!(
                "Skipped: project already has {existing} implementation task(s): {}. No approved stored plan is \
                 eligible to merge with these tasks under the current feature flags. Inspect `boss project plan \
                 <project> --dry-run --force` before retrying with `--force`. A stored plan is reused without \
                 re-planning; missing plans require a design worker.",
                tasks.join(", ")
            ),
        ),
        PopulateOutcome::EmptyBreakdown => (
            outcome.tag().to_owned(),
            "A breakdown section was found but no tasks were extracted from it.".to_owned(),
        ),
        PopulateOutcome::RejectedTooMany { count, max } => (
            outcome.tag().to_owned(),
            format!(
                "The submitted plan has {count} tasks, over the cap of {max}. The whole proposal was \
                 rejected. Split the project, or re-run with --cap {count} (or higher)."
            ),
        ),
        PopulateOutcome::RejectedBadGraph { reason } => (
            outcome.tag().to_owned(),
            format!("The proposed task graph was rejected as malformed ({reason}). No tasks were created."),
        ),
        PopulateOutcome::RejectedInvalidBreakdown { reason } => (
            outcome.tag().to_owned(),
            format!("The design breakdown failed validation and no tasks were created:\n{reason}"),
        ),
        PopulateOutcome::RejectedStalePlan => (
            outcome.tag().to_owned(),
            "The stored project plan was submitted for a different design PR. No tasks were created; inspect the stored plan with `bossctl work project-plan <design-task>` and create the implementation tasks manually (or disable `stored_plan_merge_validation` and re-run `boss project plan <project>` if the stored plan is still accurate)."
                .to_owned(),
        ),
        PopulateOutcome::DesignRequested { task_id, hold } => {
            let next = match hold {
                Some(hold) => format!("No worker will run for it until you {hold}."),
                None => "Its worker is running or will be scheduled.".to_owned(),
            };
            (
                outcome.tag().to_owned(),
                format!("No submitted project plan exists. Design task {task_id} owns plan recovery and must submit it with `boss propose project-plan`. No implementation tasks were created. {next}"),
            )
        }
        PopulateOutcome::MissingPlan => (
            outcome.tag().to_owned(),
            boss_engine_runtime::populator::missing_plan_message(recovery_enabled).to_owned(),
        ),
        PopulateOutcome::PlannerFailed { detail } => (outcome.tag().to_owned(), detail.clone()),
        PopulateOutcome::Staged {
            created,
            edges,
            skipped,
            low_confidence,
        } => (
            outcome.tag().to_owned(),
            format!(
                "Staged {created} task(s) and {edges} edge(s) ({skipped} deduped).{} Run `boss project release \
                 <project>` to begin dispatch.",
                if *low_confidence {
                    " The submitted plan is marked LOW CONFIDENCE — review before releasing."
                } else {
                    ""
                }
            ),
        ),
        PopulateOutcome::Errored => (
            outcome.tag().to_owned(),
            "An internal error prevented the run from completing.".to_owned(),
        ),
    }
}

/// Convert a [`PreviewOutcome`] (`boss project plan --dry-run`) into the
/// response event. Nothing was written; `outcome` tags are prefixed with
/// `preview_` so they are never confused with a real run's terminal
/// `planner_runs.outcome` value.
fn preview_to_event(project_id: String, preview: PreviewOutcome) -> FrontendEvent {
    match preview {
        PreviewOutcome::AlreadyPopulated { outcome } => FrontendEvent::PlanProjectResult {
            project_id,
            outcome: format!("preview_already_populated_as_{outcome}"),
            message: format!(
                "A live planner run already exists for this project (outcome: {outcome}). A real run would skip."
            ),
            created: 0,
            edges: 0,
            skipped: 0,
            run_id: None,
            proposal: None,
        },
        PreviewOutcome::PreSeeded { existing, tasks } => FrontendEvent::PlanProjectResult {
            project_id,
            outcome: "preview_pre_seeded".to_owned(),
            message: format!(
                "Project already has {existing} implementation task(s): {}. No approved stored plan is eligible \
                 to merge with these tasks under the current feature flags; a real run would refuse without --force.",
                tasks.join(", ")
            ),
            created: 0,
            edges: 0,
            skipped: 0,
            run_id: None,
            proposal: None,
        },
        PreviewOutcome::Terminal { outcome, message } => FrontendEvent::PlanProjectResult {
            project_id,
            outcome: format!("preview_{}", outcome.tag()),
            message,
            created: 0,
            edges: 0,
            skipped: 0,
            run_id: None,
            proposal: None,
        },
        PreviewOutcome::Valid { output, low_confidence } => {
            let created = output.tasks.len();
            let edges = output.edges.len();
            let message = format!(
                "Would stage {created} task(s) and {edges} edge(s).{}",
                if low_confidence {
                    " The submitted plan is marked LOW CONFIDENCE."
                } else {
                    ""
                }
            );
            FrontendEvent::PlanProjectResult {
                project_id,
                outcome: "preview_valid".to_owned(),
                message,
                created,
                edges,
                skipped: 0,
                run_id: None,
                proposal: Some(output),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use boss_protocol::{Confidence, EffortLevel, PlannerOutput, ProposedEdge, ProposedTask, TaskKind};

    use super::*;

    /// Low-confidence warning fragment appended to the `Staged` message.
    const STAGED_LOW_CONFIDENCE: &str = "LOW CONFIDENCE";

    fn ptask(handle: &str) -> ProposedTask {
        ProposedTask {
            target_repo_remote_url: None,
            handle: handle.to_owned(),
            name: format!("task {handle}"),
            description: "do the thing".to_owned(),
            kind: TaskKind::ProjectTask,
            effort: EffortLevel::Small,
            ordinal: 0,
            deferred: false,
        }
    }

    fn pedge(dependent: &str, prerequisite: &str) -> ProposedEdge {
        ProposedEdge {
            dependent: dependent.to_owned(),
            prerequisite: prerequisite.to_owned(),
        }
    }

    fn planner_output(tasks: Vec<ProposedTask>, edges: Vec<ProposedEdge>) -> PlannerOutput {
        PlannerOutput {
            tasks,
            edges,
            merge_order_hints: vec![],
            confidence: Confidence::High,
            breakdown_found: true,
            notes: String::new(),
            effort_audit: vec![],
        }
    }

    /// Destructure the `PlanProjectResult` event into its fields for
    /// field-level assertions. Panics if the event is any other variant.
    fn unwrap_plan_result(
        event: FrontendEvent,
    ) -> (
        String,
        String,
        String,
        usize,
        usize,
        usize,
        Option<String>,
        Option<PlannerOutput>,
    ) {
        match event {
            FrontendEvent::PlanProjectResult {
                project_id,
                outcome,
                message,
                created,
                edges,
                skipped,
                run_id,
                proposal,
            } => (project_id, outcome, message, created, edges, skipped, run_id, proposal),
            other => panic!("expected PlanProjectResult, got {other:?}"),
        }
    }

    fn describe_populate_outcome(outcome: &PopulateOutcome) -> (String, String) {
        super::describe_populate_outcome(outcome, true)
    }

    #[test]
    fn missing_plan_response_explains_disabled_recovery() {
        let (_, message) = super::describe_populate_outcome(&PopulateOutcome::MissingPlan, false);
        assert!(message.contains("Automatic recovery task creation is disabled"));
        assert!(!message.contains("Run `boss project plan"));
    }

    // --- describe_populate_outcome: tag contract --------------------------

    /// Every variant's returned tag must equal `outcome.tag()` — the value
    /// persisted to `planner_runs.outcome` — so the CLI response and the
    /// audit row never diverge.
    #[test]
    fn describe_tag_matches_outcome_tag_for_every_variant() {
        let variants = [
            PopulateOutcome::SkippedAlreadyPopulated,
            PopulateOutcome::SkippedPreSeeded {
                existing: 3,
                tasks: vec!["Foundation".into(), "Investigation".into(), "Cleanup".into()],
            },
            PopulateOutcome::EmptyBreakdown,
            PopulateOutcome::RejectedTooMany { count: 40, max: 25 },
            PopulateOutcome::RejectedBadGraph {
                reason: "dependency cycle: Foundation -> Feature -> Foundation".into(),
            },
            PopulateOutcome::RejectedInvalidBreakdown {
                reason: "- entries[0].title: conflicts with existing task Foundation".into(),
            },
            PopulateOutcome::MissingPlan,
            PopulateOutcome::PlannerFailed {
                detail: "planner error".into(),
            },
            PopulateOutcome::Staged {
                created: 1,
                edges: 0,
                skipped: 0,
                low_confidence: false,
            },
            PopulateOutcome::Errored,
        ];
        for outcome in &variants {
            let (tag, message) = describe_populate_outcome(outcome);
            assert_eq!(tag, outcome.tag(), "tag mismatch for {outcome:?}");
            assert!(!message.is_empty(), "empty message for {outcome:?}");
        }
    }

    #[test]
    fn design_recovery_response_names_worker_and_submission_verb() {
        let (tag, message) = describe_populate_outcome(&PopulateOutcome::DesignRequested {
            task_id: "design-recovery".into(),
            hold: None,
        });
        assert_eq!(tag, "design_requested");
        assert!(message.contains("design-recovery"));
        assert!(message.contains("boss propose project-plan"));
        assert!(message.contains("No implementation tasks were created"));
        let (_, held) = describe_populate_outcome(&PopulateOutcome::DesignRequested {
            task_id: "design-recovery".into(),
            hold: Some("start it".into()),
        });
        assert!(held.contains("No worker will run for it until you start it."));
    }

    // --- describe_populate_outcome: interpolated values -------------------

    #[test]
    fn planner_failure_response_preserves_specific_error() {
        for detail in [
            "apply failed: database is locked",
            "apply failed: dependency cycle with an existing task",
        ] {
            let (tag, message) = describe_populate_outcome(&PopulateOutcome::PlannerFailed { detail: detail.into() });
            assert_eq!(tag, "planner_failed");
            assert_eq!(message, detail);
        }
    }

    #[test]
    fn describe_pre_seeded_reports_existing_count_and_task_names() {
        let (tag, message) = describe_populate_outcome(&PopulateOutcome::SkippedPreSeeded {
            existing: 2,
            tasks: vec!["Diagnose worker completion".into(), "Repair plan renderer".into()],
        });
        assert_eq!(tag, "skipped_pre_seeded");
        assert!(message.contains('2'), "message missing existing count: {message}");
        assert!(
            message.contains("Diagnose worker completion") && message.contains("Repair plan renderer"),
            "message missing task names: {message}"
        );
        assert!(
            message.contains("No approved stored plan is eligible")
                && message.contains("stored plan is reused without re-planning"),
            "message missing aligned stored-plan guidance: {message}"
        );
    }

    #[test]
    fn describe_rejected_bad_graph_includes_conflict_reason() {
        let reason = "- edges[0]: dependency cycle involving Foundation and Feature";
        let (tag, message) = describe_populate_outcome(&PopulateOutcome::RejectedBadGraph { reason: reason.into() });
        assert_eq!(tag, "rejected_cycle");
        assert!(message.contains("Foundation"), "message missing task name: {message}");
        assert!(message.contains("Feature"), "message missing task name: {message}");
        assert!(message.contains(reason), "message missing reason: {message}");
    }

    #[test]
    fn describe_rejected_invalid_breakdown_includes_validation_reason() {
        let reason = "- entries[0].title: conflicts with existing task `Foundation`";
        let (tag, message) =
            describe_populate_outcome(&PopulateOutcome::RejectedInvalidBreakdown { reason: reason.into() });
        assert_eq!(tag, "rejected_invalid_breakdown");
        assert!(message.contains("Foundation"), "message missing task name: {message}");
        assert!(message.contains(reason), "message missing reason: {message}");
    }

    #[test]
    fn describe_rejected_too_many_reports_count_and_cap() {
        let (tag, message) = describe_populate_outcome(&PopulateOutcome::RejectedTooMany { count: 42, max: 25 });
        assert_eq!(tag, "rejected_too_many");
        assert!(message.contains("42"), "message missing proposed count: {message}");
        assert!(message.contains("25"), "message missing cap: {message}");
        // Remedy must name the real CLI flag so an operator can copy it.
        assert!(
            message.contains("--cap 42"),
            "message must name --cap with the proposed count: {message}"
        );
    }

    #[test]
    fn describe_staged_reports_created_edges_skipped_counts() {
        let (tag, message) = describe_populate_outcome(&PopulateOutcome::Staged {
            created: 5,
            edges: 4,
            skipped: 2,
            low_confidence: false,
        });
        assert_eq!(tag, "staged");
        assert!(message.contains('5'), "message missing created count: {message}");
        assert!(message.contains('4'), "message missing edges count: {message}");
        assert!(message.contains('2'), "message missing skipped count: {message}");
    }

    #[test]
    fn describe_staged_appends_low_confidence_warning_only_when_flagged() {
        let (_, high) = describe_populate_outcome(&PopulateOutcome::Staged {
            created: 3,
            edges: 1,
            skipped: 0,
            low_confidence: false,
        });
        assert!(
            !high.contains(STAGED_LOW_CONFIDENCE),
            "high-confidence message must not warn: {high}"
        );

        let (_, low) = describe_populate_outcome(&PopulateOutcome::Staged {
            created: 3,
            edges: 1,
            skipped: 0,
            low_confidence: true,
        });
        assert!(
            low.contains(STAGED_LOW_CONFIDENCE),
            "low-confidence message must warn: {low}"
        );
    }

    // --- preview_to_event: preview_ prefix + zeroed fields ----------------

    /// Preview tags must always carry the `preview_` prefix so they can never
    /// be confused with a real run's terminal `planner_runs.outcome` value.
    #[test]
    fn preview_tags_are_always_prefixed_preview() {
        let cases = vec![
            PreviewOutcome::AlreadyPopulated {
                outcome: "staged".to_owned(),
            },
            PreviewOutcome::PreSeeded {
                existing: 2,
                tasks: vec!["Foundation".into(), "Investigation".into()],
            },
            PreviewOutcome::Terminal {
                outcome: PopulateOutcome::EmptyBreakdown,
                message: "no breakdown".to_owned(),
            },
            PreviewOutcome::Valid {
                output: planner_output(vec![ptask("a")], vec![]),
                low_confidence: false,
            },
        ];
        for preview in cases {
            let (_, outcome, ..) = unwrap_plan_result(preview_to_event("proj-1".to_owned(), preview));
            assert!(outcome.starts_with("preview_"), "tag not prefixed: {outcome}");
        }
    }

    #[test]
    fn preview_already_populated_embeds_live_outcome_and_zeroes_fields() {
        let event = preview_to_event(
            "proj-1".to_owned(),
            PreviewOutcome::AlreadyPopulated {
                outcome: "running".to_owned(),
            },
        );
        let (project_id, outcome, message, created, edges, skipped, run_id, proposal) = unwrap_plan_result(event);
        assert_eq!(project_id, "proj-1");
        assert_eq!(outcome, "preview_already_populated_as_running");
        assert!(message.contains("running"), "message missing live outcome: {message}");
        assert_eq!((created, edges, skipped), (0, 0, 0));
        assert_eq!(run_id, None);
        assert!(proposal.is_none());
    }

    #[test]
    fn preview_pre_seeded_reports_existing_and_zeroes_fields() {
        let event = preview_to_event(
            "proj-1".to_owned(),
            PreviewOutcome::PreSeeded {
                existing: 9,
                tasks: vec!["Foundation".into()],
            },
        );
        let (_, outcome, message, created, edges, skipped, run_id, proposal) = unwrap_plan_result(event);
        assert_eq!(outcome, "preview_pre_seeded");
        assert!(message.contains('9'), "message missing existing count: {message}");
        assert!(message.contains("Foundation"), "message missing task name: {message}");
        assert_eq!((created, edges, skipped), (0, 0, 0));
        assert_eq!(run_id, None);
        assert!(proposal.is_none());
    }

    #[test]
    fn preview_terminal_prefixes_inner_tag_and_passes_message_through() {
        let event = preview_to_event(
            "proj-1".to_owned(),
            PreviewOutcome::Terminal {
                outcome: PopulateOutcome::MissingPlan,
                message: "No submitted project plan exists".to_owned(),
            },
        );
        let (_, outcome, message, created, edges, skipped, run_id, proposal) = unwrap_plan_result(event);
        assert_eq!(outcome, "preview_missing_plan");
        assert_eq!(message, "No submitted project plan exists");
        assert_eq!((created, edges, skipped), (0, 0, 0));
        assert_eq!(run_id, None);
        assert!(proposal.is_none());
    }

    #[test]
    fn preview_valid_carries_counts_and_proposal() {
        let output = planner_output(
            vec![ptask("a"), ptask("b"), ptask("c")],
            vec![pedge("b", "a"), pedge("c", "a")],
        );
        let event = preview_to_event(
            "proj-1".to_owned(),
            PreviewOutcome::Valid {
                output: output.clone(),
                low_confidence: false,
            },
        );
        let (_, outcome, message, created, edges, skipped, run_id, proposal) = unwrap_plan_result(event);
        assert_eq!(outcome, "preview_valid");
        // created/edges track the proposal's own vectors; skipped/run_id stay
        // at the documented zero/None (nothing was written for a preview).
        assert_eq!(created, output.tasks.len());
        assert_eq!(edges, output.edges.len());
        assert_eq!(skipped, 0);
        assert_eq!(run_id, None);
        let proposal = proposal.expect("valid preview must carry the proposal");
        assert_eq!(proposal.tasks.len(), output.tasks.len());
        assert_eq!(proposal.edges.len(), output.edges.len());
        assert!(
            !message.contains(STAGED_LOW_CONFIDENCE),
            "unexpected warning: {message}"
        );
    }

    #[test]
    fn preview_valid_appends_low_confidence_warning_only_when_flagged() {
        let output = planner_output(vec![ptask("a")], vec![]);

        let (_, _, high, ..) = unwrap_plan_result(preview_to_event(
            "proj-1".to_owned(),
            PreviewOutcome::Valid {
                output: output.clone(),
                low_confidence: false,
            },
        ));
        assert!(!high.contains(STAGED_LOW_CONFIDENCE), "must not warn: {high}");

        let (_, _, low, ..) = unwrap_plan_result(preview_to_event(
            "proj-1".to_owned(),
            PreviewOutcome::Valid {
                output,
                low_confidence: true,
            },
        ));
        assert!(low.contains(STAGED_LOW_CONFIDENCE), "must warn: {low}");
    }
}
