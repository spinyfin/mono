use super::*;

/// `list_in_flight_executions` is the input to the engine-startup
/// reconciler: it returns rows that the engine considers actively
/// occupying a worker (non-terminal status AND a recorded cube
/// lease). This test pins the filter so the probe doesn't get
/// dragged into rows it can't classify (terminal rows, ready rows
/// without a lease, etc.).
#[test]
fn list_in_flight_executions_filters_by_status_and_lease() {
    let path = temp_db_path("list-in-flight");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);

    // (a) Running execution with a cube lease — the canonical
    //     in-flight row. Created via `start_execution_run` so the
    //     lease columns and status flip together exactly the way
    //     the dispatcher does it in production.
    let chore_a = create_test_chore(&db, product.id.clone(), "Active worker");
    let exec_a = create_ready_chore_execution(&db, chore_a.id.clone());
    db.start_execution_run(
        &exec_a.id,
        "worker-1",
        "mono",
        "lease-A",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    // (b) Non-terminal but never claimed — no lease was ever
    //     recorded. Must NOT appear: the probe has nothing to
    //     match against cube state, and the existing ghost-active
    //     sweep handles never-dispatched ready rows.
    let chore_b = create_test_chore(&db, product.id.clone(), "Stuck in queue");
    create_ready_chore_execution(&db, chore_b.id.clone());

    // (c) Terminal status — must NOT appear regardless of lease.
    let chore_c = create_test_chore(&db, product.id.clone(), "Already done");
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_c.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Completed)
            .cube_lease_id("lease-C")
            .cube_workspace_id("mono-agent-002")
            .workspace_path("/tmp/mono-agent-002")
            .build(),
    )
    .unwrap();

    let in_flight = db.list_in_flight_executions().unwrap();
    let ids: Vec<&str> = in_flight.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec![exec_a.id.as_str()]);
    let row = &in_flight[0];
    assert_eq!(row.cube_lease_id.as_deref(), Some("lease-A"));
    assert_eq!(row.cube_workspace_id.as_deref(), Some("mono-agent-001"));

    let _ = std::fs::remove_file(path);
}

#[test]
fn list_terminal_executions_holding_lease_filters_terminal_with_lease() {
    let path = temp_db_path("list-terminal-lease");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);

    let chore_a = create_test_chore(&db, product.id.clone(), "Done with leftover lease");
    let leftover = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_a.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .cube_lease_id("lease-left")
                .cube_workspace_id("ws-left")
                .workspace_path("/tmp/ws-left")
                .build(),
        )
        .unwrap();

    let chore_b = create_test_chore(&db, product.id.clone(), "Still running");
    let running = create_ready_chore_execution(&db, chore_b.id.clone());
    db.start_execution_run(&running.id, "worker-1", "mono", "lease-run", "ws-run", "/tmp/ws-run")
        .unwrap();

    let chore_c = create_test_chore(&db, product.id.clone(), "Done and released");
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore_c.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Completed)
            .build(),
    )
    .unwrap();

    let held = db.list_terminal_executions_holding_lease().unwrap();
    let ids: Vec<&str> = held.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec![leftover.id.as_str()]);
    assert_eq!(held[0].cube_lease_id.as_deref(), Some("lease-left"));

    let _ = std::fs::remove_file(path);
}

#[test]
fn record_pre_start_failure_keeps_a_recorded_lease() {
    let path = temp_db_path("pre-start-keeps-lease");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "pre-start lease");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .cube_lease_id("lease-pre")
                .cube_workspace_id("ws-pre")
                .workspace_path("/tmp/ws-pre")
                .build(),
        )
        .unwrap();

    let (retry, _, outcome) = db
        .record_pre_start_failure(
            &execution.id,
            "worker-1",
            Some("mono"),
            "positioning failed",
            &[std::time::Duration::from_secs(1)],
        )
        .unwrap();
    assert!(matches!(outcome, crate::PreStartFailureOutcome::Retry { .. }));
    assert_eq!(retry.cube_lease_id.as_deref(), Some("lease-pre"));
    assert_eq!(retry.workspace_path.as_deref(), Some("/tmp/ws-pre"));

    let (failed, _, outcome) = db
        .record_pre_start_failure(&execution.id, "worker-1", Some("mono"), "positioning failed", &[])
        .unwrap();
    assert!(matches!(outcome, crate::PreStartFailureOutcome::PermanentFail));
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(failed.cube_lease_id.as_deref(), Some("lease-pre"));
    let held = db.list_terminal_executions_holding_lease().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].id, execution.id);

    let _ = std::fs::remove_file(path);
}

/// `execution_host_id` reflects the scheduler's host selection: absent
/// before a run has started, then the exact host stamped by
/// `start_execution_run_on_host` — the read path `bossctl work
/// executions` uses to show which host ran each execution.
#[test]
fn execution_host_id_reflects_scheduler_selection() {
    let path = temp_db_path("execution-host-id");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Runs somewhere");
    let exec = create_ready_chore_execution(&db, chore.id.clone());

    assert!(db.execution_host_id(&exec.id).unwrap().is_none());

    db.start_execution_run_on_host(
        &exec.id,
        "worker-1",
        "mono",
        "lease-A",
        "mono-agent-001",
        "/tmp/mono-agent-001",
        "zakalwe",
    )
    .unwrap();
    assert_eq!(db.execution_host_id(&exec.id).unwrap().as_deref(), Some("zakalwe"));

    let _ = std::fs::remove_file(path);
}

#[test]
fn completion_source_records_with_completed_status_and_stays_null_otherwise() {
    use boss_protocol::execution_completion_source as cs;

    let path = temp_db_path("execution-completion-source");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore_pr = create_test_chore(&db, product.id.clone(), "PR completion");
    let chore_parked = create_test_chore(&db, product.id.clone(), "Parked completion");
    let chore_failed = create_test_chore(&db, product.id.clone(), "Failed run");

    let exec_pr = create_ready_chore_execution(&db, chore_pr.id.clone());
    db.start_execution_run(&exec_pr.id, "w-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    let completed_pr = db
        .record_worker_pr_completion_with_extras(
            &exec_pr.id,
            "https://github.com/spinyfin/mono/pull/999",
            WorkerPrCompletionTarget::InReview,
            WorkerPrCompletionExtras::builder()
                .completion_source(cs::PROPOSAL)
                .build(),
        )
        .unwrap()
        .expect("PR completion recorded");
    assert_eq!(completed_pr.execution.status, ExecutionStatus::Completed);
    assert_eq!(completed_pr.execution.completion_source.as_deref(), Some(cs::PROPOSAL));

    let exec_parked = create_ready_chore_execution(&db, chore_parked.id.clone());
    db.start_execution_run(&exec_parked.id, "w-2", "repo-1", "lease-2", "ws-2", "/tmp/ws-2")
        .unwrap();
    let completed_parked = db
        .complete_pane_parked_execution_with_source(
            &exec_parked.id,
            "completed",
            Some("replied"),
            Some(cs::ANSWER_AGENT_RECONCILE),
        )
        .unwrap()
        .expect("parked completion recorded");
    assert_eq!(completed_parked.status, ExecutionStatus::Completed);
    assert_eq!(
        completed_parked.completion_source.as_deref(),
        Some(cs::ANSWER_AGENT_RECONCILE)
    );

    let exec_failed = create_ready_chore_execution(&db, chore_failed.id.clone());
    let (_, run_failed) = db
        .start_execution_run(&exec_failed.id, "w-3", "repo-1", "lease-3", "ws-3", "/tmp/ws-3")
        .unwrap();
    let (failed, _, _) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&exec_failed.id)
                .run_id(&run_failed.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .completion_source(cs::RUNNER_TERMINAL)
                .error_text("boom")
                .build(),
        )
        .unwrap();
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(
        failed.completion_source, None,
        "non-completed executions must keep completion_source NULL"
    );

    let _ = std::fs::remove_file(path);
}

