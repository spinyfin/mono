//! Lifecycle tests for parent status reconciliation and execution closeout when
//! a CI-fix revision fails and is subsequently restarted.

use super::*;
use boss_engine_board_gesture::BoardRow;
use boss_event_bus::{Event, EventKind, TopicFilter};
use boss_protocol::{
    BoardColumn, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, OperatorQuestionStatus, ReviewSection,
};

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/4821";

struct CiFixFixture {
    db: WorkDb,
    product_id: String,
    parent_id: String,
    revision_id: String,
    attempt_id: String,
}

fn task_row(db: &WorkDb, id: &str) -> Task {
    query_task(&db.connect().unwrap(), id)
        .unwrap()
        .expect("task row must exist")
}

fn setup_running_ci_fix_revision(label: &str) -> (CiFixFixture, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path(label)).unwrap();
    let product_id = make_revision_product(&db, label);
    let parent_id = make_in_review_chore(&db, &product_id, PR_URL);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET autostart = 0, ci_required_state = 'fail' WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();

    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.clone(),
            work_item_id: parent_id.clone(),
            pr_url: PR_URL.to_owned(),
            pr_number: 4821,
            head_branch: "feature/fix".to_owned(),
            head_sha_at_trigger: "deadbeef1111".to_owned(),
            attempt_kind: "fix".to_owned(),
            consumes_budget: 1,
            failed_checks: r#"["unit-tests"]"#.to_owned(),
            failure_kind: "pr_branch_ci".to_owned(),
            before_commit_sha: None,
        })
        .unwrap()
        .expect("fresh ci_remediations row");

    let checker = StaticPrStateChecker(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&parent_id)
                .description("Repair unit-tests check failure")
                .created_via(format!("ci-fix:{}", attempt.id))
                .build(),
            &checker,
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET revision_task_id = ?2, status = 'running' WHERE id = ?1",
            params![attempt.id, revision.id],
        )
        .unwrap();
    db.record_ci_failure_in_flight(&parent_id, &attempt.id).unwrap();

    let executions = db.list_executions(Some(&revision.id)).unwrap();
    assert_eq!(executions.len(), 1);
    let first_execution_id = executions[0].id.clone();
    let (_started_exec, started_run) = db
        .start_execution_run(
            &first_execution_id,
            "worker-1",
            "repo-1",
            "lease-1",
            "ws-1",
            "/tmp/ws-1",
        )
        .unwrap();
    // Simulate PaneSpawnRunner closing the spawn run row when the pane comes up,
    // which is the real runtime shape before a worker fails mid-session.
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&first_execution_id)
            .run_id(&started_run.id)
            .execution_status(ExecutionStatus::Running)
            .run_status("completed")
            .result_summary("Spawned worker pane")
            .build(),
    )
    .unwrap();

    (
        CiFixFixture {
            db,
            product_id,
            parent_id,
            revision_id: revision.id,
            attempt_id: attempt.id,
        },
        first_execution_id,
    )
}

fn projected_parent(db: &WorkDb, product_id: &str, parent_id: &str) -> Task {
    db.get_work_tree(product_id)
        .unwrap()
        .chores
        .into_iter()
        .find(|chore| chore.id == parent_id)
        .expect("parent chore in work tree")
}

fn board_column(task: &Task) -> BoardColumn {
    BoardRow {
        status: task.status.clone(),
        autostart: task.autostart,
        deferred: task.deferred,
        blocked_reason: task.blocked_reason.clone(),
        merge_queue_state: task.merge_queue_state.clone(),
        has_open_question: task.operator_question.is_some(),
        is_actionable_human_task: false,
        merge_request_withdrawable: false,
    }
    .position()
    .column
}

