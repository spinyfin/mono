use super::*;

fn spawned_run() -> (WorkDb, WorkExecution, WorkRun) {
    let db = WorkDb::open(temp_db_path("worker-lifetime")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Implement change");
    let ready = create_ready_chore_execution(&db, chore.id);
    let (execution, run) = db
        .start_execution_run(
            &ready.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            "/tmp/worker-lifetime",
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET started_at = ?2, created_at = ?2 WHERE id = ?1",
            params![run.id, (now_string().parse::<i64>().unwrap() - 480).to_string()],
        )
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Running)
            .run_status("active")
            .build(),
    )
    .unwrap();
    let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(run.status, "active");
    assert!(run.finished_at.is_none());
    assert!(run.result_summary.is_none());
    assert_eq!(
        db.active_run_ids_for_execution(&execution.id).unwrap().as_slice(),
        std::slice::from_ref(&run.id)
    );
    assert_eq!(db.active_runs_per_host().unwrap().get("local"), Some(&1));
    assert!(db.prompt_acceptance_recorded(&execution.id).unwrap());
    (db, execution, run)
}

fn assert_closed(db: &WorkDb, execution: &WorkExecution, original: &WorkRun, status: &str) {
    let run = db.list_runs(&execution.id).unwrap().pop().unwrap();
    let execution = db.get_execution(&execution.id).unwrap();
    assert_eq!(run.id, original.id);
    assert_eq!(run.started_at, original.started_at);
    assert_eq!(run.status, status);
    assert_eq!(run.finished_at, execution.finished_at);
    let elapsed = run.finished_at.as_ref().unwrap().parse::<i64>().unwrap()
        - run.started_at.as_ref().unwrap().parse::<i64>().unwrap();
    assert!(elapsed >= 480, "worker lifetime was truncated: {elapsed}");
    assert!(db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
    assert!(db.active_runs_per_host().unwrap().is_empty());
}

#[test]
fn pane_run_closes_at_pr_delivery_and_duplicate_completion_preserves_it() {
    let (db, execution, run) = spawned_run();
    let finish = || {
        db.record_worker_pr_completion(
            &execution.id,
            "https://github.com/acme/widget/pull/9",
            Some("head"),
            Some("Delivered change"),
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
    };
    assert!(finish().is_some());
    assert_closed(&db, &execution, &run, "completed");
    let closed = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(closed.result_summary.as_deref(), Some("Delivered change"));
    assert!(finish().is_none());
    assert_eq!(
        db.list_runs(&execution.id).unwrap().pop().unwrap().finished_at,
        closed.finished_at
    );
}

#[test]
fn pane_run_closes_at_no_op_completion() {
    let (db, execution, run) = spawned_run();
    db.record_worker_no_op_completion(&execution.id, "Already implemented", None)
        .unwrap();
    assert_closed(&db, &execution, &run, "completed");
}

#[test]
fn pane_run_closes_at_stop_finalization() {
    let (db, execution, run) = spawned_run();
    db.complete_pane_parked_execution(&execution.id, "completed", Some("Answer recorded"))
        .unwrap();
    assert_closed(&db, &execution, &run, "completed");
}

#[test]
fn pane_run_closes_at_worker_failure() {
    let (db, execution, run) = spawned_run();
    db.record_worker_failure(&execution.id, "Worker failed").unwrap();
    assert_closed(&db, &execution, &run, "failed");
}

#[test]
fn pane_run_closes_at_driver_failure() {
    let (db, execution, run) = spawned_run();
    db.fail_pane_parked_execution(&execution.id, "Driver exited").unwrap();
    assert_closed(&db, &execution, &run, "failed");
}

#[test]
fn pane_run_closes_at_cancel() {
    let (db, execution, run) = spawned_run();
    db.cancel_execution(&execution.id).unwrap();
    assert_closed(&db, &execution, &run, "cancelled");
}

#[test]
fn pane_run_closes_as_orphaned_and_retry_retains_both_history_runs() {
    let (db, execution, run) = spawned_run();
    db.mark_execution_orphaned(&execution.id, "Worker vanished").unwrap();
    assert_closed(&db, &execution, &run, "orphaned");
    let closed = db.list_runs(&execution.id).unwrap().pop().unwrap();
    assert_eq!(closed.result_summary.as_deref(), Some("Worker vanished"));
    let retry = create_ready_chore_execution(&db, execution.work_item_id.clone());
    let (_, retry_run) = db
        .start_execution_run(&retry.id, "worker-2", "repo", "lease2", "ws2", "/tmp/ws2")
        .unwrap();
    db.complete_pane_parked_execution(&retry.id, "completed", Some("Delivered retry"))
        .unwrap();
    let snapshot = db.work_item_history_snapshot(&execution.work_item_id).unwrap();
    assert_eq!(
        snapshot.runs.iter().map(|r| r.id.as_str()).collect::<HashSet<_>>(),
        HashSet::from([run.id.as_str(), retry_run.id.as_str()])
    );
    assert!(
        snapshot
            .runs
            .iter()
            .all(|r| r.started_at.is_some() && r.finished_at.is_some())
    );
}

#[test]
fn spawn_return_preserves_awaiting_input_signal() {
    let (db, execution, run) = spawned_run();
    db.set_execution_awaiting_human(&execution.id, true).unwrap();
    let (updated, open, _) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Running)
                .run_status("active")
                .build(),
        )
        .unwrap();
    assert_eq!(updated.status, ExecutionStatus::WaitingHuman);
    assert!(open.finished_at.is_none());
}