/// Every execution read path maps the diagnostic columns the CLI shows: the
/// wait reason, its blocker, launch outcome flags, provenance, progression
/// disposition and the host. A select list that drifts from `map_execution`
/// fails here rather than as a missing field in `boss task executions`.
#[test]
fn execution_reads_map_wait_launch_and_provenance_columns() {
    let path = temp_db_path("execution-diagnostic-columns");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Held and failed");
    let held = create_ready_chore_execution(&db, chore.id.clone());
    let plain = create_ready_chore_execution(&db, chore.id.clone());

    db.set_dispatch_wait_with_blocker(&held.id, "awaiting_predecessor_preservation", Some("exec_blocker"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
             SET created_via = 'progression_sweep', launch_failed = 1, force_launched = 1,
                 operator_forced_admission = 1, progression_disposition = 'no_action',
                 completion_source = 'proposal', host_id = 'zakalwe', last_error = 'workspace lease failed'
             WHERE id = ?1",
            [&held.id],
        )
        .unwrap();

    let check = |execs: Vec<WorkExecution>| {
        let held = execs.iter().find(|e| e.id == held.id).expect("held execution listed");
        assert_eq!(
            held.dispatch_wait_reason.as_deref(),
            Some("awaiting_predecessor_preservation")
        );
        assert!(held.dispatch_wait_since.is_some());
        assert_eq!(held.dispatch_wait_blocker_id.as_deref(), Some("exec_blocker"));
        assert_eq!(held.created_via.as_deref(), Some("progression_sweep"));
        assert!(held.launch_failed && held.force_launched && held.operator_forced_admission);
        assert_eq!(held.progression_disposition.as_deref(), Some("no_action"));
        assert_eq!(held.completion_source.as_deref(), Some("proposal"));
        assert_eq!(held.host_id.as_deref(), Some("zakalwe"));
        assert_eq!(held.last_error.as_deref(), Some("workspace lease failed"));

        let plain = execs.iter().find(|e| e.id == plain.id).expect("plain execution listed");
        assert_eq!(plain.dispatch_wait_blocker_id, None);
        assert_eq!(plain.created_via, None);
        assert!(!plain.launch_failed && !plain.force_launched && !plain.operator_forced_admission);
        assert_eq!(plain.progression_disposition, None);
        assert_eq!(plain.completion_source, None);
        assert_eq!(plain.host_id, None);
    };
    check(db.list_executions(Some(&chore.id)).unwrap());
    check(db.list_executions_for_chain(&chore.id).unwrap());
    check(vec![
        db.get_execution(&held.id).unwrap(),
        db.get_execution(&plain.id).unwrap(),
    ]);

    let _ = std::fs::remove_file(path);
}

/// End-to-end coverage for the engine-startup reconcile path with
/// a mix of live, dead, and unknown persisted runs — the explicit
/// acceptance test from the work-item brief. We exercise this at
/// the `reconcile_active_dispatch` level (not the cube probe
/// level, which has its own tests in `run_reconcile`) so we pin
/// the contract: live + unknown rows are left intact, only dead
/// rows are abandoned and redispatched.
#[test]
fn reconcile_with_mixed_verdicts_only_redispatches_dead_runs() {
    use std::collections::HashSet;
    let path = temp_db_path("reconcile-mixed");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);

    // Three chores, each with a `running` execution and a recorded
    // cube lease — exactly the shape `start_execution_run`
    // produces.  The engine restarts; the probe will classify
    // each row and feed `reconcile_active_dispatch`.
    let live = create_test_chore(&db, product.id.clone(), "Worker still up");
    let exec_live = create_ready_chore_execution(&db, live.id.clone());
    db.start_execution_run(
        &exec_live.id,
        "worker-1",
        "mono",
        "lease-LIVE",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    let dead = create_test_chore(&db, product.id.clone(), "Worker died with engine");
    let exec_dead = create_ready_chore_execution(&db, dead.id.clone());
    db.start_execution_run(
        &exec_dead.id,
        "worker-2",
        "mono",
        "lease-DEAD",
        "mono-agent-002",
        "/tmp/mono-agent-002",
    )
    .unwrap();

    let unknown = create_test_chore(&db, product.id.clone(), "Cube didn't know");
    let exec_unknown = create_ready_chore_execution(&db, unknown.id.clone());
    db.start_execution_run(
        &exec_unknown.id,
        "worker-3",
        "mono",
        "lease-UNK",
        "mono-agent-003",
        "/tmp/mono-agent-003",
    )
    .unwrap();

    // Simulate the cube probe's output: live + unknown stay in
    // the skip-dispatch set; dead falls out and gets redispatched.
    let skip_dispatch: HashSet<String> = [exec_live.id.clone(), exec_unknown.id.clone()].into_iter().collect();

    let redispatched = db
        .reconcile_active_dispatch(|execution_id| skip_dispatch.contains(execution_id))
        .unwrap();
    assert_eq!(
        redispatched,
        vec![dead.id.clone()],
        "only the dead run's work item should be redispatched",
    );

    // Live row: unchanged. Still `running` with the original lease.
    let live_after = db.list_executions(Some(&live.id)).unwrap();
    assert_eq!(live_after.len(), 1, "live execution row must be preserved");
    assert_eq!(live_after[0].status, ExecutionStatus::Running);
    assert_eq!(live_after[0].cube_lease_id.as_deref(), Some("lease-LIVE"));

    // Unknown row: also unchanged. The probe didn't know either
    // way, so we MUST NOT redispatch — that's the conservatism
    // the work-item brief insists on ("ambiguous → leave alone").
    let unknown_after = db.list_executions(Some(&unknown.id)).unwrap();
    assert_eq!(unknown_after.len(), 1, "unknown execution row must be preserved");
    assert_eq!(unknown_after[0].status, ExecutionStatus::Running);
    assert_eq!(unknown_after[0].cube_lease_id.as_deref(), Some("lease-UNK"));

    // Dead row: original abandoned, fresh `ready` row inserted
    // alongside it. The dispatcher will pick up the new row on
    // its next tick.
    let dead_after = db.list_executions(Some(&dead.id)).unwrap();
    assert_eq!(
        dead_after.len(),
        2,
        "dead row gets a redispatch alongside the abandonment"
    );
    let original = dead_after.iter().find(|e| e.id == exec_dead.id).unwrap();
    assert_eq!(original.status, ExecutionStatus::Abandoned);
    assert!(original.finished_at.is_some());
    let fresh = dead_after.iter().find(|e| e.id != exec_dead.id).unwrap();
    assert_eq!(fresh.status, ExecutionStatus::Ready);

    let _ = std::fs::remove_file(path);
}

/// Direct API test for the per-call live-aware path the kanban
/// drag uses. Same shape as the reconcile-stale test but driven
/// through `request_execution_with_live_check`.
#[test]
fn request_execution_marks_existing_stale_when_no_live_worker() {
    let path = temp_db_path("request-stale");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Stale chore");
    let stale = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingHuman)
                .build(),
        )
        .unwrap();

    let new_exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |_| false,
        )
        .unwrap();

    assert_ne!(new_exec.id, stale.id, "expected a brand new execution row");
    assert_eq!(new_exec.status, ExecutionStatus::Ready);

    let stale_after = db
        .list_executions(Some(&chore.id))
        .unwrap()
        .into_iter()
        .find(|e| e.id == stale.id)
        .unwrap();
    assert_eq!(stale_after.status, ExecutionStatus::Abandoned);
    assert!(stale_after.finished_at.is_some());
}