fn park_parent_with_ci_fix_owner_question(fx: &CiFixFixture) -> String {
    let prog_exec = fx
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&fx.parent_id)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Completed)
                .finished_at("100")
                .build(),
        )
        .unwrap();
    let question = OperatorQuestion {
        text: "Restart the CI fix or retire it?".to_owned(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume("Restart CI fix"),
            OperatorChoiceOption::park("Park item"),
        ]),
        explanation: "Context:\nThe CI-fix revision failed.\nRecommendation:\nRestart CI fix.".to_owned(),
    };
    {
        let conn = fx.db.connect().unwrap();
        crate::task_status_audit::execute(
            &conn,
            "progression_question",
            "progression",
            "UPDATE tasks
                SET status = 'blocked',
                    blocked_reason = 'awaiting_operator_answer',
                    blocked_detail = ?2,
                    autostart = 0,
                    last_status_actor = 'progression'
              WHERE id = ?1",
            params![fx.parent_id, question.text],
        )
        .unwrap();
        insert_question(&conn, &prog_exec.id, "prop_ci_fix_q", &question).unwrap();
    }
    let questions = fx.db.list_operator_questions(&fx.parent_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, OperatorQuestionStatus::Open);
    questions[0].question.id.clone()
}

#[test]
fn failed_ci_fix_attempt_blocks_parent_restarting_revision_moves_parent_to_in_revision_and_closes_failed_execution() {
    let (fx, first_execution_id) = setup_running_ci_fix_revision("ci-fix-restart-with-question");

    // 1. Fail the CI-fix attempt (worker declares blocked / fails, attempt retires failed).
    fx.db
        .record_worker_failure_with_basis(
            &first_execution_id,
            "Buildkite job failed due to remote cache outage",
            WorkerFailureBasis::DeclaredBlocked,
        )
        .unwrap()
        .expect("worker failure recorded");
    fx.db
        .mark_ci_remediation_failed(&fx.attempt_id, "worker_declared_blocked")
        .unwrap()
        .expect("ci remediation marked failed");

    // Verify failed execution and its run are completely closed out with end time and error.
    let failed_exec = fx.db.get_execution(&first_execution_id).unwrap();
    assert_eq!(failed_exec.status, ExecutionStatus::Failed);
    assert!(
        failed_exec.finished_at.is_some(),
        "failed execution must have finished_at set"
    );
    assert_eq!(
        failed_exec.last_error.as_deref(),
        Some("Buildkite job failed due to remote cache outage"),
        "failed execution must record last_error"
    );
    let runs = fx.db.list_runs(&first_execution_id).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    assert!(runs[0].finished_at.is_some(), "failed run must have finished_at set");
    assert_eq!(
        runs[0].error_text.as_deref(),
        Some("Buildkite job failed due to remote cache outage"),
        "failed run must record error_text"
    );

    // 2. Parent goes to `blocked` (autostart = false) with owner question
    //    "Restart the CI fix or retire it?".
    let question_id = park_parent_with_ci_fix_owner_question(&fx);
    let blocked_parent = task_row(&fx.db, &fx.parent_id);
    assert_eq!(blocked_parent.status, TaskStatus::Blocked);
    assert!(!blocked_parent.autostart);

    // 3. Restart the CI-fix revision (`bossctl work start <revision>`).
    let restarted_exec = fx
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .audit_basis("rpc:request_execution")
                .build(),
        )
        .unwrap();
    assert_eq!(restarted_exec.status, ExecutionStatus::Ready);

    // Even before the pane spawns (dispatched / Ready), the parent has left `blocked`,
    // the moot question is withdrawn as `work_resumed`, and the board projects
    // `Review / In Revision`.
    let parent_after_dispatch = projected_parent(&fx.db, &fx.product_id, &fx.parent_id);
    assert_eq!(parent_after_dispatch.status, TaskStatus::InReview);
    assert_eq!(parent_after_dispatch.blocked_reason, None);
    assert!(parent_after_dispatch.operator_question.is_none());
    assert_eq!(board_column(&parent_after_dispatch), BoardColumn::Review);
    assert_eq!(parent_after_dispatch.review_section, Some(ReviewSection::InRevision));

    let question_record = fx
        .db
        .list_operator_questions(&fx.parent_id)
        .unwrap()
        .into_iter()
        .find(|q| q.question.id == question_id)
        .unwrap();
    assert_eq!(question_record.status, OperatorQuestionStatus::Withdrawn);

    // 4. Spawn the revision worker (`start_execution_run`) and verify the parent
    //    remains `in_review` and renders in `Review / In Revision` with the
    //    in-flight CI signal preserved for merge-poller retirement.
    fx.db
        .start_execution_run(&restarted_exec.id, "worker-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    let parent_while_running = projected_parent(&fx.db, &fx.product_id, &fx.parent_id);
    assert_eq!(parent_while_running.status, TaskStatus::InReview);
    assert_eq!(parent_while_running.blocked_reason, None);
    assert_eq!(board_column(&parent_while_running), BoardColumn::Review);
    assert_eq!(parent_while_running.review_section, Some(ReviewSection::InRevision));

    let active_signals = fx.db.active_blocked_signals(&fx.parent_id).unwrap();
    assert!(
        active_signals
            .iter()
            .any(|s| s.reason == "ci_failure" && s.attempt_id.as_deref() == Some(fx.attempt_id.as_str())),
        "in-flight ci_failure signal must stay armed for merge-poller retirement: {active_signals:?}"
    );
}