#[test]
fn pane_run_closes_at_stale_reap() {
    let (db, execution, run) = spawned_run();
    let now = now_string().parse::<i64>().unwrap();
    db.mark_execution_orphaned_with_stale_reap(
        &execution.id,
        "idle worker reaped",
        StaleReapGuardrailInput::builder()
            .reap_path(StaleReapPath::TmuxAutoReap)
            .occurred_at(now)
            .observed_at(now)
            .threshold_secs(7200)
            .build(),
    )
    .unwrap();
    assert_closed(&db, &execution, &run, "orphaned");
}

#[test]
fn history_snapshot_projects_stale_reap_and_semantic_progress() {
    let (db, execution, run) = spawned_run();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET semantic_progress_at = ?2 WHERE id = ?1",
            params![run.id, "1790001234"],
        )
        .unwrap();
    let now = now_string().parse::<i64>().unwrap();
    db.mark_execution_orphaned_with_stale_reap(
        &execution.id,
        "idle worker reaped",
        StaleReapGuardrailInput::builder()
            .reap_path(StaleReapPath::TmuxAutoReap)
            .occurred_at(now)
            .observed_at(now)
            .threshold_secs(7200)
            .last_progress_at("1790001234")
            .build(),
    )
    .unwrap();
    let snapshot = db.work_item_history_snapshot(&execution.work_item_id).unwrap();
    let exec = snapshot.executions.iter().find(|row| row.id == execution.id).unwrap();
    assert_eq!(exec.stale_reap_threshold_secs, Some(7200));
    assert_eq!(exec.stale_reap_path.as_deref(), Some("tmux_auto_reap"));
    assert_eq!(exec.stale_reap_last_progress_at.as_deref(), Some("1790001234"));
    let projected = snapshot.runs.iter().find(|row| row.id == run.id).unwrap();
    assert_eq!(projected.semantic_progress_at.as_deref(), Some("1790001234"));
}

#[test]
fn confirmed_live_retry_clears_spawn_failure_attention() {
    let (db, execution, run) = spawned_run();
    let attention = db
        .create_attention_item(CreateAttentionItemInput {
            execution_id: None,
            work_item_id: Some(execution.work_item_id.clone()),
            kind: "pane_spawn_failed".into(),
            status: None,
            title: "Previous launch failed".into(),
            body_markdown: "Could not spawn worker".into(),
            resolved_at: None,
        })
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET started_at = ?2, prompt_confirmed = NULL WHERE id = ?1",
            params![run.id, now_string()],
        )
        .unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    assert!(
        db.list_attention_items_for_work_item(&execution.work_item_id)
            .unwrap()
            .iter()
            .any(|a| a.id == attention.id && a.resolved_at.is_none())
    );
    db.finish_prompt_confirmation(&execution.id).unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    assert!(
        !db.list_attention_items_for_work_item(&execution.work_item_id)
            .unwrap()
            .iter()
            .any(|a| a.id == attention.id && a.resolved_at.is_none())
    );
    assert!(
        db.list_runs(&execution.id)
            .unwrap()
            .pop()
            .unwrap()
            .finished_at
            .is_none()
    );
}

#[test]
fn refreshing_attention_for_execution_persists_execution_id_in_history_snapshot() {
    let (db, execution, _run) = spawned_run();
    db.upsert_refreshing_work_item_attention_for_execution(
        &execution.work_item_id,
        &execution.id,
        "hung_worker",
        "Worker hung; inspect or restart",
        "initial body",
    )
    .unwrap();
    // Refresh without overwriting execution_id.
    db.upsert_refreshing_work_item_attention(
        &execution.work_item_id,
        "hung_worker",
        "Worker hung; inspect or restart",
        "refreshed body",
    )
    .unwrap();
    db.resolve_work_item_attention_kind(&execution.work_item_id, "hung_worker")
        .unwrap();

    let snapshot = db.work_item_history_snapshot(&execution.work_item_id).unwrap();
    let item = snapshot
        .attention_items
        .iter()
        .find(|i| i.kind == "hung_worker")
        .expect("hung_worker attention must appear in snapshot");
    assert_eq!(item.execution_id.as_deref(), Some(execution.id.as_str()));
    assert_eq!(item.status, "resolved");
}

#[test]
fn refreshing_attention_for_second_execution_preserves_first_source_execution_id() {
    let (db, first_exec, _run) = spawned_run();
    let second_exec = create_ready_chore_execution(&db, first_exec.work_item_id.clone());

    db.upsert_refreshing_work_item_attention_for_execution(
        &first_exec.work_item_id,
        &first_exec.id,
        "hung_worker",
        "Worker hung; inspect or restart",
        "first body",
    )
    .unwrap();
    db.upsert_refreshing_work_item_attention_for_execution(
        &first_exec.work_item_id,
        &second_exec.id,
        "hung_worker",
        "Worker hung again; inspect or restart",
        "second body",
    )
    .unwrap();

    let snapshot = db.work_item_history_snapshot(&first_exec.work_item_id).unwrap();
    let item = snapshot
        .attention_items
        .iter()
        .find(|i| i.kind == "hung_worker")
        .expect("hung_worker attention must appear in snapshot");
    assert_eq!(
        item.execution_id.as_deref(),
        Some(first_exec.id.as_str()),
        "re-raising an open attention item must not reassign its original raised event to a later attempt"
    );
}