/// The `abandon_stale_and_redispatch` decision in
/// `request_execution_in_tx_with_live_check` must publish
/// `ExecutionTerminal` for the row it abandons — same coverage as
/// [`request_execution_marks_existing_stale_when_no_live_worker`], but
/// asserting on the event-bus side effect rather than the row state.
#[tokio::test]
async fn request_execution_stale_redispatch_publishes_execution_terminal() {
    let path = temp_db_path("request-stale-publishes-terminal");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Stale chore");
    let stale = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingHuman)
                .build(),
        )
        .unwrap();
    let mut sub = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::ExecutionTerminal,
    ));

    let new_exec = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |_| false,
        )
        .unwrap();
    assert_ne!(new_exec.id, stale.id, "expected a brand new execution row");

    let event = sub
        .recv()
        .await
        .expect("ExecutionTerminal published after abandoning the stale execution");
    assert_eq!(
        event,
        Event::ExecutionTerminal {
            execution_id: stale.id.clone(),
            task_id: chore.id.clone(),
            host_id: "local".to_owned(),
            pool_claim: None,
        }
    );
}

/// Regression for the 2026-07-03 dispatch race: two `dispatch_decision`
/// evaluations landing within the scheduler pickup window (e.g. the
/// product-executions reconciler racing the normal `RequestExecution`
/// path after an engine restart) must not abandon-and-recreate a fresh
/// `ready` row that no worker has claimed yet. The runtime `is_live`
/// oracle only answers "is a worker slot attached to this execution",
/// which is trivially false for a row nothing has picked up — before
/// the fix, a second evaluation within milliseconds of the first
/// abandoned the still-fresh row and inserted a duplicate (the
/// `abandon_stale_and_redispatch` decision firing on a zero-run `ready`
/// row), and any worker that later picked up the abandoned row crashed
/// on dispatch.
#[test]
fn request_execution_reuses_ready_row_with_no_run_within_pickup_window() {
    let path = temp_db_path("request-ready-no-run-race");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Race chore");

    // First evaluation: no prior execution — creates the first `ready` row.
    let first = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(first.status, ExecutionStatus::Ready);

    // Second evaluation, milliseconds later: the scheduler has not yet
    // picked up the row, so `is_live` reports false for any execution id
    // — exactly like the runtime oracle would for a row no worker has
    // attached to. The row still has zero `work_runs` rows.
    let second = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |_| false,
        )
        .unwrap();

    assert_eq!(
        second.id, first.id,
        "an un-dispatched ready row with zero runs must be reused, not abandoned"
    );
    assert_eq!(second.status, ExecutionStatus::Ready);

    let all = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(
        all.len(),
        1,
        "no duplicate execution should be created for a ready row with zero runs"
    );
    assert_ne!(all[0].status, ExecutionStatus::Abandoned);
}

/// When drag-to-Doing fires for a chore whose latest non-terminal
/// execution is a stale (no live worker) `ci_remediation`, the engine
/// must re-queue that execution (flip `waiting_human` → `ready`) rather
/// than abandoning it and spawning a fresh `chore_implementation`. The
/// existing execution row carries `pr_head_before` and the old workspace
/// context; re-queuing it routes the new worker back to the existing
/// branch/PR rather than re-implementing from scratch.
///
/// The drag-to-Doing case: task is already `active` before
/// `request_execution` is called (the UI sets status first).
#[test]
fn request_execution_requeues_stale_ci_remediation_drag_to_doing() {
    let path = temp_db_path("req-ci-remediation-drag");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "CI-failing chore");
    // Simulate: chore is active (UI already dragged to Doing),
    // and a previous ci_remediation worker ran but is now gone.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let ci_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::WaitingHuman)
                .cube_workspace_id("mono-agent-001")
                .cube_lease_id("lease-ci-old")
                .workspace_path("/ws/mono-agent-001")
                .build(),
        )
        .unwrap();

    let requeued = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .explicit_start(true)
                .work_item_id(chore.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();

    assert_eq!(
        requeued.id, ci_exec.id,
        "must reuse the ci_remediation row, not create a new one"
    );
    assert_eq!(requeued.status, ExecutionStatus::Ready);
    assert_eq!(requeued.kind, ExecutionKind::CiRemediation);
    assert_eq!(
        requeued.preferred_workspace_id.as_deref(),
        Some("mono-agent-001"),
        "old workspace promoted to preferred so dispatcher can re-claim it",
    );
    assert!(requeued.cube_lease_id.is_none(), "stale lease must be cleared");
    assert!(requeued.cube_workspace_id.is_none(), "stale workspace columns cleared");

    let all = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(all.len(), 1, "no new execution row inserted");
}

/// Same ci_remediation re-queue semantics via `bossctl work start`:
/// the task is still `status='blocked'` (ci_failure) when
/// `request_execution` is called (the CLI does not flip kanban status
/// first). The engine must clear the ci_failure block so
/// `start_execution_run` can advance the task to `active`, and must
/// insert a ci_failure_suppression so the CI watch does not immediately
/// re-flip the task before the worker pushes a fix.
#[test]
fn request_execution_requeues_ci_remediation_from_blocked_bossctl_path() {
    let path = temp_db_path("req-ci-remediation-bossctl");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "CI blocked chore");
    let pr_url = "https://github.com/spinyfin/mono/pull/686".to_owned();
    // Move to in_review so mark_chore_blocked_ci_failure accepts.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    // Insert a ci_remediations row so the suppression can key on a head sha.
    db.insert_ci_remediation(CiRemediationInsertInput {
        product_id: product.id.clone(),
        work_item_id: chore.id.clone(),
        pr_url: pr_url.clone(),
        pr_number: 686,
        head_branch: "boss/exec_18b0bee86849d850_11".into(),
        head_sha_at_trigger: "sha-abc123".into(),
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: "[]".into(),
        failure_kind: "pr_branch_ci".into(),
        before_commit_sha: None,
    })
    .unwrap();
    // Flip to blocked: ci_failure (marks task.status='blocked').
    db.mark_chore_blocked_ci_failure(&chore.id, &pr_url, None).unwrap();
    let task_before = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected Task/Chore, got {other:?}"),
    };
    assert_eq!(task_before.status, TaskStatus::Blocked);
    assert_eq!(task_before.blocked_reason.as_deref(), Some("ci_failure"));

    // ci_remediation execution was created and ran, but worker is now gone.
    let ci_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::WaitingHuman)
                .cube_workspace_id("mono-agent-001")
                .cube_lease_id("lease-ci-old")
                .workspace_path("/ws/mono-agent-001")
                .build(),
        )
        .unwrap();

    let requeued = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .explicit_start(true)
                .work_item_id(chore.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();

    assert_eq!(requeued.id, ci_exec.id, "must reuse ci_remediation row");
    assert_eq!(requeued.status, ExecutionStatus::Ready);
    assert_eq!(requeued.kind, ExecutionKind::CiRemediation);
    assert_eq!(requeued.preferred_workspace_id.as_deref(), Some("mono-agent-001"),);
    assert!(requeued.cube_lease_id.is_none());

    // Task must have been unblocked so start_execution_run can advance it.
    let task_after = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected Task/Chore, got {other:?}"),
    };
    assert_eq!(task_after.status, TaskStatus::Todo, "ci_failure block cleared to todo");
    assert!(task_after.blocked_reason.is_none());

    // Suppression row must exist so the CI watch stays quiet.
    assert!(
        db.is_ci_failure_suppressed(&chore.id, "sha-abc123").unwrap(),
        "suppression row must be keyed on the ci_remediations head sha",
    );
}