#[test]
fn dismissing_parent_question_while_revision_runs_moves_parent_to_in_review_not_backlog() {
    let (fx, first_execution_id) = setup_running_ci_fix_revision("dismiss-question-while-revision-runs");

    // Fail the first attempt, then simulate the exact state observed in production:
    // the revision was restarted and is actively running while an open question sits
    // on the `blocked` (`autostart = false`) parent, and the question is dismissed.
    fx.db
        .record_worker_failure(&first_execution_id, "first attempt failed")
        .unwrap();
    fx.db
        .mark_ci_remediation_failed(&fx.attempt_id, "first attempt failed")
        .unwrap();

    // Disable the flag transiently while starting the revision so we construct the
    // exact pre-dismissal state (parent still `blocked` with open question while
    // revision execution is `running`), then re-enable the flag and dismiss.
    fx.db.set_reconcile_parent_on_active_revision(false).unwrap();
    let question_id = park_parent_with_ci_fix_owner_question(&fx);
    let restarted = fx
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
    fx.db
        .start_execution_run(&restarted.id, "worker-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    assert_eq!(task_row(&fx.db, &fx.parent_id).status, TaskStatus::Blocked);

    fx.db.set_reconcile_parent_on_active_revision(true).unwrap();
    fx.db
        .dismiss_operator_question_from(
            &fx.parent_id,
            Some(&question_id),
            Some("Revision already restarted"),
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:dismiss_question"),
        )
        .unwrap();

    let parent = projected_parent(&fx.db, &fx.product_id, &fx.parent_id);
    assert_eq!(
        parent.status,
        TaskStatus::InReview,
        "dismissing a question on a parent with a running revision must move it out of blocked"
    );
    assert_eq!(parent.blocked_reason, None);
    assert_eq!(board_column(&parent), BoardColumn::Review);
    assert_eq!(parent.review_section, Some(ReviewSection::InRevision));
}

#[test]
fn restarting_revision_clears_parent_ci_failure_exhausted_block_to_in_revision() {
    let (fx, first_execution_id) = setup_running_ci_fix_revision("ci-exhausted-parent-restart");

    fx.db
        .fail_pane_parked_execution(&first_execution_id, "   ")
        .unwrap()
        .expect("pane-parked execution failed");
    let failed_exec = fx.db.get_execution(&first_execution_id).unwrap();
    assert_eq!(failed_exec.status, ExecutionStatus::Failed);
    assert!(failed_exec.finished_at.is_some());
    assert_eq!(failed_exec.last_error.as_deref(), Some("driver reported fatal error"));
    let runs = fx.db.list_runs(&first_execution_id).unwrap();
    assert_eq!(runs[0].status, "failed");
    assert!(runs[0].finished_at.is_some());
    assert_eq!(runs[0].error_text.as_deref(), Some("driver reported fatal error"));

    fx.db
        .mark_ci_remediation_failed(&fx.attempt_id, "driver_error")
        .unwrap();
    fx.db
        .mark_chore_blocked_ci_failure_exhausted(&fx.parent_id, PR_URL)
        .unwrap()
        .expect("parent marked blocked: ci_failure_exhausted");
    assert_eq!(task_row(&fx.db, &fx.parent_id).status, TaskStatus::Blocked);

    let restarted = fx
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
    fx.db
        .start_execution_run(&restarted.id, "worker-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();

    let parent = projected_parent(&fx.db, &fx.product_id, &fx.parent_id);
    assert_eq!(parent.status, TaskStatus::InReview);
    assert_eq!(parent.blocked_reason, None);
    assert_eq!(board_column(&parent), BoardColumn::Review);
    assert_eq!(parent.review_section, Some(ReviewSection::InRevision));
}

#[test]
fn empty_worker_failure_detail_still_closes_execution_and_run_with_finished_at_and_error() {
    let (fx, first_execution_id) = setup_running_ci_fix_revision("empty-failure-detail");
    fx.db
        .record_worker_failure_with_basis(&first_execution_id, "   ", WorkerFailureBasis::NudgeBreaker)
        .unwrap()
        .expect("worker failure recorded");

    let failed_exec = fx.db.get_execution(&first_execution_id).unwrap();
    assert_eq!(failed_exec.status, ExecutionStatus::Failed);
    assert!(failed_exec.finished_at.is_some());
    assert_eq!(failed_exec.last_error.as_deref(), Some("worker failed (nudge_breaker)"));

    let runs = fx.db.list_runs(&first_execution_id).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    assert!(runs[0].finished_at.is_some());
    assert_eq!(runs[0].error_text.as_deref(), Some("worker failed (nudge_breaker)"));
}

#[test]
fn kill_switch_and_protected_parent_holds_preserve_blocked_parent() {
    // 1. Kill switch disabled preserves legacy blocked status on parent.
    let (fx, first_execution_id) = setup_running_ci_fix_revision("kill-switch-off");
    fx.db.record_worker_failure(&first_execution_id, "failed").unwrap();
    fx.db.mark_ci_remediation_failed(&fx.attempt_id, "failed").unwrap();
    fx.db
        .mark_chore_blocked_ci_failure_exhausted(&fx.parent_id, PR_URL)
        .unwrap();
    fx.db.set_reconcile_parent_on_active_revision(false).unwrap();

    let restarted = fx
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
    fx.db
        .start_execution_run(&restarted.id, "worker-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    assert_eq!(task_row(&fx.db, &fx.parent_id).status, TaskStatus::Blocked);

    // Turning the kill switch back on and reconciling restores `in_review`.
    fx.db.set_reconcile_parent_on_active_revision(true).unwrap();
    fx.db.reconcile_product_executions(&fx.product_id).unwrap();
    assert_eq!(task_row(&fx.db, &fx.parent_id).status, TaskStatus::InReview);

    // 2. Protected holds (`deletion_signoff`) are never clobbered.
    let (fx_hold, hold_first_exec) = setup_running_ci_fix_revision("protected-holds");
    fx_hold.db.record_worker_failure(&hold_first_exec, "failed").unwrap();
    fx_hold
        .db
        .mark_ci_remediation_failed(&fx_hold.attempt_id, "failed")
        .unwrap();
    {
        let conn = fx_hold.db.connect().unwrap();
        crate::task_status_audit::execute(
            &conn,
            "test_deletion_signoff",
            "engine",
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'deletion_signoff' WHERE id = ?1",
            [&fx_hold.parent_id],
        )
        .unwrap();
    }
    fx_hold
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx_hold.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
    let held_parent = task_row(&fx_hold.db, &fx_hold.parent_id);
    assert_eq!(held_parent.status, TaskStatus::Blocked);
    assert_eq!(held_parent.blocked_reason.as_deref(), Some("deletion_signoff"));

    // 3. Unmet dependency hold on the parent is also preserved across revision start.
    let (fx_dep, dep_first_exec) = setup_running_ci_fix_revision("protected-dep-hold");
    fx_dep.db.record_worker_failure(&dep_first_exec, "failed").unwrap();
    fx_dep
        .db
        .mark_ci_remediation_failed(&fx_dep.attempt_id, "failed")
        .unwrap();
    let prereq = create_test_chore(&fx_dep.db, fx_dep.product_id.clone(), "Prerequisite task");
    {
        let conn = fx_dep.db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '1')",
            params![fx_dep.parent_id, prereq.id],
        )
        .unwrap();
        crate::task_status_audit::execute(
            &conn,
            "test_dep_hold",
            "engine",
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [&fx_dep.parent_id],
        )
        .unwrap();
    }
    fx_dep
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx_dep.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
    let dep_held_parent = task_row(&fx_dep.db, &fx_dep.parent_id);
    assert_eq!(dep_held_parent.status, TaskStatus::Blocked);
    assert_eq!(dep_held_parent.blocked_reason.as_deref(), Some("dependency"));
}

#[test]
fn finish_execution_run_failed_always_records_finished_at_and_error() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("finish-exec-run-failed")).unwrap();
    let product_id = make_revision_product(&db, "finish-exec-run-failed");
    let chore = create_test_chore(&db, product_id, "Test failure closeout");
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (_started_exec, run) = db
        .start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();

    // Even when a caller omits `record_last_error(true)` and `error_text`, finishing
    // an execution as `Failed` must close out both the execution and run with
    // `finished_at` and non-empty error text.
    let (finished_exec, finished_run, _) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&exec.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .result_summary("worker process exited unexpectedly")
                .build(),
        )
        .unwrap();

    assert_eq!(finished_exec.status, ExecutionStatus::Failed);
    assert!(finished_exec.finished_at.is_some());
    assert_eq!(
        finished_exec.last_error.as_deref(),
        Some("worker process exited unexpectedly")
    );
    assert_eq!(finished_run.status, "failed");
    assert!(finished_run.finished_at.is_some());
    assert_eq!(
        finished_run.error_text.as_deref(),
        Some("worker process exited unexpectedly")
    );
}

