//! A structured prerequisite wait ends one attempt and queues its continuation.
use super::*;
use anyhow::ensure;

pub(crate) fn validate(conn: &Connection, execution: &WorkExecution) -> Result<()> {
    ensure!(
        matches!(
            execution.kind,
            ExecutionKind::TaskImplementation
                | ExecutionKind::ChoreImplementation
                | ExecutionKind::InvestigationImplementation
                | ExecutionKind::RevisionImplementation
        ),
        "only an implementation run can wait for prerequisites"
    );
    ensure!(
        execution.status.is_live(),
        "prerequisite wait requires a live execution"
    );
    ensure!(
        !crate::dispatch_admission::primary_pr_awaits_review(conn, &execution.work_item_id)?,
        "a delivered primary PR cannot resume implementation"
    );
    let task = query_task(conn, &execution.work_item_id)?.context("task missing")?;
    ensure!(can_wait(&task), "task is no longer eligible to wait for prerequisites");
    ensure!(
        !deps::gating_prereqs_for(conn, &task.id)?.is_empty(),
        "waiting-prerequisites requires unmet recorded prerequisites (blocks edges). merge_order edges are merge-order hints (non-blocking) and do not gate work; continue working when only those hints are unfinished. If a required blocks prerequisite is missing, use blocked with link-prerequisite-task or create-prerequisite-task"
    );
    Ok(())
}