/// An explicit restart of a `blocked: ci_failure` owner whose CI
/// remediation failed before starting clears the block, suppresses the
/// existing CI failure, and reuses the failed execution.
#[test]
fn request_execution_clears_ci_failure_block_for_failed_start_ci_remediation() {
    let path = temp_db_path("req-ci-remediation-failed-start");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "CI failed-start chore");
    let pr_url = "https://github.com/spinyfin/mono/pull/777".to_owned();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.insert_ci_remediation(CiRemediationInsertInput {
        product_id: product.id.clone(),
        work_item_id: chore.id.clone(),
        pr_url: pr_url.clone(),
        pr_number: 777,
        head_branch: "boss/ci-failed-start".into(),
        head_sha_at_trigger: "sha-failed-start".into(),
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: "[]".into(),
        failure_kind: "pr_branch_ci".into(),
        before_commit_sha: None,
    })
    .unwrap();
    db.mark_chore_blocked_ci_failure(&chore.id, &pr_url, None).unwrap();
    let ci_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.claim_execution_for_dispatch(&ci_exec.id).unwrap();
    let (failed, _, outcome) = db
        .record_pre_start_failure(&ci_exec.id, "worker-1", None, "no eligible host", &[])
        .unwrap();
    assert!(matches!(outcome, crate::PreStartFailureOutcome::PermanentFail));
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert!(failed.started_at.is_none());
    assert!(failed.pre_start_failure_count > 0);

    let requeued = request_manual_execution(&db, chore.id.clone());

    assert_eq!(requeued.id, ci_exec.id, "must reuse the failed-start ci_remediation");
    assert_eq!(requeued.status, ExecutionStatus::Ready);
    assert_eq!(requeued.kind, ExecutionKind::CiRemediation);

    let task_after = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected Task/Chore, got {other:?}"),
    };
    assert_eq!(task_after.status, TaskStatus::Todo, "ci_failure block cleared to todo");
    assert!(task_after.blocked_reason.is_none());
    assert!(
        db.is_ci_failure_suppressed(&chore.id, "sha-failed-start").unwrap(),
        "suppression row must be keyed on the ci_remediations head sha",
    );
}

/// A plain `request_execution` (no force, explicit start, deferred start
/// effects, or dispatch-failure-recovery audit basis) re-queues a
/// failed-start ci_remediation without resetting its pre-start counter.
#[test]
fn request_execution_keeps_pre_start_failure_count_for_failed_start_ci_remediation() {
    let path = temp_db_path("req-ci-remediation-keep-pre-start-count");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "CI keep-count chore");
    let ci_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.claim_execution_for_dispatch(&ci_exec.id).unwrap();
    let (failed, _, outcome) = db
        .record_pre_start_failure(&ci_exec.id, "worker-1", None, "no eligible host", &[])
        .unwrap();
    assert!(matches!(outcome, crate::PreStartFailureOutcome::PermanentFail));
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert!(failed.started_at.is_none());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_not_before = '999' WHERE id = ?1",
            [&ci_exec.id],
        )
        .unwrap();
    let before = db.get_execution(&ci_exec.id).unwrap();
    assert!(before.pre_start_failure_count > 0);
    assert_eq!(before.dispatch_not_before.as_deref(), Some("999"));
    assert_eq!(before.last_error.as_deref(), Some("no eligible host"));

    // Automatic retry retains its failure count and backoff; a manual start resets them.
    let requeued = db
        .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();

    assert_eq!(requeued.id, ci_exec.id, "must reuse the failed-start ci_remediation");
    assert_eq!(requeued.status, ExecutionStatus::Ready);
    assert_eq!(requeued.kind, ExecutionKind::CiRemediation);
    assert_eq!(requeued.pre_start_failure_count, before.pre_start_failure_count);
    assert_eq!(requeued.dispatch_not_before, before.dispatch_not_before);
    assert_eq!(requeued.last_error, before.last_error);
}

/// Re-dispatch storm guard (`task_18b347260cd7da80_e`). A work item
/// whose genuinely-live `running` execution is shadowed by a NEWER
/// terminal execution (a prior re-dispatch that stalled and was
/// orphaned) must NOT get a fresh dispatch. The idempotency check
/// must key off the live execution, not the latest-by-created_at
/// row — otherwise every sweep spawns another duplicate that claims
/// a worker and stalls.
#[test]
fn request_execution_suppressed_when_older_execution_is_live() {
    let path = temp_db_path("redispatch-storm-suppress");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "R693");

    // The live run (La Forge): created first, so it is the OLDER row.
    let live = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    // A stalled re-dispatch that was orphaned: NEWER, terminal,
    // shadows `live` as the latest-by-created_at row.
    let phantom = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Orphaned)
                .build(),
        )
        .unwrap();
    // Sanity: the phantom is the latest row (the trap).
    assert_eq!(
        query_latest_execution_for_work_item(&db.connect().unwrap(), &chore.id)
            .unwrap()
            .unwrap()
            .id,
        phantom.id,
        "test setup: newer terminal execution must shadow the live one",
    );

    // The live execution is genuinely claimed by a worker.
    let result = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |exec_id| exec_id == live.id,
        )
        .unwrap();

    assert_eq!(
        result.id, live.id,
        "must return the live execution, not spawn a duplicate",
    );
    assert_eq!(result.status, ExecutionStatus::Running);
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2, "no new execution may be created");
    let _ = std::fs::remove_file(path);
}

/// Counterpart to the storm-suppression test: when the live-status
/// execution is NOT actually claimed by a worker (the worker died
/// with the DB still saying `running`), the dead row must be
/// abandoned and a fresh `ready` execution created. This is the
/// legitimate re-dispatch path the storm guard must not break.
#[test]
fn request_execution_redispatches_when_live_execution_not_claimed() {
    let path = temp_db_path("redispatch-storm-deadworker");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "dead-worker");
    let dead = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    let result = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |_| false,
        )
        .unwrap();

    assert_eq!(
        result.status,
        ExecutionStatus::Ready,
        "a fresh ready execution must be created"
    );
    assert_ne!(result.id, dead.id, "must not reuse the dead execution");
    let dead_after = query_execution(&db.connect().unwrap(), &dead.id).unwrap().unwrap();
    assert_eq!(
        dead_after.status,
        ExecutionStatus::Abandoned,
        "the un-claimed live-status row must be abandoned",
    );
    let _ = std::fs::remove_file(path);
}

/// Detachment fix (`task_18b347260cd7da80_e`). `current_execution_id`
/// (`TaskRuntime.execution_id`) and the kanban card must follow the
/// live worker, not a newer terminal phantom left behind by a
/// re-dispatch storm.
#[test]
fn task_runtime_follows_live_execution_not_newer_terminal() {
    let path = temp_db_path("runtime-follows-live");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "R693");
    let live = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    // Newer terminal phantom that detaches the card under the bug.
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Orphaned)
            .build(),
    )
    .unwrap();

    let runtime = db.get_task_runtime(&chore.id).unwrap();
    assert_eq!(
        runtime.execution_id.as_deref(),
        Some(live.id.as_str()),
        "runtime must point at the live execution, not the newer phantom",
    );
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Running));
    let _ = std::fs::remove_file(path);
}

/// Companion coverage for the all-terminal execution shape:
/// when there is NO live execution and the newest row is an `abandoned`
/// redundant/superseded duplicate, `query_task_runtime` must fall back to the
/// most recent non-abandoned execution. Otherwise a successfully COMPLETED
/// revision renders as `abandoned` ("broken") in `agents status` because a
/// duplicate that never ran shadows it.
#[test]
fn task_runtime_prefers_completed_over_abandoned_duplicate() {
    let path = temp_db_path("runtime-prefers-completed-over-abandoned");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "all-terminal executions");

    // The execution that actually did the work and completed.
    let completed = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    // A newer, redundant duplicate abandoned without ever running
    // (mark_execution_redundant). It must NOT shadow the completed sibling.
    let abandoned = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Abandoned)
                .build(),
        )
        .unwrap();
    // Guarantee the abandoned dup is the newest row by created_at (epoch-secs
    // granularity would otherwise tie same-second creates).
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET created_at = '9999999999' WHERE id = ?1",
            rusqlite::params![abandoned.id],
        )
        .unwrap();

    let runtime = db.get_task_runtime(&chore.id).unwrap();
    assert_eq!(
        runtime.execution_id.as_deref(),
        Some(completed.id.as_str()),
        "runtime must prefer the completed execution over the newer abandoned duplicate",
    );
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Completed));
    let _ = std::fs::remove_file(path);
}