#[test]
fn passive_run_start_preserves_watcher_ci_failure_until_explicit_start() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("passive-ci-failure-signal")).unwrap();
    let product_id = make_revision_product(&db, "passive-ci-failure-signal");
    let parent_id = make_in_review_chore(&db, &product_id, PR_URL);
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product_id.clone(),
            work_item_id: parent_id.clone(),
            pr_url: PR_URL.to_owned(),
            pr_number: 4812,
            head_branch: "boss/exec_parent".into(),
            head_sha_at_trigger: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "trunk_queue_eviction".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    db.mark_chore_blocked_ci_failure(&parent_id, PR_URL, Some(&attempt.id))
        .unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&parent_id)
                .description("Fix queue eviction")
                .created_via(format!("ci-fix:{}", attempt.id))
                .build(),
            &checker,
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();

    let passive_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .pr_url(PR_URL)
                .build(),
        )
        .unwrap();
    db.start_execution_run(&passive_exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();

    // Watcher-owned `ci_failure` stays on the parent across passive run start so
    // queue-eviction completion guards cannot see the block silently cleared.
    let after_passive = task_row(&db, &parent_id);
    assert_eq!(after_passive.status, TaskStatus::Blocked);
    assert_eq!(after_passive.blocked_reason.as_deref(), Some("ci_failure"));

    // Once that attempt fails and the revision is explicitly restarted,
    // the parent leaves `blocked` and enters `in_review`.
    db.record_worker_failure(&passive_exec.id, "first queue-eviction fix failed")
        .unwrap();
    db.mark_ci_remediation_failed(&attempt.id, "worker_failed").unwrap();
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&revision.id)
            .explicit_start(true)
            .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
            .build(),
    )
    .unwrap();
    let after_explicit = task_row(&db, &parent_id);
    assert_eq!(after_explicit.status, TaskStatus::InReview);
    assert_eq!(after_explicit.blocked_reason, None);
}