pub(crate) fn can_wait(task: &Task) -> bool {
    task.deleted_at.is_none()
        && !task.is_parked()
        && !task.deferred
        && !task.human_driven
        && (matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
            || (task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("dependency")))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Retire a declared prerequisite wait without a failure latch. The next
    /// execution is created in the same transaction, including when the last
    /// prerequisite finishes between declaration and finalization.
    pub fn record_prerequisite_wait(&self, execution_id: &str) -> Result<Option<WorkerFailureCompletion>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        if execution.status.is_terminal() {
            return Ok(None);
        }
        ensure!(
            execution.status.is_live(),
            "prerequisite wait requires a live execution"
        );
        let declared: bool = tx.query_row(
            "SELECT COALESCE(run_done_outcome = 'waiting_prerequisites', 0) FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        ensure!(declared, "no structured prerequisite wait was declared");
        let now = now_string();
        exec_tail::preserve_execution_workspace_preference(&tx, execution_id)?;
        tx.execute(
            "UPDATE work_executions SET status = 'cancelled', finished_at = ?2, cancel_reason = 'waiting for prerequisites' WHERE id = ?1",
            params![execution_id, now],
        )?;
        tx.execute(
            "UPDATE work_runs SET status = 'cancelled', result_summary = 'Waiting for prerequisites', finished_at = COALESCE(finished_at, ?2) WHERE execution_id = ?1 AND id = (SELECT id FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1)",
            params![execution_id, now],
        )?;
        let mut pending = PendingEvents::new();
        if let Some(task) = query_task(&tx, &execution.work_item_id)? {
            if can_wait(&task) {
                let gated = !deps::gating_prereqs_for(&tx, &task.id)?.is_empty();
                crate::task_status_audit::execute(
                    &tx,
                    "record_prerequisite_wait",
                    "engine",
                    "UPDATE tasks SET status = ?2, blocked_reason = ?3, blocked_detail = NULL, autostart = 1, last_status_actor = 'engine', updated_at = ?4 WHERE id = ?1",
                    params![
                        task.id,
                        if gated { "blocked" } else { "todo" },
                        gated.then_some("dependency"),
                        now
                    ],
                )?;
                crate::prerequisite_question::queue_continuation_for_execution(
                    &tx,
                    &task,
                    execution_id,
                    if gated {
                        ExecutionStatus::WaitingDependency
                    } else {
                        ExecutionStatus::Ready
                    },
                )?;
                stage_task_board_change(&mut pending, &tx, &task.id)?;
            } else if task.status == TaskStatus::Active && task.deleted_at.is_none() {
                // The attempt is gone and no continuation will be minted.
                // Leave the row in todo so it does not look like a live worker.
                crate::task_status_audit::execute(
                    &tx,
                    "record_prerequisite_wait",
                    "engine",
                    "UPDATE tasks SET status = 'todo', last_status_actor = 'engine', updated_at = ?2 WHERE id = ?1 AND status = 'active'",
                    params![task.id, now],
                )?;
                stage_task_board_change(&mut pending, &tx, &task.id)?;
            }
        }
        let task = query_task(&tx, &execution.work_item_id)?;
        let updated = query_execution(&tx, execution_id).require("execution", execution_id)?;
        stage_execution_terminal(&mut pending, &tx, execution_id, &execution.work_item_id)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Some(WorkerFailureCompletion {
            attentions: Vec::new(),
            execution: updated,
            work_item: task.map(task_to_item),
            released_lease_id: execution.cube_lease_id,
            released_workspace_id: execution.cube_workspace_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    fn fixture() -> (tempfile::TempDir, WorkDb, Task, Task, WorkExecution) {
        let (dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "Audit methods");
        let prerequisite = create_test_chore(&db, &product.id, "Land methods");
        let execution = create_ready_chore_execution(&db, &task.id);
        (dir, db, task, prerequisite, execution)
    }

    fn insert_edge(db: &WorkDb, task: &Task, prerequisite: &Task) {
        // Reproduce an edge arriving after the dispatcher read its candidate.
        deps::insert_edge(
            &db.connect().unwrap(),
            &task.id,
            &prerequisite.id,
            RELATION_BLOCKS,
            &now_string(),
        )
        .unwrap();
    }

    fn run(db: &WorkDb, task: &Task, execution: &WorkExecution) {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', autostart = 0 WHERE id = ?1",
            [&task.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'running', cube_workspace_id = 'preserved-checkout' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    }

    fn declare(db: &WorkDb, task: &Task, execution: &WorkExecution, outcome: &str) -> boss_protocol::ProposalState {
        let payload =
            serde_json::json!({"outcome": outcome, "summary": "Recorded dependencies must settle"}).to_string();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &task.id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: outcome,
        })
        .unwrap()
        .unwrap()
        .proposal
        .state
    }

    fn settle(db: &WorkDb, prerequisite: &Task) {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&prerequisite.id])
            .unwrap();
        let mut pending = PendingEvents::new();
        cascade_dependents_after_prereq_status_change(&mut pending, &tx, &prerequisite.id, "done", &now_string())
            .unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn claim_rechecks_new_edges_even_when_already_claimed() {
        for claimed in [false, true] {
            let (_dir, db, task, prerequisite, execution) = fixture();
            if claimed {
                assert_eq!(
                    db.claim_execution_for_dispatch(&execution.id).unwrap(),
                    DispatchClaimOutcome::Won
                );
            }
            insert_edge(&db, &task, &prerequisite);
            assert_eq!(
                db.claim_execution_for_dispatch(&execution.id).unwrap(),
                DispatchClaimOutcome::Rejected
            );
            assert_eq!(
                db.get_execution(&execution.id).unwrap().status,
                ExecutionStatus::WaitingDependency
            );
        }
    }

    #[test]
    fn claim_rechecks_a_prerequisite_that_regressed_after_queueing() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        insert_edge(&db, &task, &prerequisite);
        settle(&db, &prerequisite);
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'todo' WHERE id = ?1", [&prerequisite.id])
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Rejected
        );
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::WaitingDependency
        );
    }

    #[test]
    fn start_rechecks_edges_added_after_the_final_claim() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        insert_edge(&db, &task, &prerequisite);
        let err = db
            .start_execution_run(
                &execution.id,
                "test-worker",
                "repo",
                "lease",
                "workspace",
                "/tmp/prerequisite-wait",
            )
            .unwrap_err();
        assert!(err.to_string().contains("waiting for prerequisites"));
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::WaitingDependency
        );
    }

    #[test]
    fn progression_can_claim_a_task_with_unsatisfied_prerequisites() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        insert_edge(&db, &task, &prerequisite);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }

    #[test]
    fn declared_wait_resumes_only_after_all_prerequisites_settle() {
        let (_dir, db, task, first, execution) = fixture();
        let second = create_test_chore(&db, &task.product_id, "Land second dependency");
        create_ready_chore_execution(&db, &first.id);
        create_ready_chore_execution(&db, &second.id);
        insert_edge(&db, &task, &first);
        insert_edge(&db, &task, &second);
        run(&db, &task, &execution);
        assert_eq!(
            declare(&db, &task, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Applied
        );
        let stopped = db.record_prerequisite_wait(&execution.id).unwrap().unwrap();
        assert_eq!(stopped.execution.status, ExecutionStatus::Cancelled);
        let parked = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
        assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
        assert!(parked.autostart);
        let pending = query_latest_execution_for_work_item(&db.connect().unwrap(), &task.id)
            .unwrap()
            .unwrap();
        assert_ne!(pending.id, execution.id);
        assert_eq!(pending.status, ExecutionStatus::WaitingDependency);
        assert_eq!(pending.preferred_workspace_id.as_deref(), Some("preserved-checkout"));
        assert!(pending.allow_dirty);
        let runtime = db.get_task_runtime(&task.id).unwrap();
        assert_eq!(
            runtime.queued_display.unwrap().text,
            "Waiting on 'Land methods': queued (Boss); also 'Land second dependency': queued (Boss)"
        );
        assert!(db.record_prerequisite_wait(&execution.id).unwrap().is_none());
        assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 2);
        settle(&db, &first);
        assert_eq!(
            db.get_execution(&pending.id).unwrap().status,
            ExecutionStatus::WaitingDependency
        );
        settle(&db, &second);
        assert_eq!(db.get_execution(&pending.id).unwrap().status, ExecutionStatus::Ready);
        assert_eq!(
            db.claim_execution_for_dispatch(&pending.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }

    #[test]
    fn prerequisite_settling_between_declaration_and_finalization_queues_ready() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        insert_edge(&db, &task, &prerequisite);
        run(&db, &task, &execution);
        assert_eq!(
            declare(&db, &task, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Applied
        );
        settle(&db, &prerequisite);
        db.record_prerequisite_wait(&execution.id).unwrap();
        let pending = query_latest_execution_for_work_item(&db.connect().unwrap(), &task.id)
            .unwrap()
            .unwrap();
        assert_eq!(pending.status, ExecutionStatus::Ready);
        assert_eq!(
            db.claim_execution_for_dispatch(&pending.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }

    #[test]
    fn late_edge_cancels_running_attempt_and_preserves_gated_continuation() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        run(&db, &task, &execution);
        let (_, cancelled) = db
            .add_dependency_with_worker_reconcile(AddDependencyInput {
                dependent: task.id.clone(),
                prerequisite: prerequisite.id.clone(),
                relation: None,
            })
            .unwrap();
        assert_eq!(cancelled.unwrap().id, execution.id);
        assert!(query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart);
        let pending = query_latest_execution_for_work_item(&db.connect().unwrap(), &task.id)
            .unwrap()
            .unwrap();
        assert_ne!(pending.id, execution.id);
        assert_eq!(pending.status, ExecutionStatus::WaitingDependency);
        assert_eq!(pending.preferred_workspace_id.as_deref(), Some("preserved-checkout"));
        settle(&db, &prerequisite);
        assert_eq!(db.get_execution(&pending.id).unwrap().status, ExecutionStatus::Ready);
        let facts = db.dispatch_admission_facts(&task.id).unwrap();
        assert!(!facts.autostart_disabled);
        assert!(facts.unmet_dependencies.is_empty());
    }

    #[test]
    fn soft_edge_wait_refusal_explains_that_work_is_not_gated() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        deps::insert_edge(
            &db.connect().unwrap(),
            &task.id,
            &prerequisite.id,
            "merge_order",
            &now_string(),
        )
        .unwrap();
        run(&db, &task, &execution);
        let execution = db.get_execution(&execution.id).unwrap();
        let error = validate(&db.connect().unwrap(), &execution).unwrap_err().to_string();
        assert!(
            error.contains("merge-order hints (non-blocking) and do not gate work"),
            "{error}"
        );
        assert!(
            error.contains("continue working when only those hints are unfinished"),
            "{error}"
        );
        assert_eq!(
            declare(&db, &task, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Rejected
        );
        insert_edge(&db, &task, &create_test_chore(&db, &task.product_id, "Required work"));
        validate(&db.connect().unwrap(), &execution).unwrap();
    }

    #[test]
    fn undeclared_wait_and_wait_without_edges_are_refused() {
        let (_dir, db, task, _, execution) = fixture();
        run(&db, &task, &execution);
        assert!(db.record_prerequisite_wait(&execution.id).is_err());
        assert_eq!(
            declare(&db, &task, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Rejected
        );
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Running
        );
        assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 1);
    }

    #[test]
    fn ordinary_blocked_declaration_does_not_request_automatic_resumption() {
        let (_dir, db, task, _, execution) = fixture();
        run(&db, &task, &execution);
        assert_eq!(
            declare(&db, &task, &execution, "blocked"),
            boss_protocol::ProposalState::Applied
        );
        db.record_worker_failure_with_basis(&execution.id, "Missing credential", WorkerFailureBasis::DeclaredBlocked)
            .unwrap();
        db.reconcile_product_executions(&task.product_id).unwrap();
        assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Failed);
        assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 1);
    }

    #[test]
    fn wait_is_refused_when_recorded_edges_are_already_satisfied() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        insert_edge(&db, &task, &prerequisite);
        settle(&db, &prerequisite);
        run(&db, &task, &execution);
        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &task.id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &serde_json::json!({
                    "outcome": "waiting_prerequisites",
                    "summary": "Recorded dependencies must settle"
                })
                .to_string(),
                idempotency_key: "waiting_prerequisites",
            })
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Rejected);
        let reason = outcome.proposal.decision_reason.unwrap_or_default();
        assert!(
            reason.contains("unmet recorded prerequisites"),
            "rejection must name the empty gating set: {reason}"
        );
        assert!(
            reason.contains("link-prerequisite-task") && reason.contains("create-prerequisite-task"),
            "rejection must point at the structured prerequisite questions: {reason}"
        );
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Running
        );
        assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 1);
    }

    #[test]
    fn wait_finalization_does_not_leave_active_without_a_live_execution() {
        let (_dir, db, task, prerequisite, execution) = fixture();
        insert_edge(&db, &task, &prerequisite);
        run(&db, &task, &execution);
        assert_eq!(
            declare(&db, &task, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Applied
        );
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET human_driven = 1 WHERE id = ?1", [&task.id])
            .unwrap();
        db.record_prerequisite_wait(&execution.id).unwrap();
        let row = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
        assert_eq!(row.status, TaskStatus::Todo);
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Cancelled
        );
        assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 1);
    }

    const PARENT_PR_URL: &str = "https://github.com/spinyfin/mono/pull/4457";

    fn revision_fixture() -> (tempfile::TempDir, WorkDb, Task, Task, WorkExecution) {
        let (dir, db) = open_db();
        let product = create_test_product(&db);
        let parent = create_test_chore_manual(&db, &product.id, "Parent PR");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                params![&parent.id, PARENT_PR_URL],
            )
            .unwrap();
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(parent.id)
                    .description("Wait for the methods PR")
                    .autostart(false)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        let prerequisite = create_test_chore(&db, &product.id, "Land methods");
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        assert!(
            execution.pr_url.is_none(),
            "the asking run must not already carry the parent PR URL"
        );
        (dir, db, revision, prerequisite, execution)
    }

    #[test]
    fn revision_wait_stamps_chain_root_pr_url_on_waiting_continuation() {
        let (_dir, db, revision, prerequisite, execution) = revision_fixture();
        insert_edge(&db, &revision, &prerequisite);
        run(&db, &revision, &execution);
        assert_eq!(
            declare(&db, &revision, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Applied
        );
        db.record_prerequisite_wait(&execution.id).unwrap();
        let pending = query_latest_execution_for_work_item(&db.connect().unwrap(), &revision.id)
            .unwrap()
            .unwrap();
        assert_ne!(pending.id, execution.id);
        assert_eq!(pending.kind, ExecutionKind::RevisionImplementation);
        assert_eq!(pending.status, ExecutionStatus::WaitingDependency);
        assert_eq!(pending.pr_url.as_deref(), Some(PARENT_PR_URL));
    }

    #[test]
    fn revision_wait_stamps_chain_root_pr_url_on_ready_continuation() {
        let (_dir, db, revision, prerequisite, execution) = revision_fixture();
        insert_edge(&db, &revision, &prerequisite);
        run(&db, &revision, &execution);
        assert_eq!(
            declare(&db, &revision, &execution, "waiting_prerequisites"),
            boss_protocol::ProposalState::Applied
        );
        settle(&db, &prerequisite);
        db.record_prerequisite_wait(&execution.id).unwrap();
        let pending = query_latest_execution_for_work_item(&db.connect().unwrap(), &revision.id)
            .unwrap()
            .unwrap();
        assert_ne!(pending.id, execution.id);
        assert_eq!(pending.kind, ExecutionKind::RevisionImplementation);
        assert_eq!(pending.status, ExecutionStatus::Ready);
        assert_eq!(pending.pr_url.as_deref(), Some(PARENT_PR_URL));
    }
}