/// Reaping a running execution stamps it `orphaned` (terminal),
/// preserves the cube workspace columns, and stamps any active
/// work_runs with status='orphaned' + the supplied reason as the
/// run's `result_summary`. The orphan path is what
/// `bossctl agents reap` and the engine-startup reaper both call.
#[test]
fn mark_execution_orphaned_preserves_workspace_and_stamps_run() {
    let path = temp_db_path("reap-orphan");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Orphan candidate");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (_running, run) = db
        .start_execution_run(
            &execution.id,
            "worker-orphan",
            "mono",
            "lease-ORPH",
            "mono-agent-004",
            "/tmp/mono-agent-004",
        )
        .unwrap();

    let reason = "test reap: simulated pane death";
    let orphaned = db.mark_execution_orphaned(&execution.id, reason).unwrap();
    assert_eq!(orphaned.status, ExecutionStatus::Orphaned);
    assert!(orphaned.finished_at.is_some(), "orphan reap must stamp finished_at",);
    // Workspace columns MUST be preserved — that's the whole
    // contract that lets the next worker resume the same branch.
    assert_eq!(orphaned.cube_lease_id.as_deref(), Some("lease-ORPH"));
    assert_eq!(orphaned.cube_workspace_id.as_deref(), Some("mono-agent-004"));
    assert_eq!(orphaned.workspace_path.as_deref(), Some("/tmp/mono-agent-004"));

    // And the run record gets the reason as its result_summary so
    // an operator can later see why the row went terminal.
    let run_after = db.get_run(&run.id).unwrap();
    assert_eq!(run_after.status, "orphaned");
    assert!(run_after.finished_at.is_some());
    assert_eq!(run_after.result_summary.as_deref(), Some(reason));

    let _ = std::fs::remove_file(path);
}

/// Regression: `PaneSpawnRunner` stamps `work_runs.finished_at` (with a
/// generic "spawned pane" `result_summary`) the instant the pane comes up —
/// before the worker ever produces a shell. When a subsequent
/// never-started-spawn reap calls `mark_execution_orphaned`, the run row is
/// already closed, so the reason must still land somewhere durable
/// (`error_text`) instead of being silently dropped because both of the
/// `result_summary` write's guards (`finished_at IS NULL`,
/// `COALESCE(result_summary, …)`) are defeated. `result_summary` itself must
/// be left untouched — this fix must not clobber the legitimate spawn-confirm
/// message.
#[test]
fn mark_execution_orphaned_records_reason_in_error_text_when_run_already_closed() {
    let path = temp_db_path("reap-orphan-already-closed-run");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Orphan candidate, closed run");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (_running, run) = db
        .start_execution_run(
            &execution.id,
            "worker-orphan-2",
            "mono",
            "lease-ORPH2",
            "mono-agent-005",
            "/tmp/mono-agent-005",
        )
        .unwrap();

    // Simulate `PaneSpawnRunner`'s spawn-confirm completion: the run row is
    // closed with a generic summary before the worker ever produces a shell.
    let spawn_confirm_summary = "Spawned worker pane in slot 3 (shell pid 4242).";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET finished_at = '1000', result_summary = ?2 WHERE id = ?1",
            rusqlite::params![run.id, spawn_confirm_summary],
        )
        .unwrap();

    let reason = "ghostty_surface_new returned NULL (no active display)";
    let orphaned = db.mark_execution_orphaned(&execution.id, reason).unwrap();
    assert_eq!(orphaned.status, ExecutionStatus::Orphaned);

    let run_after = db.get_run(&run.id).unwrap();
    // The pre-existing spawn-confirm summary must survive untouched.
    assert_eq!(run_after.result_summary.as_deref(), Some(spawn_confirm_summary));
    // But the real orphan reason must now be durable in error_text.
    assert_eq!(
        run_after.error_text.as_deref(),
        Some(reason),
        "the reap reason must land in error_text even when the run row was already \
         closed at spawn-confirm time",
    );

    let _ = std::fs::remove_file(path);
}

/// Reaping a row that's already terminal must error rather than
/// silently no-op — same contract as `cancel_execution`. This is
/// what stops the engine-startup reaper from racing the existing
/// `heal_ghost_active_chores` sweep into a double-stamp.
#[test]
fn mark_execution_orphaned_errors_on_already_terminal() {
    let path = temp_db_path("reap-already-terminal");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Already done");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();

    let err = db
        .mark_execution_orphaned(&execution.id, "test")
        .expect_err("terminal rows must refuse reap");
    let msg = format!("{err:#}");
    assert!(msg.contains("terminal"), "expected terminal-status error, got: {msg}",);

    let _ = std::fs::remove_file(path);
}

/// A pane-spawn failure must pull the card out of `active` and back
/// to `todo`, stamping `last_status_actor = 'engine'`. Without it
/// the card is stranded green in Doing and the orphan-active sweep
/// re-dispatches the same doomed spawn every cycle. The guard must
/// only fire on `active` rows (never stomping a `done`/`blocked`
/// move) and report whether it demoted anything.
#[test]
fn demote_active_work_item_to_todo_resets_active_card() {
    let path = temp_db_path("demote-active-to-todo");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Stuck in Doing");
    // Human dragged it to Doing → active, stamped 'human'.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.force_last_status_actor_for_test(&chore.id, "human").unwrap();

    let status_and_actor = |db: &WorkDb| match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => (t.status, t.last_status_actor),
        other => panic!("expected chore, got {other:?}"),
    };

    // First demote returns true and resets to todo + engine actor.
    assert!(db.demote_active_work_item_to_todo(&chore.id).unwrap());
    let (status, actor) = status_and_actor(&db);
    assert_eq!(status, TaskStatus::Todo);
    assert_eq!(actor, "engine");

    // Idempotent: a second demote finds no `active` row → false,
    // and does not touch the now-`todo` row.
    assert!(!db.demote_active_work_item_to_todo(&chore.id).unwrap());
    assert_eq!(status_and_actor(&db).0, TaskStatus::Todo);

    // Guard: a `done` card is never stomped back to todo.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!db.demote_active_work_item_to_todo(&chore.id).unwrap());
    assert_eq!(status_and_actor(&db).0, TaskStatus::Done);

    let _ = std::fs::remove_file(path);
}

/// After the startup reaper marks an execution `orphaned`, the
/// next `reconcile_active_dispatch` pass creates a fresh `ready`
/// row whose `preferred_workspace_id` inherits the orphan's
/// `cube_workspace_id`. Without this, cube would lease any free
/// workspace and the new worker would start against `main` on an
/// unrelated branch — losing the in-progress work the orphan was
/// driving.
#[test]
fn reconcile_inherits_workspace_id_from_orphaned_predecessor() {
    let path = temp_db_path("reconcile-orphan-workspace");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Resumable orphan");
    // Drive the chore into `active` so reconcile considers it.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker-orphan",
        "mono",
        "lease-ORPH",
        "mono-agent-005",
        "/tmp/mono-agent-005",
    )
    .unwrap();

    // Reaper pass: simulate the startup probe's Dead verdict.
    db.mark_execution_orphaned(&execution.id, "test orphan").unwrap();

    // Reconcile pass: predecessor is terminal-orphaned, so a fresh
    // ready row is inserted. The new row must inherit the orphan's
    // workspace_id as its preferred_workspace_id.
    let redispatched = db.reconcile_active_dispatch(|_| true).unwrap();
    assert_eq!(redispatched, vec![chore.id.clone()]);

    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(executions.len(), 2);
    let orphan_after = executions.iter().find(|e| e.id == execution.id).unwrap();
    assert_eq!(orphan_after.status, ExecutionStatus::Orphaned);
    // Workspace preserved on the orphan row.
    assert_eq!(orphan_after.cube_workspace_id.as_deref(), Some("mono-agent-005"));

    let fresh = executions.iter().find(|e| e.id != execution.id).unwrap();
    assert_eq!(fresh.status, ExecutionStatus::Ready);
    assert_eq!(
        fresh.preferred_workspace_id.as_deref(),
        Some("mono-agent-005"),
        "fresh ready row must inherit the orphan's workspace_id so cube re-leases the same branch",
    );
    // The new row doesn't carry the cube lease directly — that's
    // set by `start_execution_run` when the dispatcher claims it.
    assert!(fresh.cube_lease_id.is_none());

    let _ = std::fs::remove_file(path);
}