#[test]
fn start_execution_run_publishes_parent_board_change_when_it_reconciles_blocked_parent() {
    let (fx, first_execution_id) = setup_running_ci_fix_revision("run-start-publishes-parent");
    fx.db
        .fail_pane_parked_execution(&first_execution_id, "driver reported fatal error")
        .unwrap()
        .expect("pane-parked execution failed");
    fx.db
        .mark_ci_remediation_failed(&fx.attempt_id, "driver_error")
        .unwrap();
    fx.db
        .mark_chore_blocked_ci_failure_exhausted(&fx.parent_id, PR_URL)
        .unwrap()
        .expect("parent marked blocked: ci_failure_exhausted");

    // Keep the parent blocked through dispatch so run start is the reconcile.
    fx.db.set_reconcile_parent_on_active_revision(false).unwrap();
    let restarted = fx
        .db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&fx.revision_id)
                .explicit_start(true)
                .audit_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
                .build(),
        )
        .unwrap();
    assert_eq!(task_row(&fx.db, &fx.parent_id).status, TaskStatus::Blocked);
    fx.db.set_reconcile_parent_on_active_revision(true).unwrap();

    let mut sub = fx
        .db
        .event_bus()
        .subscribe_unbounded(TopicFilter::kind(EventKind::WorkItemChanged));
    fx.db
        .start_execution_run(&restarted.id, "worker-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();

    let parent = projected_parent(&fx.db, &fx.product_id, &fx.parent_id);
    assert_eq!(parent.status, TaskStatus::InReview);
    assert_eq!(parent.blocked_reason, None);
    assert_eq!(board_column(&parent), BoardColumn::Review);
    assert_eq!(parent.review_section, Some(ReviewSection::InRevision));

    let mut saw_parent = false;
    while let Ok(event) = sub.try_recv() {
        if let Event::WorkItemChanged { task_id, product_id } = event
            && task_id == fx.parent_id
        {
            assert_eq!(product_id, fx.product_id);
            saw_parent = true;
            break;
        }
    }
    assert!(
        saw_parent,
        "start_execution_run must publish WorkItemChanged for the parent it moved out of blocked"
    );
}