/// `reconcile_active_dispatch` does NOT inherit workspace_id from
/// predecessors that landed in a different terminal status
/// (`abandoned`, `cancelled`, `failed`). Those are intentional
/// throwaways — a redispatch shouldn't drag forward a workspace
/// the human or engine deliberately cut loose.
#[test]
fn reconcile_does_not_inherit_workspace_from_non_orphaned_terminal() {
    let path = temp_db_path("reconcile-no-inherit");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cancelled predecessor");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker-cancel",
        "mono",
        "lease-CAN",
        "mono-agent-006",
        "/tmp/mono-agent-006",
    )
    .unwrap();
    db.cancel_execution(&execution.id).unwrap();
    // Cancel reset kanban → todo. Drive it back to active so
    // reconcile re-considers the work item.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let redispatched = db.reconcile_active_dispatch(|_| true).unwrap();
    assert_eq!(redispatched, vec![chore.id.clone()]);

    let executions = db.list_executions(Some(&chore.id)).unwrap();
    let fresh = executions.iter().find(|e| e.id != execution.id).unwrap();
    assert!(
        fresh.preferred_workspace_id.is_none(),
        "cancelled predecessor must NOT propagate workspace_id forward; got {fresh:?}",
    );

    let _ = std::fs::remove_file(path);
}

/// And the inverse: live-worker → idempotent.
#[test]
fn request_execution_is_idempotent_when_existing_run_is_live() {
    let path = temp_db_path("request-live");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Live chore");
    let live = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingHuman)
                .build(),
        )
        .unwrap();

    let returned = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder().work_item_id(chore.id.clone()).build(),
            |_| true,
        )
        .unwrap();

    assert_eq!(returned.id, live.id, "live worker → reuse existing execution",);
    assert_eq!(
        db.list_executions(Some(&chore.id)).unwrap().len(),
        1,
        "no duplicate execution should be inserted",
    );
}

/// Reconcile must NOT touch chores that aren't `active`. A
/// `todo`/`done`/`archived` chore in the table is just data; the
/// kanban Doing contract only applies to `active`.
#[test]
fn reconcile_ignores_non_active_chores() {
    let path = temp_db_path("reconcile-non-active");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let _todo_chore = create_test_chore(&db, product.id.clone(), "Stays in backlog");
    let done_chore = create_test_chore(&db, product.id.clone(), "Already done");
    db.update_work_item(
        &done_chore.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let redispatched = db.reconcile_active_dispatch(|_| true).unwrap();
    assert!(redispatched.is_empty());
}

/// `boss chore create --no-autostart` flips the
/// `CreateChoreInput::autostart` flag off. A chore created that way
/// is allowed to sit in `todo` without the engine spinning up a
/// `ready` execution. Once a human (or `bossctl work start`) flips
/// it to `active`, reconcile resumes normal behaviour and creates
/// the execution.
#[test]
fn reconcile_skips_no_autostart_chore_until_status_changes() {
    let path = temp_db_path("no-autostart");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Parked");
    assert!(!chore.autostart, "create_chore must persist autostart=false");

    // First reconcile right after create — must not create a
    // ready execution for the parked chore.
    let result = db.reconcile_product_executions(&product.id).unwrap();
    assert!(
        result.created.is_empty(),
        "no-autostart chore should not get a reconciled execution while it is in todo, got {:?}",
        result.created,
    );
    assert!(db.list_executions(Some(&chore.id)).unwrap().is_empty());

    // A second chore created normally MUST still be picked up by
    // reconcile (the no-autostart chore must not poison shared
    // reconcile state).
    let live = create_test_chore(&db, product.id.clone(), "Live");
    let result = db.reconcile_product_executions(&product.id).unwrap();
    assert_eq!(result.created.len(), 1);
    assert_eq!(result.created[0].work_item_id, live.id);

    // Drag-to-Doing path: status flips to `active`, reconcile
    // resumes and creates the ready execution for the parked chore.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let result = db.reconcile_product_executions(&product.id).unwrap();
    assert_eq!(result.created.len(), 1);
    assert_eq!(result.created[0].work_item_id, chore.id);
}

/// Regression: a chore that has been manually moved directly to
/// `in_review` (without going through `active`) must NOT receive a
/// `ready` execution from `reconcile_product_executions`.
///
/// Before the fix, `task_accepts_execution` only blocked `done` and
/// `todo+autostart=false`; an `in_review` chore passed the gate and
/// `reconcile_work_item_execution` created a `ready` row for it, which
/// the dispatcher immediately turned into a worker launch.
#[test]
fn reconcile_skips_in_review_chore() {
    let path = temp_db_path("in-review-no-dispatch");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Already in review");

    // Simulate `boss task update --status in-review`:
    // the chore moves directly from `todo` to `in_review` without
    // going through `active` (e.g. the PR was opened manually).
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let updated = db.get_work_item(&chore.id).unwrap();
    let updated_task = match updated {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        _ => panic!("expected chore"),
    };
    assert_eq!(updated_task.status, TaskStatus::InReview);

    // reconcile_product_executions must NOT create an execution.
    let result = db.reconcile_product_executions(&product.id).unwrap();
    assert!(
        result.created.is_empty(),
        "in_review chore must not get a ready execution from reconcile, got {:?}",
        result.created,
    );
    assert!(
        db.list_executions(Some(&chore.id)).unwrap().is_empty(),
        "no execution must exist for in_review chore after reconcile",
    );
}

/// Regression: the specific bug sequence that triggered the incident:
/// create `--no-autostart`, bind a PR, move directly to `in_review`,
/// then call `reconcile_product_executions`. No execution must be
/// created.
#[test]
fn no_autostart_direct_to_in_review_suppresses_dispatch() {
    let path = temp_db_path("no-autostart-in-review");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    // Step 1: create with --no-autostart (autostart=false)
    let chore = create_test_chore_manual(&db, product.id.clone(), "Design doc without an execution");
    assert!(!chore.autostart);

    // Reconcile right after create — no execution (autostart=false + todo).
    let r = db.reconcile_product_executions(&product.id).unwrap();
    assert!(r.created.is_empty(), "step 1: no execution for no-autostart todo chore");

    // Step 2: bind a PR (simulates `boss task bind-pr`). The PR patch
    // goes through UpdateWorkItem; the reconcile that follows must still
    // be a no-op because the task is still in `todo` with autostart=false.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            pr_url: Some("https://github.com/spinyfin/mono/pull/821".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let r = db.reconcile_product_executions(&product.id).unwrap();
    assert!(r.created.is_empty(), "step 2: still no execution after bind-pr");

    // Step 3: manually move to in_review (simulates
    // `boss task update --status in-review`). This is the exact
    // trigger that fired a spurious dispatch before the fix.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let r = db.reconcile_product_executions(&product.id).unwrap();
    assert!(
        r.created.is_empty(),
        "step 3: in_review chore must not get an execution after reconcile, got {:?}",
        r.created,
    );
    assert!(
        db.list_executions(Some(&chore.id)).unwrap().is_empty(),
        "no execution row must exist at all for design-doc chore",
    );
}

/// `cancel_running_execution_and_demote_task`: verify that a `running`
/// execution is set to `cancelled` and the owning `active` task is
/// moved back to `todo`. Calling it a second time is a no-op.
#[test]
fn cancel_running_execution_demotes_active_task() {
    let path = temp_db_path("cancel-exec-demote");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Running chore");
    // Manually place the chore in `active` with a `running` execution,
    // simulating what `start_execution_run` does.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();

    // First call: should cancel execution + demote task.
    let (cancelled, demoted) = db.cancel_running_execution_and_demote_task(&exec.id).unwrap();
    assert!(cancelled, "execution must be marked cancelled");
    assert!(demoted, "task must be demoted from active to todo");

    let updated_exec = db.get_execution(&exec.id).unwrap();
    assert_eq!(updated_exec.status, ExecutionStatus::Cancelled);
    let updated_task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        _ => panic!("expected chore"),
    };
    assert_eq!(updated_task.status, TaskStatus::Todo);

    // Second call: both ops must be no-ops (idempotent).
    let (cancelled2, demoted2) = db.cancel_running_execution_and_demote_task(&exec.id).unwrap();
    assert!(!cancelled2, "second call: execution already terminal");
    assert!(!demoted2, "second call: task already out of active");
}

/// Defect 4 (regression test): stopping a SUPERSEDED execution must be a
/// no-op for the row's status. After a false-positive stale-reconcile
/// cancel the row is redispatched to a new execution; stopping the OLD
/// execution (e.g. operator cleanup of the already-cancelled worker) must
/// NOT drag the row back to `todo` — that would strand the live
/// replacement's eventual Stop (pr_url never bound, card at risk of a
/// third dispatch). The row's lifecycle is keyed to its CURRENT (latest)
/// execution; only stopping that one demotes the row.
#[test]
fn stopping_superseded_execution_does_not_demote_row() {
    let path = temp_db_path("cancel-superseded-exec");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Redispatched chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    // The original (superseded) execution and its live replacement (the
    // redispatch). The replacement, created second, is the row's current
    // execution.
    let exec_old = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let exec_new = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    assert_eq!(
        db.latest_execution_for_work_item(&chore.id).unwrap().unwrap().id,
        exec_new.id,
        "the redispatch must be the row's current execution",
    );

    // Stop the SUPERSEDED execution: it cancels, but the row must stay
    // `active` for the live replacement.
    let (cancelled, demoted) = db.cancel_running_execution_and_demote_task(&exec_old.id).unwrap();
    assert!(cancelled, "the superseded execution is non-terminal, so it cancels");
    assert!(!demoted, "stopping a superseded execution must NOT demote the row");
    assert_eq!(
        db.get_execution(&exec_old.id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    let task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        _ => panic!("expected chore"),
    };
    assert_eq!(
        task.status,
        TaskStatus::Active,
        "row must remain active so the live replacement's Stop can still reconcile",
    );
    assert_eq!(
        db.get_execution(&exec_new.id).unwrap().status,
        ExecutionStatus::Running,
        "the live replacement execution must be untouched",
    );

    // Control: stopping the CURRENT execution DOES demote — the guard is
    // correctly keyed to the row's current execution, not a blanket skip.
    let (cancelled2, demoted2) = db.cancel_running_execution_and_demote_task(&exec_new.id).unwrap();
    assert!(cancelled2, "the current execution cancels");
    assert!(demoted2, "stopping the current execution still demotes the row");
    let task2 = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        _ => panic!("expected chore"),
    };
    assert_eq!(task2.status, TaskStatus::Todo);
}

/// Steady-state on-free rescan: an `active` chore whose only
/// execution is terminal (worker died, cube lease errored, …)
/// gets a fresh `ready` row so the next `kick()` can land it on
/// the freed worker. This is the path the create-time dispatcher
/// alone can't reach — it only runs at chore creation, not on
/// release.
#[test]
fn rescan_redispatches_active_chore_with_terminal_execution() {
    let path = temp_db_path("rescan-terminal");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Stuck chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Failed)
            .build(),
    )
    .unwrap();

    let redispatched = db.rescan_active_dispatch().unwrap();
    assert_eq!(redispatched, vec![chore.id.clone()]);

    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(executions.len(), 2);
    assert_eq!(executions.last().unwrap().status, ExecutionStatus::Ready);
}

/// Same shape as the previous test, but the chore has no
/// execution at all — the create-time dispatcher never inserted
/// one, e.g. because a kanban drag set the status without going
/// through `request_execution`. Rescan must still produce a
/// `ready` row.
#[test]
fn rescan_redispatches_active_chore_with_no_execution() {
    let path = temp_db_path("rescan-no-exec");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Pristine chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let redispatched = db.rescan_active_dispatch().unwrap();
    assert_eq!(redispatched, vec![chore.id.clone()]);
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0].status, ExecutionStatus::Ready);
}

/// Rescan must NOT touch a chore whose latest execution is still
/// non-terminal — that's an in-flight or already-queued worker.
/// Re-dispatching would create a duplicate row that the scheduler
/// would race against.
#[test]
fn rescan_skips_active_chore_with_live_execution() {
    let path = temp_db_path("rescan-live");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Live chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    create_ready_chore_execution(&db, chore.id.clone());

    let redispatched = db.rescan_active_dispatch().unwrap();
    assert!(
        redispatched.is_empty(),
        "non-terminal execution should be left alone, got {redispatched:?}",
    );
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(executions.len(), 1, "no duplicate ready row should be inserted");
}

/// `autostart=false` items live in `active` deliberately: the
/// human moved them there but explicitly opted out of the
/// auto-dispatcher. The on-free rescan must respect that flag —
/// `create_project` auto-spawns a `kind = 'design'` task at
/// `ordinal = 0`, and reconcile dispatches it as a
/// `project_design` execution. This is the join point that makes
/// the project's design phase show up on the kanban as a
/// regular task card.
#[test]
fn create_project_spawns_design_task_dispatched_as_project_design() {
    let path = temp_db_path("project-spawns-design");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();

    let product = create_test_product(&db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Engine dispatch instrumentation".to_owned(),
            description: None,
            goal: Some("expose every dispatch event".to_owned()),
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();

    // The project comes with a `kind = 'design'` task already
    // attached, named "Design <project name>" and parked at `ordinal = 0` so it
    // sorts first in the project's chain.
    let tasks = db.list_tasks(&product.id, Some(&project.id), None, false).unwrap();
    let design = tasks
        .iter()
        .find(|t| t.kind == TaskKind::Design)
        .expect("project should have an auto-created design task");
    assert_eq!(design.name, "Design Engine dispatch instrumentation");
    assert_eq!(design.status, TaskStatus::Todo);
    assert_eq!(design.ordinal, Some(0));
    assert_eq!(design.project_id.as_deref(), Some(project.id.as_str()));

    // Reconcile lights up the design task as a `project_design`
    // execution — same machinery as chore/task dispatch, just a
    // different kind on the work_executions row.
    db.reconcile_product_executions(&product.id).unwrap();
    let executions = db.list_executions(Some(&design.id)).unwrap();
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0].kind, ExecutionKind::ProjectDesign);
    assert_eq!(executions[0].status, ExecutionStatus::Ready);

    // The matching task runtime is in the work tree — that's
    // what the kanban joins to render the activity dot. No
    // separate "project runtime" needed.
    let tree = db.get_work_tree(&product.id).unwrap();
    let runtime = tree
        .task_runtimes
        .iter()
        .find(|r| r.work_item_id == design.id)
        .expect("design task runtime missing from work tree");
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Ready));

    let _ = std::fs::remove_file(path);
}

/// `--no-autostart` on project create plumbs through to the
/// design task's autostart flag — so the design lives in `todo`
/// without spawning a worker until something explicitly schedules
/// it. Mirrors the chore/task autostart story exactly.
#[test]
fn create_project_no_autostart_parks_design_task() {
    let path = temp_db_path("project-no-autostart-design");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();

    let product = create_test_product(&db);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Parked".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();

    let tasks = db.list_tasks(&product.id, Some(&project.id), None, false).unwrap();
    let design = tasks
        .iter()
        .find(|t| t.kind == TaskKind::Design)
        .expect("project should have an auto-created design task");
    assert!(!design.autostart);

    // Reconcile must NOT create an execution for the parked
    // design task — the autostart gate keeps the dispatcher out.
    db.reconcile_product_executions(&product.id).unwrap();
    let executions = db.list_executions(Some(&design.id)).unwrap();
    assert!(
        executions.is_empty(),
        "no_autostart design task must NOT spawn an execution, found: {executions:?}",
    );

    let _ = std::fs::remove_file(path);
}