#[test]
fn failed_revision_execution_does_not_lift_parent_hold_on_dismiss_or_item_reconcile() {
    let (fx, first_execution_id) = setup_running_ci_fix_revision("dead-revision-does-not-lift-parent");
    fx.db
        .fail_pane_parked_execution(&first_execution_id, "driver reported fatal error")
        .unwrap()
        .expect("pane-parked execution failed");
    fx.db
        .mark_ci_remediation_failed(&fx.attempt_id, "driver_error")
        .unwrap();
    fx.db
        .mark_chore_blocked_ci_failure_exhausted(&fx.parent_id, PR_URL)
        .unwrap()
        .expect("parent marked blocked: ci_failure_exhausted");

    let revision = task_row(&fx.db, &fx.revision_id);
    assert_eq!(revision.status, TaskStatus::Active);
    let failed_exec = fx.db.get_execution(&first_execution_id).unwrap();
    assert_eq!(failed_exec.status, ExecutionStatus::Failed);
    assert_eq!(task_row(&fx.db, &fx.parent_id).status, TaskStatus::Blocked);
    assert!(
        fx.db
            .active_blocked_signals(&fx.parent_id)
            .unwrap()
            .iter()
            .any(|s| s.reason == "ci_failure_exhausted"),
        "ci_failure_exhausted must be armed before dismiss/reconcile"
    );

    fx.db.reconcile_item_execution(&fx.parent_id).unwrap();
    let after_item_reconcile = task_row(&fx.db, &fx.parent_id);
    assert_eq!(after_item_reconcile.status, TaskStatus::Blocked);
    assert_eq!(
        after_item_reconcile.blocked_reason.as_deref(),
        Some("ci_failure_exhausted")
    );
    assert!(
        fx.db
            .active_blocked_signals(&fx.parent_id)
            .unwrap()
            .iter()
            .any(|s| s.reason == "ci_failure_exhausted"),
        "item reconcile must not clear ci_failure_exhausted without a live revision execution"
    );

    let question_id = park_parent_with_ci_fix_owner_question(&fx);
    fx.db
        .dismiss_operator_question_from(
            &fx.parent_id,
            Some(&question_id),
            Some("No live revision"),
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:dismiss_question"),
        )
        .unwrap();
    let after_dismiss = task_row(&fx.db, &fx.parent_id);
    assert_eq!(after_dismiss.status, TaskStatus::Blocked);
    assert_eq!(after_dismiss.blocked_reason.as_deref(), Some("question_dismissed"));
    assert!(
        fx.db
            .active_blocked_signals(&fx.parent_id)
            .unwrap()
            .iter()
            .any(|s| s.reason == "ci_failure_exhausted"),
        "dismissing a parent question must not clear ci_failure_exhausted without a live revision execution"
    );
}