/// `--no-design-task` creates the project with zero child tasks —
/// the seed task is not inserted at all. Reconcile should find
/// nothing to dispatch.
#[test]
fn create_project_no_design_task_creates_project_alone() {
    let path = temp_db_path("project-no-design-task");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();

    let product = create_test_product_with_repo(&db, "Boss", None);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Incident 001 postmortem".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();

    let tasks = db.list_tasks(&product.id, Some(&project.id), None, false).unwrap();
    assert!(
        tasks.is_empty(),
        "no_design_task project must have zero child tasks, found: {tasks:?}",
    );

    db.reconcile_product_executions(&product.id).unwrap();
    let executions = db.list_executions(Some(&project.id)).unwrap();
    assert!(
        executions.is_empty(),
        "no_design_task project must spawn no executions, found: {executions:?}",
    );

    let _ = std::fs::remove_file(path);
}

/// otherwise a chore that died once would loop on every worker
/// release.
#[test]
fn rescan_skips_no_autostart_active_chore() {
    let path = temp_db_path("rescan-no-autostart");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Parked");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Failed)
            .build(),
    )
    .unwrap();

    let redispatched = db.rescan_active_dispatch().unwrap();
    assert!(
        redispatched.is_empty(),
        "autostart=false items must stay parked, got {redispatched:?}",
    );
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(executions.len(), 1, "no fresh ready row for autostart=false");
    assert_eq!(executions[0].status, ExecutionStatus::Failed);
}

/// `start_execution_run` clears `autostart` to `0` in the same
/// transaction that advances `tasks.status` to `'active'`. After
/// that single-shot consumption the reconciler must not re-dispatch
/// the task if it is reset to `todo` (the Done→Backlog gesture).
#[test]
fn start_execution_run_clears_autostart() {
    let path = temp_db_path("start-run-clears-autostart");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Autostart chore");
    assert!(chore.autostart, "newly created chore should have autostart=true");

    // Place a ready execution so start_execution_run can run.
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    db.start_execution_run(
        &execution.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => {
            assert_eq!(t.status, TaskStatus::Active);
            assert!(!t.autostart, "autostart must be cleared after first Doing transition");
        }
        other => panic!("expected chore/task, got {other:?}"),
    }

    // Simulate Done→Backlog: move back to todo. With autostart
    // consumed, reconcile_product_executions must NOT create a
    // new ready execution (task_accepts_execution returns false
    // when autostart=false and status='todo').
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("todo".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let executions_before = db.list_executions(Some(&chore.id)).unwrap();
    db.reconcile_product_executions(&product.id).unwrap();
    let executions_after = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(
        executions_before.len(),
        executions_after.len(),
        "reset-to-todo task with consumed autostart must not be re-dispatched by reconcile",
    );
}

// ── stale-lease reclaim for UI-crash resume (issue #962) ──────────

/// Helper: create a product + chore and a single ready execution under
/// it, returning the execution id. Mirrors the in-flight setup the
/// other t02 reconcile tests use.
fn make_chore_execution_962(db: &WorkDb, label: &str) -> String {
    let product = create_test_product_named(db, &format!("Prod-{label}"));
    let chore = create_test_chore_manual(db, product.id.clone(), format!("Chore-{label}"));
    request_manual_execution(db, chore.id.clone()).id
}

/// The mono-agent-003 scenario: a worker started a run, the app
/// crashed, and the startup reaper marked the execution `orphaned`
/// while preserving its lease columns. Cube still reports the
/// workspace `leased` to that dead lease. The reclaim helper must
/// surface that lease id so the dispatcher can force-release it before
/// the resume re-leases the same workspace.
#[test]
fn stale_lease_reclaim_returns_lease_of_orphaned_owner() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reclaim-orphaned")).unwrap();
    let exec_id = make_chore_execution_962(&db, "reclaim-orphaned");
    db.start_execution_run(&exec_id, "agent-1", "repo-1", "lease-dead", "ws-1", "/ws/ws-1")
        .unwrap();
    db.mark_execution_orphaned(&exec_id, "ui crash").unwrap();

    let reclaim = db.stale_lease_to_reclaim_for_workspace("ws-1", "lease-dead").unwrap();
    assert_eq!(
        reclaim.as_deref(),
        Some("lease-dead"),
        "orphaned owner's lease should be reclaimable"
    );
}

/// Safety: never reclaim a lease while a live (`running`) execution
/// still claims the workspace — that lease is genuinely in use.
#[test]
fn stale_lease_reclaim_skips_when_live_execution_claims_workspace() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reclaim-live")).unwrap();
    let exec_id = make_chore_execution_962(&db, "reclaim-live");
    db.start_execution_run(&exec_id, "agent-1", "repo-1", "lease-live", "ws-1", "/ws/ws-1")
        .unwrap();
    // Execution is still `running` — its lease must not be reclaimed.
    let reclaim = db.stale_lease_to_reclaim_for_workspace("ws-1", "lease-live").unwrap();
    assert_eq!(reclaim, None, "a live execution's lease must never be reclaimed");
}

/// Safety: never reclaim when cube's current lease id does not match
/// the lease the engine recorded for the terminal execution — the slot
/// has since been taken by an unrelated lease the engine doesn't own.
#[test]
fn stale_lease_reclaim_skips_when_lease_id_does_not_match() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reclaim-mismatch")).unwrap();
    let exec_id = make_chore_execution_962(&db, "reclaim-mismatch");
    db.start_execution_run(&exec_id, "agent-1", "repo-1", "lease-old", "ws-1", "/ws/ws-1")
        .unwrap();
    db.mark_execution_orphaned(&exec_id, "ui crash").unwrap();

    // Cube now reports a *different* lease holding the workspace.
    let reclaim = db.stale_lease_to_reclaim_for_workspace("ws-1", "lease-new").unwrap();
    assert_eq!(
        reclaim, None,
        "only the dead execution's own recorded lease is eligible for reclaim"
    );
}

/// A workspace the engine has no terminal record for must not be
/// reclaimed (defensive default — never force-release an unknown lease).
#[test]
fn stale_lease_reclaim_skips_unknown_workspace() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reclaim-unknown")).unwrap();
    let reclaim = db
        .stale_lease_to_reclaim_for_workspace("ws-nonexistent", "lease-x")
        .unwrap();
    assert_eq!(reclaim, None);
}

/// Fix (c) regression: `cancel_running_execution_and_demote_task` must NOT
/// reset the work item status to `todo` when another live execution is still
/// attached. This covers the double-dispatch scenario where exec_A was
/// dispatched on a gated row, the gate later cleared and spawned exec_B, and
/// then a human stops exec_A — the kanban card must stay in `active` (owned
/// by exec_B) rather than regressing to `todo`.
#[test]
fn cancel_exec_with_other_live_exec_does_not_demote_task() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("cancel-no-demote-with-live")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Double-dispatched chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    // exec_a: the earlier (gated-race) execution being stopped.
    let exec_a = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    // exec_b: the gate-clear execution that is still live.
    let _exec_b = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();

    let (cancelled, demoted) = db.cancel_running_execution_and_demote_task(&exec_a.id).unwrap();
    assert!(cancelled, "exec_a must be cancelled");
    assert!(!demoted, "task must NOT be demoted — exec_b is still live");

    let task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        _ => panic!("expected chore"),
    };
    assert_eq!(
        task.status,
        TaskStatus::Active,
        "work item must stay active while exec_b is live"
    );
}