#[test]
fn human_blocked_pr_parent_stays_blocked_across_passive_run_start_and_product_reconcile() {
    for (label, reason) in [
        ("human-block-freeform", Some("holding for release window")),
        ("human-block-null", None),
    ] {
        let db = crate::test_support::open_with_cached_schema(temp_db_path(label)).unwrap();
        let product_id = make_revision_product(&db, label);
        let parent_id = make_in_review_chore(&db, &product_id, PR_URL);
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&parent_id)
                    .description("Follow-up revision")
                    .created_via("review-findings")
                    .build(),
                &checker,
            )
            .unwrap();
        let executions = db.list_executions(Some(&revision.id)).unwrap();
        assert_eq!(executions.len(), 1);
        let exec_id = executions[0].id.clone();

        // Human manually blocks the PR parent (with either a free-form reason or NULL).
        {
            let conn = db.connect().unwrap();
            crate::task_status_audit::execute(
                &conn,
                "human_block",
                boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                "UPDATE tasks
                    SET status = 'blocked',
                        blocked_reason = ?2,
                        blocked_detail = ?3,
                        autostart = 0,
                        last_status_actor = 'human'
                  WHERE id = ?1",
                params![parent_id, reason, reason],
            )
            .unwrap();
        }

        // Starting the revision's execution run is a passive path and must not
        // override the human-placed block.
        db.start_execution_run(&exec_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        let after_start = task_row(&db, &parent_id);
        assert_eq!(
            after_start.status,
            TaskStatus::Blocked,
            "{label}: start_execution_run must preserve human-placed block"
        );
        assert_eq!(after_start.blocked_reason.as_deref(), reason);
        assert_eq!(after_start.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);

        // Product and item reconciliation are also passive and must leave the
        // human-placed block untouched while the revision runs.
        db.reconcile_product_executions(&product_id).unwrap();
        let after_product_reconcile = task_row(&db, &parent_id);
        assert_eq!(
            after_product_reconcile.status,
            TaskStatus::Blocked,
            "{label}: reconcile_product_executions must preserve human-placed block"
        );
        assert_eq!(after_product_reconcile.blocked_reason.as_deref(), reason);
        assert_eq!(
            after_product_reconcile.last_status_actor,
            boss_protocol::LAST_STATUS_ACTOR_HUMAN
        );

        db.reconcile_item_execution(&parent_id).unwrap();
        let after_item_reconcile = task_row(&db, &parent_id);
        assert_eq!(
            after_item_reconcile.status,
            TaskStatus::Blocked,
            "{label}: reconcile_item_execution must preserve human-placed block"
        );
        assert_eq!(after_item_reconcile.blocked_reason.as_deref(), reason);
    }
}

#[test]
fn passive_reconcile_lifts_engine_owned_holds_but_preserves_question_dismissed() {
    let (fx, _first_execution_id) = setup_running_ci_fix_revision("passive-allowlist-holds");

    // `question_dismissed` is only lifted on the dismissal path itself, not by
    // passive reconciliation.
    {
        let conn = fx.db.connect().unwrap();
        crate::task_status_audit::execute(
            &conn,
            "operator_question_dismissed",
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            "UPDATE tasks
                SET status = 'blocked',
                    blocked_reason = 'question_dismissed',
                    autostart = 0,
                    last_status_actor = 'human'
              WHERE id = ?1",
            [&fx.parent_id],
        )
        .unwrap();
    }
    fx.db.reconcile_product_executions(&fx.product_id).unwrap();
    let after_dismissed = task_row(&fx.db, &fx.parent_id);
    assert_eq!(after_dismissed.status, TaskStatus::Blocked);
    assert_eq!(after_dismissed.blocked_reason.as_deref(), Some("question_dismissed"));

    // Engine-owned revision-failure holds (and `awaiting_operator_answer` once
    // its question is closed) are lifted by passive reconciliation when a
    // revision is actively running.
    for reason in [
        "worker_failed",
        "ci_failure_exhausted",
        "awaiting_operator_answer",
        "execution_recovery_failed",
        "spawning_attempt_retired_unsuccessfully",
    ] {
        {
            let conn = fx.db.connect().unwrap();
            crate::task_status_audit::execute(
                &conn,
                "test_engine_hold",
                "engine",
                "UPDATE tasks
                    SET status = 'blocked',
                        blocked_reason = ?2,
                        autostart = 0,
                        last_status_actor = 'engine'
                  WHERE id = ?1",
                params![fx.parent_id, reason],
            )
            .unwrap();
        }
        fx.db.reconcile_product_executions(&fx.product_id).unwrap();
        let after = task_row(&fx.db, &fx.parent_id);
        assert_eq!(
            after.status,
            TaskStatus::InReview,
            "passive reconcile must lift engine-owned `{reason}` hold while revision runs"
        );
        assert_eq!(after.blocked_reason, None);
    }
}

#[test]
fn fail_execution_start_records_finished_at_and_last_error() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("fail-execution-start-last-error")).unwrap();
    let product_id = make_revision_product(&db, "fail-execution-start-last-error");
    let chore = create_test_chore(&db, product_id, "Start failure closeout");

    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    let (failed_exec, failed_run) = db
        .fail_execution_start(&exec.id, "worker-1", Some("repo-1"), "workspace lease timed out")
        .unwrap();

    assert_eq!(failed_exec.status, ExecutionStatus::Failed);
    assert!(
        failed_exec.finished_at.is_some(),
        "fail_execution_start must record finished_at on the execution"
    );
    assert_eq!(
        failed_exec.last_error.as_deref(),
        Some("workspace lease timed out"),
        "fail_execution_start must record last_error on the execution"
    );
    assert_eq!(failed_run.status, "failed");
    assert!(failed_run.finished_at.is_some());
    assert_eq!(failed_run.error_text.as_deref(), Some("workspace lease timed out"));

    // Whitespace-only diagnostic still records a non-empty fallback error.
    let blank_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (blank_failed_exec, blank_failed_run) = db
        .fail_execution_start(&blank_exec.id, "worker-2", None, "   ")
        .unwrap();
    assert_eq!(blank_failed_exec.status, ExecutionStatus::Failed);
    assert!(blank_failed_exec.finished_at.is_some());
    assert_eq!(
        blank_failed_exec.last_error.as_deref(),
        Some("execution failed to start")
    );
    assert_eq!(
        blank_failed_run.error_text.as_deref(),
        Some("execution failed to start")
    );
}
