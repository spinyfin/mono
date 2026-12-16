use super::*;

/// FIFO ordering: the active chore that was moved to `active`
/// first should be the first one redispatched. Later kanban
/// drags wait their turn.
#[test]
fn rescan_orders_candidates_by_updated_at_ascending() {
    let (_dir, path) = disk_db_path("rescan-fifo");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let mut chore_ids = Vec::new();
    for index in 0..3 {
        let chore = create_test_chore(&db, product.id.clone(), format!("Chore {index}"));
        chore_ids.push(chore.id);
    }

    // Drive `updated_at` to a known order: chore[0] dragged first,
    // chore[1] second, chore[2] last. The `updated_at` column has
    // second-level resolution, so write distinct stamps directly
    // to make the FIFO ordering deterministic without sleeping.
    for (index, chore_id) in chore_ids.iter().enumerate() {
        db.update_work_item(
            chore_id,
            WorkItemPatch {
                status: Some("active".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        // Stamp updated_at to force the ordering. Earlier index =
        // earlier stamp = should rescan first.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![format!("2026-01-0{}T00:00:00Z", index + 1), chore_id],
        )
        .unwrap();
    }

    let redispatched = db.rescan_active_dispatch().unwrap();
    assert_eq!(
        redispatched, chore_ids,
        "rescan must redispatch in updated_at ASC order",
    );
}

/// Gated items (an unmet `blocks` prereq) must be silently
/// skipped — bailing the transaction would drop redispatches
/// for every later candidate too.
#[test]
fn rescan_skips_gated_active_chore_silently() {
    let (_dir, path) = disk_db_path("rescan-gated");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let prereq = create_test_chore(&db, product.id.clone(), "Prereq");
    let dependent = create_test_chore(&db, product.id.clone(), "Dependent");
    // Add the blocks edge BEFORE flipping dependent to active so
    // its kanban transition lands on the gated path. We then set
    // status='active' directly via SQL to mimic state observed in
    // the bug — a row stuck in active without a healthy execution.
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active' WHERE id = ?1",
        rusqlite::params![dependent.id],
    )
    .unwrap();
    drop(conn);

    let redispatched = db.rescan_active_dispatch().unwrap();
    assert!(
        !redispatched.contains(&dependent.id),
        "gated dependent must not be redispatched, got {redispatched:?}",
    );
    // The dependent has no fresh ready row — its only execution
    // (if any) is the gated one, and rescan didn't insert another.
    let dependent_execs = db.list_executions(Some(&dependent.id)).unwrap();
    assert!(
        dependent_execs.iter().all(|exec| exec.status != ExecutionStatus::Ready),
        "no ready exec should be created for the gated dependent, got {dependent_execs:?}",
    );
}

#[test]
fn records_failed_execution_start_attempt() {
    let path = temp_db_path("fail-run");
    let db = WorkDb::open(path.clone()).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(&db, chore.id.clone());

    let (execution, run) = db
        .fail_execution_start(&execution.id, "worker-1", Some("mono"), "cube workspace lease failed")
        .unwrap();
    assert_eq!(execution.status, ExecutionStatus::Failed);
    assert_eq!(execution.cube_repo_id.as_deref(), Some("mono"));
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.workspace_path.is_none());
    assert!(execution.started_at.is_none());
    assert!(execution.finished_at.is_some());
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_text.as_deref(), Some("cube workspace lease failed"));
    assert!(run.finished_at.is_some());

    let _ = std::fs::remove_file(path);
}

#[test]
fn finishes_active_run_into_waiting_human_with_attention() {
    let path = temp_db_path("finish-run-waiting");
    let db = WorkDb::open(path.clone()).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(&db, chore.id.clone());

    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();

    let (execution, run, attention) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .result_summary("Implemented the first pass.")
                .attention(CreateAttentionItemInput {
                    execution_id: Some(execution.id.clone()),
                    work_item_id: None,
                    kind: "worker_escalation".to_owned(),
                    status: None,
                    title: "Review implementation output for Cleanup".to_owned(),
                    body_markdown: "Review requested.".to_owned(),
                    resolved_at: None,
                })
                .build(),
        )
        .unwrap();

    assert_eq!(execution.status, ExecutionStatus::WaitingHuman);
    assert_eq!(execution.cube_lease_id.as_deref(), Some("lease-1"));
    assert_eq!(execution.workspace_path.as_deref(), Some("/tmp/mono-agent-001"));
    assert!(execution.finished_at.is_none());
    assert_eq!(run.status, "completed");
    assert_eq!(run.result_summary.as_deref(), Some("Implemented the first pass."));
    assert!(run.error_text.is_none());
    assert!(run.finished_at.is_some());
    let attention = attention.expect("attention item should be created");
    assert_eq!(attention.kind, "worker_escalation");
    assert_eq!(db.list_attention_items(&execution.id).unwrap().len(), 1);

    let _ = std::fs::remove_file(path);
}

#[test]
fn finishes_active_run_as_failed_and_clears_workspace_when_requested() {
    let path = temp_db_path("finish-run-failed");
    let db = WorkDb::open(path.clone()).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(&db, chore.id.clone());

    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();

    let (execution, run, attention) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .error_text("agent run failed")
                .clear_workspace_lease(true)
                .build(),
        )
        .unwrap();

    assert_eq!(execution.status, ExecutionStatus::Failed);
    assert_eq!(execution.cube_repo_id.as_deref(), Some("mono"));
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.workspace_path.is_none());
    assert!(execution.finished_at.is_some());
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_text.as_deref(), Some("agent run failed"));
    assert!(attention.is_none());

    let _ = std::fs::remove_file(path);
}

#[test]
fn finish_execution_run_records_worker_failure_basis_and_parks_the_task() {
    let path = temp_db_path("finish-run-dialog-basis");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();

    let (execution, _run, attention) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .error_text("BlockingDialogOnScreen: pane input refused")
                .record_last_error(true)
                .increment_pre_start_failure_count(true)
                .worker_failure_basis(WorkerFailureBasis::BlockingDialogOnScreen)
                .attention(CreateAttentionItemInput {
                    execution_id: Some(execution.id.clone()),
                    work_item_id: None,
                    kind: "pane_spawn_failed".to_owned(),
                    status: None,
                    title: "Worker pane failed to spawn".to_owned(),
                    body_markdown: "dialog".to_owned(),
                    resolved_at: None,
                })
                .build(),
        )
        .unwrap();

    assert_eq!(execution.status, ExecutionStatus::Failed);
    assert_eq!(
        execution.last_error.as_deref(),
        Some("BlockingDialogOnScreen: pane input refused")
    );
    assert_eq!(execution.pre_start_failure_count, 1);
    assert_eq!(attention.unwrap().kind, "pane_spawn_failed");
    let item = db.get_work_item(&chore.id).unwrap();
    match &item {
        WorkItem::Chore(task) | WorkItem::Task(task) => {
            assert_eq!(&task.status, &TaskStatus::Blocked);
            assert_eq!(task.blocked_reason.as_deref(), Some("worker_failed"));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let basis: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'blocked_reason'
             ORDER BY id DESC LIMIT 1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(basis, "blocking_dialog_on_screen");

    let _ = std::fs::remove_file(path);
}

#[derive(Clone, Copy, Debug)]
enum WorkerFailureParkCaller {
    FinishExecutionRun,
    RecordWorkerFailure,
}

fn latest_blocked_reason_basis(db: &WorkDb, work_item_id: &str) -> String {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'blocked_reason'
             ORDER BY id DESC LIMIT 1",
            [work_item_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn parked_task(db: &WorkDb, work_item_id: &str) -> Task {
    match db.get_work_item(work_item_id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("expected chore or task, got {other:?}"),
    }
}

fn start_ready_run(db: &WorkDb, work_item_id: &str) -> (WorkExecution, WorkRun) {
    let execution = create_ready_chore_execution(db, work_item_id.to_owned());
    db.start_execution_run(
        &execution.id,
        "worker-1",
        "mono",
        "lease-1",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap()
}

fn apply_worker_failure_park(
    db: &WorkDb,
    caller: WorkerFailureParkCaller,
    execution: &WorkExecution,
    run: &WorkRun,
    detail: &str,
    basis: WorkerFailureBasis,
) {
    match caller {
        WorkerFailureParkCaller::FinishExecutionRun => {
            db.finish_execution_run(
                FinishExecutionRunInput::builder()
                    .execution_id(&execution.id)
                    .run_id(&run.id)
                    .execution_status(ExecutionStatus::Failed)
                    .run_status("failed")
                    .error_text(detail)
                    .worker_failure_basis(basis)
                    .build(),
            )
            .unwrap();
        }
        WorkerFailureParkCaller::RecordWorkerFailure => {
            db.record_worker_failure_with_basis(&execution.id, detail, basis)
                .unwrap();
        }
    }
}

/// Spawn-time (`finish_execution_run`) and runtime (`record_worker_failure`)
/// parking share one helper: both must block an `active`/`todo` item as
/// `worker_failed`, and both must fold a diagnostic into an already-blocked
/// item without replacing its domain reason.
#[test]
fn worker_failure_parking_is_shared_across_callers_and_task_states() {
    let callers = [
        WorkerFailureParkCaller::FinishExecutionRun,
        WorkerFailureParkCaller::RecordWorkerFailure,
    ];
    let basis = WorkerFailureBasis::BlockingDialogOnScreen;
    for caller in callers {
        for status in ["todo", "active"] {
            let path = temp_db_path(&format!("park-{status}-{caller:?}"));
            let db = WorkDb::open(path.clone()).unwrap();
            let product = create_test_product(&db);
            let chore = create_test_chore(&db, product.id.clone(), format!("Park {status}"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = ?2 WHERE id = ?1",
                    rusqlite::params![chore.id, status],
                )
                .unwrap();
            let (execution, run) = start_ready_run(&db, &chore.id);
            apply_worker_failure_park(&db, caller, &execution, &run, "dialog refused", basis);
            let task = parked_task(&db, &chore.id);
            assert_eq!(task.status, TaskStatus::Blocked, "{status:?} via {caller:?}");
            assert_eq!(task.blocked_reason.as_deref(), Some("worker_failed"));
            assert_eq!(task.blocked_detail.as_deref(), Some("dialog refused"));
            assert!(!task.autostart);
            assert_eq!(task.last_status_actor, "engine");
            assert_eq!(latest_blocked_reason_basis(&db, &chore.id), basis.as_str());
            let _ = std::fs::remove_file(path);
        }

        let path = temp_db_path(&format!("park-blocked-{caller:?}"));
        let db = WorkDb::open(path.clone()).unwrap();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Already blocked");
        let (execution, run) = start_ready_run(&db, &chore.id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks
                 SET status = 'blocked', blocked_reason = 'ci_failure', blocked_detail = 'existing'
                 WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
        apply_worker_failure_park(&db, caller, &execution, &run, "dialog refused", basis);
        let task = parked_task(&db, &chore.id);
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(
            task.blocked_reason.as_deref(),
            Some("ci_failure"),
            "already-blocked domain reason must be kept"
        );
        assert_eq!(task.blocked_detail.as_deref(), Some("existing\n\ndialog refused"));
        let _ = std::fs::remove_file(path);
    }
}

/// The bug `complete_pane_parked_execution` closes: a pane-spawn confirmation
/// (`finish_execution_run` with `WaitingHuman`) already closes the run row
/// (`finished_at` stamped) the instant the pane comes up, well before the
/// worker's real Stop hook fires. A Stop-driven finalizer that only closes
/// still-`active` runs (`active_run_ids_for_execution`) finds nothing here and
/// is a silent no-op — this is exactly what left automation-triage executions
/// stuck `waiting_human` forever. `complete_pane_parked_execution` must
/// unconditionally drive the execution to `completed` regardless.
#[test]
fn completes_pane_parked_execution_even_when_its_only_run_is_already_closed() {
    let path = temp_db_path("complete-pane-parked-closed-run");
    let db = WorkDb::open(path.clone()).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(&db, chore.id.clone());

    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();
    // Simulate `PaneSpawnRunner`'s spawn-confirm write: the run is closed and
    // the execution parked `waiting_human` immediately, long before Stop.
    let (execution, _run, _attention) = db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
    assert_eq!(execution.status, ExecutionStatus::WaitingHuman);
    assert!(
        db.active_run_ids_for_execution(&execution.id).unwrap().is_empty(),
        "precondition: the spawn-confirm write must have already closed the only run"
    );

    let completed = db
        .complete_pane_parked_execution(&execution.id, "completed", Some("automation triage: produced_task"))
        .unwrap()
        .expect("a live execution must be completed");

    assert_eq!(completed.status, ExecutionStatus::Completed);
    assert_eq!(completed.cube_lease_id.as_deref(), Some("lease-1"));
    assert_eq!(completed.workspace_path.as_deref(), Some("/tmp/mono-agent-001"));
    assert!(completed.finished_at.is_some());

    let _ = std::fs::remove_file(path);
}

/// `complete_pane_parked_execution` is safe to call twice — a hook that fires
/// more than once (or races a concurrent reconciler) must not re-stamp
/// `finished_at` or otherwise disturb an already-terminal row.
#[test]
fn complete_pane_parked_execution_is_idempotent() {
    let path = temp_db_path("complete-pane-parked-idempotent");
    let db = WorkDb::open(path.clone()).unwrap();

    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (execution, _run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();

    let first = db
        .complete_pane_parked_execution(&execution.id, "completed", Some("first"))
        .unwrap()
        .expect("first call completes a live execution");

    let second = db
        .complete_pane_parked_execution(&execution.id, "completed", Some("second"))
        .unwrap();
    assert!(
        second.is_none(),
        "a second call on an already-terminal execution must be a no-op"
    );
    let after = db.get_execution(&execution.id).unwrap();
    assert_eq!(
        after.finished_at, first.finished_at,
        "a repeat call must not re-stamp finished_at"
    );

    let _ = std::fs::remove_file(path);
}

/// Smoke test for the new dependency CRUD path. Adds an edge,
/// re-adds it (idempotent), lists in both directions, then drops
/// it. Cycles and self-loops are rejected at the engine boundary.
#[test]
fn dependency_add_list_and_remove_round_trip() {
    let path = temp_db_path("deps-crud");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");

    let edge = db
        .add_dependency(AddDependencyInput {
            dependent: a.id.clone(),
            prerequisite: b.id.clone(),
            relation: None,
        })
        .unwrap();
    assert_eq!(edge.dependent_id, a.id);
    assert_eq!(edge.prerequisite_id, b.id);
    assert_eq!(edge.relation, "blocks");

    // Idempotent re-add: same edge, no error, no duplicate row.
    let edge2 = db
        .add_dependency(AddDependencyInput {
            dependent: a.id.clone(),
            prerequisite: b.id.clone(),
            relation: Some("blocks".to_owned()),
        })
        .unwrap();
    assert_eq!(edge2, edge);

    // Cycle: B → A would close the loop A → B → A.
    let cycle = db.add_dependency(AddDependencyInput {
        dependent: b.id.clone(),
        prerequisite: a.id.clone(),
        relation: None,
    });
    assert!(cycle.is_err(), "expected cycle rejection");
    assert!(cycle.unwrap_err().to_string().contains("cycle"));

    // Self-loop: rejected at the engine before hitting the schema.
    let self_loop = db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: a.id.clone(),
        relation: None,
    });
    assert!(self_loop.is_err());

    // List in both directions.
    let view = db
        .list_dependencies(ListDependenciesInput {
            work_item: a.id.clone(),
            direction: None,
        })
        .unwrap();
    assert_eq!(view.prerequisites.len(), 1);
    assert_eq!(view.prerequisites[0].prerequisite_id, b.id);
    assert!(view.dependents.is_empty());

    let view_b = db
        .list_dependencies(ListDependenciesInput {
            work_item: b.id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(view_b.prerequisites.is_empty());
    assert_eq!(view_b.dependents.len(), 1);
    assert_eq!(view_b.dependents[0].dependent_id, a.id);

    // Remove returns true; second remove returns false (no error).
    let removed = db
        .remove_dependency(RemoveDependencyInput {
            dependent: a.id.clone(),
            prerequisite: b.id.clone(),
            relation: None,
            reason: None,
        })
        .unwrap();
    assert!(removed);
    let removed_again = db
        .remove_dependency(RemoveDependencyInput {
            dependent: a.id.clone(),
            prerequisite: b.id.clone(),
            relation: None,
            reason: None,
        })
        .unwrap();
    assert!(!removed_again);

    let _ = std::fs::remove_file(path);
}

/// Archiving a revision tombstones its row, but its dependency edges remain
/// valid history. The archive transition must nevertheless make each
/// dependent runnable and promote its parked execution without waiting for
/// the periodic safety-net sweep.
#[test]
fn archiving_revision_prerequisite_cascades_to_waiting_dependent() {
    let db = WorkDb::open(temp_db_path("archived-prereq-cascade")).unwrap();
    let product_id = make_revision_product(&db, "archived-prereq-cascade");
    let root_id = make_chore_root(&db, &product_id, "archived-prereq-cascade");
    let prereq_id = insert_revision_row(&db, &product_id, &root_id);
    let dependent = create_test_chore(&db, product_id, "waiting dependent");

    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq_id.clone(),
        relation: None,
    })
    .unwrap();
    assert_eq!(task_status(&db, &dependent.id), "blocked");

    let waiting = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(dependent.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();

    let archived = db
        .close_moot_revision_task(
            &prereq_id,
            ArchiveProvenance::new(
                ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
                "the revision is no longer needed",
            ),
        )
        .unwrap()
        .expect("the live revision must be archived");
    assert_eq!(archived.status, TaskStatus::Archived);
    assert!(archived.deleted_at.is_some(), "archival must tombstone the revision");

    assert_eq!(task_status(&db, &dependent.id), "todo");
    assert_eq!(
        db.get_execution(&waiting.id).unwrap().status,
        ExecutionStatus::Ready,
        "the cascade must promote the parked execution immediately"
    );
    let edges = db
        .list_dependencies(ListDependenciesInput {
            work_item: dependent.id,
            direction: None,
        })
        .unwrap();
    assert_eq!(edges.prerequisites.len(), 1, "archiving preserves dependency history");
    assert_eq!(edges.prerequisites[0].prerequisite_id, prereq_id);
}

/// Cross-product edges are permitted by default (`cross_product_dependencies`
/// kill switch is default ON), and turning the flag off restores the
/// single-product refusal immediately at runtime without a restart.
#[test]
fn dependency_add_allows_cross_product_edges_and_honors_kill_switch() {
    let path = temp_db_path("deps-cross-product");
    let db = WorkDb::open(path.clone()).unwrap();
    let p1 = create_test_product_with_repo(&db, "Alpha", Some("git@github.com:spinyfin/alpha.git"));
    let p2 = create_test_product_with_repo(&db, "Beta", Some("git@github.com:spinyfin/beta.git"));
    let a = create_test_chore(&db, p1.id.clone(), "Alpha task");
    let b = create_test_chore(&db, p2.id.clone(), "Beta task");

    let edge = db
        .add_dependency(AddDependencyInput {
            dependent: a.id.clone(),
            prerequisite: b.id.clone(),
            relation: None,
        })
        .unwrap();
    assert_eq!(edge.dependent_id, a.id);
    assert_eq!(edge.prerequisite_id, b.id);
    assert_eq!(edge.relation, "blocks");

    // Flipping the runtime kill switch off restores the refusal immediately.
    db.set_cross_product_dependencies(false).unwrap();
    let a2 = create_test_chore(&db, p1.id.clone(), "Alpha task two");
    let err = db
        .add_dependency(AddDependencyInput {
            dependent: a2.id.clone(),
            prerequisite: b.id.clone(),
            relation: None,
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("within a single product"), "unexpected error: {err}");
    assert!(err.contains("cross_product_dependencies"), "unexpected error: {err}");

    // Flipping it back on permits new cross-product edges again without restart.
    db.set_cross_product_dependencies(true).unwrap();
    let edge2 = db
        .add_dependency(AddDependencyInput {
            dependent: a2.id,
            prerequisite: b.id,
            relation: None,
        })
        .unwrap();
    assert_eq!(edge2.relation, "blocks");
    let _ = std::fs::remove_file(path);
}

/// A dependent in product A is held by the dispatch gate while its prerequisite
/// in product B is unfinished, and automatically unblocked with a `ready`
/// execution once the prerequisite reaches `done`.
#[test]
fn cross_product_dependency_holds_dispatch_then_auto_unblocks() {
    let path = temp_db_path("deps-cross-product-hold-release");
    let db = WorkDb::open(path.clone()).unwrap();
    let boss = create_test_product_with_repo(&db, "Boss", Some("git@github.com:spinyfin/mono.git"));
    let nativelink = create_test_product_with_repo(&db, "NativeLink", Some("git@github.com:spinyfin/nativelink.git"));
    let cutover = create_test_chore(&db, boss.id.clone(), "Cut over workers");
    let cache = create_test_chore(&db, nativelink.id.clone(), "Upgrade cache");

    db.add_dependency(AddDependencyInput {
        dependent: cutover.id.clone(),
        prerequisite: cache.id.clone(),
        relation: None,
    })
    .unwrap();

    // Auto-blocked in product A while product B prerequisite is unfinished.
    let WorkItem::Chore(blocked) = db.get_work_item(&cutover.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(db.gating_prereqs_for(&cutover.id).unwrap(), vec![cache.id.clone()]);

    // Dispatch gate holds product A's execution in `waiting_dependency` while
    // product B's prerequisite is eligible (`ready`).
    db.reconcile_product_executions(&boss.id).unwrap();
    db.reconcile_product_executions(&nativelink.id).unwrap();
    let exec_cutover = db.list_executions(Some(&cutover.id)).unwrap().pop().unwrap();
    assert_eq!(exec_cutover.status, ExecutionStatus::WaitingDependency);
    let exec_cache = db.list_executions(Some(&cache.id)).unwrap().pop().unwrap();
    assert_eq!(exec_cache.status, ExecutionStatus::Ready);

    // Explicit manual start on the gated dependent is refused.
    let start_err = db
        .update_work_item(
            &cutover.id,
            WorkItemPatch {
                status: Some("active".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(start_err.contains(&cache.id), "unexpected gate refusal: {start_err}");

    // Finishing the prerequisite in product B automatically unblocks product A
    // and promotes its execution to `ready`.
    db.update_work_item(
        &cache.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let WorkItem::Chore(released) = db.get_work_item(&cutover.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(released.status, TaskStatus::Todo);
    assert_eq!(released.last_status_actor, "engine");
    assert!(db.gating_prereqs_for(&cutover.id).unwrap().is_empty());
    let exec_cutover_after = db.list_executions(Some(&cutover.id)).unwrap().pop().unwrap();
    assert_eq!(exec_cutover_after.status, ExecutionStatus::Ready);
    let _ = std::fs::remove_file(path);
}

/// Cycle detection operates across products: closing a 2-node or 3-node loop
/// spanning multiple products is refused with `DependencyCycleError`.
#[test]
fn cross_product_dependency_cycle_is_refused() {
    let path = temp_db_path("deps-cross-product-cycle");
    let db = WorkDb::open(path.clone()).unwrap();
    let p1 = create_test_product_with_repo(&db, "Alpha", Some("git@github.com:spinyfin/alpha.git"));
    let p2 = create_test_product_with_repo(&db, "Beta", Some("git@github.com:spinyfin/beta.git"));
    let p3 = create_test_product_with_repo(&db, "Gamma", Some("git@github.com:spinyfin/gamma.git"));
    let a = create_test_chore(&db, p1.id, "Alpha item");
    let b = create_test_chore(&db, p2.id, "Beta item");
    let c = create_test_chore(&db, p3.id, "Gamma item");

    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();

    // Direct 2-node cycle across two products: B -> A when A -> B exists.
    let direct_err = db
        .add_dependency(AddDependencyInput {
            dependent: b.id.clone(),
            prerequisite: a.id.clone(),
            relation: None,
        })
        .unwrap_err();
    assert!(
        direct_err
            .downcast_ref::<boss_protocol::DependencyCycleError>()
            .is_some(),
        "expected DependencyCycleError, got: {direct_err:#}"
    );

    // Transitive 3-node cycle across three products: A -> B -> C -> A.
    db.add_dependency(AddDependencyInput {
        dependent: b.id.clone(),
        prerequisite: c.id.clone(),
        relation: None,
    })
    .unwrap();
    let transitive_err = db
        .add_dependency(AddDependencyInput {
            dependent: c.id.clone(),
            prerequisite: a.id.clone(),
            relation: None,
        })
        .unwrap_err();
    let cycle = transitive_err
        .downcast_ref::<boss_protocol::DependencyCycleError>()
        .expect("expected DependencyCycleError for 3-product cycle");
    assert_eq!(cycle.path.len(), 3, "expected 3-hop cycle: {cycle}");
    let _ = std::fs::remove_file(path);
}

/// Q10: deleting a prereq drops every edge that names it as
/// either endpoint. The dependent's row stays where it is — its
/// status will be reconciled on the next pass — but the gating
/// relationship is cleared so it isn't stuck on a tombstone.
#[test]
fn deleting_a_task_drops_its_dependency_edges() {
    let path = temp_db_path("deps-delete-cascade");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();
    db.delete_work_item(&b.id).unwrap();

    let view = db
        .list_dependencies(ListDependenciesInput {
            work_item: a.id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(
        view.prerequisites.is_empty(),
        "expected dangling edge to be dropped on prereq delete"
    );
    let _ = std::fs::remove_file(path);
}

/// Adding an edge against an unsatisfied prereq flips the
/// dependent to `blocked` and stamps `last_status_actor = engine`.
/// Dropping the edge (with no remaining gating) unblocks it back
/// to `todo`. Manual blocks (a human-set status) are not touched.
#[test]
fn auto_block_and_unblock_follow_edge_lifecycle() {
    let path = temp_db_path("deps-auto-block");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    // Sanity: A starts as `todo` (default).
    let a0 = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t) = a0 else { panic!() };
    assert_eq!(t.status, TaskStatus::Todo);

    // Adding A → B (B not satisfied) auto-blocks A.
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();
    let a1 = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t1) = a1 else { panic!() };
    assert_eq!(t1.status, TaskStatus::Blocked);
    assert_eq!(t1.last_status_actor, "engine");

    // Removing the edge auto-unblocks A back to `todo`.
    db.remove_dependency(RemoveDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
        reason: None,
    })
    .unwrap();
    let a2 = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t2) = a2 else { panic!() };
    assert_eq!(t2.status, TaskStatus::Todo);
    let _ = std::fs::remove_file(path);
}

/// When the prereq's status flips to `done`, dependents on it
/// auto-unblock if the engine put them in `blocked`. A manual
/// block stays.
#[test]
fn dependent_auto_unblocks_when_prereq_marked_done() {
    let path = temp_db_path("deps-cascade-done");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();

    // Move B to `done` via UpdateWorkItem.
    db.update_work_item(
        &b.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let a_after = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t) = a_after else { panic!() };
    assert_eq!(t.status, TaskStatus::Todo);
    assert_eq!(t.last_status_actor, "engine");
    let _ = std::fs::remove_file(path);
}

/// Auto-unblock creates a `ready` execution atomically. After a
/// prereq goes `done` and the cascade flips a dependent to `todo`,
/// the dependent must have a `ready` execution so the coordinator
/// can dispatch it on the next kick without a separate reconcile call.
#[test]
fn auto_unblock_creates_ready_execution() {
    let path = temp_db_path("auto-unblock-creates-ready-exec");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let prereq = create_test_chore(&db, product.id.clone(), "prereq");
    let dep = create_test_chore(&db, product.id.clone(), "dependent");
    db.add_dependency(AddDependencyInput {
        dependent: dep.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();

    // dep is now blocked; mark prereq done via the normal cascade path.
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let dep_after = db.get_work_item(&dep.id).unwrap();
    let WorkItem::Chore(t) = dep_after else { panic!() };
    assert_eq!(t.status, TaskStatus::Todo, "dependent must be unblocked to todo");

    // Key assertion: the execution must be `ready` so the coordinator
    // can dispatch it on the next kick — no external reconcile needed.
    let executions = db.list_executions(Some(&dep.id)).unwrap();
    assert_eq!(executions.len(), 1, "must have exactly one execution");
    assert_eq!(
        executions[0].status,
        ExecutionStatus::Ready,
        "auto-unblock must promote execution to ready so coordinator can dispatch"
    );
    let _ = std::fs::remove_file(path);
}

/// Multi-prereq case (case b in the auto-unblock spec): a
/// dependent with N gating prereqs auto-unblocks only after the
/// LAST one reaches `done`. Marking N-1 prereqs done must leave
/// the dependent in `blocked`; the final transition is what
/// flips it to `todo`. Without this, two-prereq chores would
/// kick off as soon as either side landed and start running on
/// half-finished context.
#[test]
fn dependent_stays_blocked_until_all_multi_prereqs_done() {
    let path = temp_db_path("deps-cascade-multi-prereq");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let dependent = create_test_chore(&db, product.id.clone(), "A");
    let prereq_b = create_test_chore(&db, product.id.clone(), "B");
    let prereq_c = create_test_chore(&db, product.id.clone(), "C");
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq_b.id.clone(),
        relation: None,
    })
    .unwrap();
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq_c.id.clone(),
        relation: None,
    })
    .unwrap();

    // Sanity: dependent is auto-blocked by the engine because at
    // least one prereq is still gating.
    let blocked = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(t) = blocked else { panic!() };
    assert_eq!(t.status, TaskStatus::Blocked);
    assert_eq!(t.last_status_actor, "engine");

    // First prereq lands. The dependent must stay blocked
    // because the second one is still gating.
    db.update_work_item(
        &prereq_b.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let still_blocked = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(t) = still_blocked else { panic!() };
    assert_eq!(
        t.status,
        TaskStatus::Blocked,
        "dependent must stay blocked while at least one prereq is still gating",
    );
    assert_eq!(t.last_status_actor, "engine");

    // Last prereq lands. NOW the dependent flips to `todo`.
    db.update_work_item(
        &prereq_c.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let unblocked = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(t) = unblocked else { panic!() };
    assert_eq!(
        t.status,
        TaskStatus::Todo,
        "all prereqs done — dependent must auto-unblock"
    );
    assert_eq!(t.last_status_actor, "engine");
    let _ = std::fs::remove_file(path);
}

/// Regression case (case c in the auto-unblock spec): once a
/// dependent has been auto-unblocked, dragging the prereq
/// backwards out of `done` (e.g. someone realised it wasn't
/// done after all and moved it back to `backlog`/`todo`) must
/// NOT yank the dependent back to `blocked`. The dependent may
/// already be running or in `in_review`; re-blocking it would
/// lose state. The dispatcher's gating check is the safety net —
/// a regressed prereq immediately re-gates any future dispatch
/// of its dependents.
#[test]
fn prereq_regression_does_not_re_block_dependents() {
    let path = temp_db_path("deps-cascade-regression");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let dependent = create_test_chore(&db, product.id.clone(), "A");
    let prereq = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();

    // Drive the prereq to `done` so the dependent auto-unblocks
    // to `todo`.
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let unblocked = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(t) = unblocked else { panic!() };
    assert_eq!(t.status, TaskStatus::Todo);
    assert_eq!(t.last_status_actor, "engine");

    // Regression: prereq goes back to `backlog`. The dependent
    // must stay where it is (`todo`), NOT slide back to
    // `blocked`. The dispatcher will refuse to launch it via the
    // separate `gating_prereqs_for` gate.
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("todo".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let after_regression = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(t) = after_regression else { panic!() };
    assert_eq!(
        t.status,
        TaskStatus::Todo,
        "prereq regressing out of `done` must NOT yank the dependent back to `blocked`",
    );
    // The dispatcher gate must still see the regressed prereq as
    // gating, so a future RequestExecution against the dependent
    // is refused even though the kanban shows it in `todo`.
    let conn = db.connect().unwrap();
    let gating = deps::gating_prereqs_for(&conn, &dependent.id).unwrap();
    assert_eq!(
        gating,
        std::slice::from_ref(&prereq.id),
        "regressed prereq must re-appear in gating_prereqs_for",
    );
    let _ = std::fs::remove_file(path);
}

/// Regression test for the `write_engine_status` type-hole incident: every
/// other test in this cascade suite exercises `task_`/chore ids exclusively,
/// which is exactly why a `TaskStatus` literal (`"todo"`) reaching
/// `projects.status` via the auto-unblock cascade survived review. A
/// `proj_`-to-`proj_` `blocks` edge must auto-unblock its dependent to
/// `ProjectStatus::Planned` — never the task vocabulary's `"todo"` — and the
/// resulting row must still decode cleanly through `query_project` (the
/// strict `map_project` reader that a corrupt row makes fail loudly).
#[test]
fn project_dependent_auto_unblocks_to_planned_not_todo() {
    let path = temp_db_path("deps-cascade-project-unblock");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let dependent = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Dependent project".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let prereq = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Prereq project".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();

    // Sanity: the new gating edge auto-blocked the dependent project.
    let blocked = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Project(p) = blocked else { panic!() };
    assert_eq!(p.status, ProjectStatus::Blocked);
    assert_eq!(p.last_status_actor, "engine");
    assert_eq!(
        p.status_basis.as_deref(),
        Some("dependency cascade found an unmet prerequisite")
    );

    // Prereq project reaches `done` (a project-valid status, unlike
    // `archived`'s task counterpart) — the cascade fires.
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let unblocked = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Project(p) = unblocked else { panic!() };
    assert_eq!(
        p.status,
        ProjectStatus::Planned,
        "a project dependent must auto-unblock to `planned` — `todo` is not a valid ProjectStatus",
    );
    assert_eq!(p.last_status_actor, "engine");
    assert_eq!(
        p.status_basis.as_deref(),
        Some("dependency cascade found every prerequisite satisfied")
    );

    // The row must still decode cleanly through the strict reader —
    // this is exactly the read that hard-failed for the whole product's
    // board in the real incident.
    let conn = db.connect().unwrap();
    let reread = query_project(&conn, &dependent.id)
        .unwrap()
        .expect("project must still exist");
    assert_eq!(reread.status, ProjectStatus::Planned);
    drop(conn);
    let audit = db.list_project_property_audit(&dependent.id).unwrap();
    assert_eq!(audit.len(), 2, "both engine status transitions must be durable");
    assert_eq!(audit[0].new_value.as_deref(), Some("blocked"));
    assert_eq!(audit[1].new_value.as_deref(), Some("planned"));
    let _ = std::fs::remove_file(path);
}

/// Hardening case (case d in the auto-unblock spec): a cyclic
/// edge graph (only constructible by bypassing the engine's
/// `would_create_cycle` check, e.g. raw SQL) must not cause the
/// cascade to loop. The cascade walks `dependents_of` exactly
/// one step; recursion is the dispatcher's job, not the
/// transition cascade's. This test inserts a cycle directly
/// into the DB and confirms `mark_chore_pr_merged` returns
/// without spinning forever.
#[test]
fn cyclic_edges_do_not_loop_the_cascade() {
    let path = temp_db_path("deps-cascade-cycle");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");

    // Insert both edges directly to bypass `would_create_cycle`
    // and forge a 2-cycle. (The engine refuses to create this
    // shape via `add_dependency`, but a corrupted DB or future
    // schema change could still produce it; the cascade must be
    // robust regardless.)
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO work_item_dependencies
                (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '0'), (?2, ?1, 'blocks', '0')",
        rusqlite::params![a.id, b.id],
    )
    .unwrap();
    drop(conn);

    // Drive B to `done` via the merge poller's path — the same
    // entry point the production bug reported. Must return
    // promptly; if the cascade looped, this would hang.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://example.test/pr/1' WHERE id = ?1",
            [&b.id],
        )
        .unwrap();
    let updated = db.mark_chore_pr_merged(&b.id, "https://example.test/pr/1").unwrap();
    assert!(
        updated.is_some(),
        "mark_chore_pr_merged should report a transition for the cycle prereq",
    );
    let b_after = db.get_work_item(&b.id).unwrap();
    let WorkItem::Chore(t) = b_after else { panic!() };
    assert_eq!(t.status, TaskStatus::Done);
    let _ = std::fs::remove_file(path);
}

/// A PR that merges while still carrying merge-queue state (e.g. it merged
/// via GitHub's merge queue) must not leave that state behind on the `done`
/// row. `update_pr_poll_state` — the only other writer of
/// `merge_queue_state` — is skipped once the PR is no longer `Open`, so
/// `mark_chore_pr_merged` itself must clear it. Otherwise the client's
/// `WorkTask.isInMergingSection` (gated on `mergeQueueState != nil`) would
/// keep routing the merged task into the kanban's "Merging" section forever.
#[test]
fn mark_chore_pr_merged_clears_stale_merge_queue_state() {
    let path = temp_db_path("merge-clears-queue-state");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let chore = create_test_chore(&db, product.id.clone(), "A");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://example.test/pr/1' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();

    db.update_task_pr_poll_state(
        &chore.id,
        PrPollStateInput {
            ci_required_state: "success",
            review_required_state: "approved",
            merge_queue_state: Some("queued"),
            merge_queue_detail: Some(r#"{"section_order":1}"#),
            ..Default::default()
        },
    )
    .unwrap();

    let updated = db
        .mark_chore_pr_merged(&chore.id, "https://example.test/pr/1")
        .unwrap()
        .expect("mark_chore_pr_merged should report a transition");
    assert_eq!(updated.status, TaskStatus::Done);

    let conn = db.connect().unwrap();
    let (state, detail): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
            params![chore.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        state.is_none(),
        "merge_queue_state must be cleared on merge, not left stale"
    );
    assert!(
        detail.is_none(),
        "merge_queue_detail must be cleared alongside merge_queue_state"
    );
    let _ = std::fs::remove_file(path);
}

/// Dependency deadlock: a `kind = 'revision'` task gated on its parent
/// via a `blocks` edge must unblock as soon as the parent reaches
/// `in_review` (PR open). Previously the cascade bailed out on
/// `in_review` (only `done` was considered satisfying) so the revision
/// could never start — the PR would be merged and the revision's window
/// gone by the time it cleared its gate.
///
/// Also verifies the negative: a non-revision (chore) dependent gated
/// on the same parent must NOT unblock on `in_review`; it still requires
/// `done`.
#[test]
fn revision_unblocks_when_prereq_reaches_in_review() {
    let db = WorkDb::open(temp_db_path("revision-unblock-in-review")).unwrap();
    let product_id = create_test_product(&db).id;

    // Parent chore — will transition to in_review.
    let parent = create_test_chore_manual(&db, product_id.clone(), "Parent chore");

    // Revision task — should unblock on parent reaching `in_review`.
    // Insert directly to bypass the PR-state gate on `create_revision`.
    let revision_id = {
        let conn = db.connect().unwrap();
        let id = next_id("task");
        let now = now_string();
        conn.execute(
            "INSERT INTO tasks
                    (id, product_id, kind, name, description, status, autostart,
                     last_status_actor, created_at, updated_at, parent_task_id)
                 VALUES (?1, ?2, 'revision', 'Revision', '', 'todo', 1, 'engine', ?3, ?3, ?4)",
            rusqlite::params![id, product_id, now, parent.id],
        )
        .unwrap();
        id
    };

    // Non-revision (chore) dependent — must NOT unblock on in_review.
    let chore_dep = create_test_chore(&db, product_id.clone(), "Chore dependent");

    // Gate both dependents on the parent.
    db.add_dependency(AddDependencyInput {
        dependent: revision_id.clone(),
        prerequisite: parent.id.clone(),
        relation: None,
    })
    .unwrap();
    db.add_dependency(AddDependencyInput {
        dependent: chore_dep.id.clone(),
        prerequisite: parent.id.clone(),
        relation: None,
    })
    .unwrap();

    // Verify both are now blocked (auto-blocked by add_dependency).
    let rev_before = db.get_work_item(&revision_id).unwrap();
    // Revision kind maps to WorkItem::Task (non-chore kinds are Task).
    let WorkItem::Task(rev_t) = rev_before else {
        panic!("expected WorkItem::Task for revision")
    };
    assert_eq!(
        rev_t.status,
        TaskStatus::Blocked,
        "revision must be auto-blocked after add_dependency"
    );

    let chore_before = db.get_work_item(&chore_dep.id).unwrap();
    let WorkItem::Chore(chore_t) = chore_before else {
        panic!()
    };
    assert_eq!(
        chore_t.status,
        TaskStatus::Blocked,
        "chore dependent must be auto-blocked after add_dependency"
    );

    // Transition parent to `in_review` (simulates PR opened).
    db.update_work_item(
        &parent.id,
        WorkItemPatch {
            status: Some("in_review".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // Revision must now be unblocked (gate satisfied by in_review).
    let rev_after = db.get_work_item(&revision_id).unwrap();
    let WorkItem::Task(rev_a) = rev_after else { panic!() };
    assert_eq!(
        rev_a.status,
        TaskStatus::Todo,
        "revision must unblock when prereq reaches in_review",
    );
    assert!(
        rev_a.blocked_reason.is_none(),
        "blocked_reason must be cleared on unblock"
    );

    // Chore dependent must still be blocked — in_review does not satisfy it.
    let chore_after = db.get_work_item(&chore_dep.id).unwrap();
    let WorkItem::Chore(chore_a) = chore_after else {
        panic!()
    };
    assert_eq!(
        chore_a.status,
        TaskStatus::Blocked,
        "non-revision chore must remain blocked when prereq is only in_review",
    );

    // Sanity: parent reaching `done` must then unblock the chore dep too.
    db.update_work_item(
        &parent.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let chore_done = db.get_work_item(&chore_dep.id).unwrap();
    let WorkItem::Chore(chore_d) = chore_done else { panic!() };
    assert_eq!(
        chore_d.status,
        TaskStatus::Todo,
        "chore must unblock when prereq reaches done",
    );
}

/// A human-blocked dependent (no edges) is not touched by the
/// auto-unblock path — the user has to clear it themselves.
#[test]
fn manual_block_is_not_auto_unblocked() {
    let path = temp_db_path("deps-manual-block");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    // Human moves A to `blocked` (no edges yet).
    db.update_work_item(
        &a.id,
        WorkItemPatch {
            status: Some("blocked".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let a1 = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t1) = a1 else { panic!() };
    assert_eq!(t1.status, TaskStatus::Blocked);
    assert_eq!(t1.last_status_actor, "human");

    // Adding then removing an edge against an already-satisfied
    // prereq should not flip the manually-blocked row off
    // `blocked` (last_status_actor stays `human`).
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.update_work_item(
        &b.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();
    db.remove_dependency(RemoveDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
        reason: None,
    })
    .unwrap();

    let a_after = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t) = a_after else { panic!() };
    assert_eq!(t.status, TaskStatus::Blocked);
    assert_eq!(t.last_status_actor, "human");
    let _ = std::fs::remove_file(path);
}

/// A manual move from `blocked` to anything else is refused
/// while gating prereqs remain (Q4 case 1).
#[test]
fn refuses_manual_move_off_blocked_while_gated() {
    let path = temp_db_path("deps-refuse-move");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();
    let err = db
        .update_work_item(
            &a.id,
            WorkItemPatch {
                status: Some("active".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("gated by"), "unexpected error: {err}");
    let _ = std::fs::remove_file(path);
}

/// A manual move from `blocked` to `archived` is allowed even while
/// gating prereqs remain: archiving is a stronger "abandon" signal
/// than a normal move, so it must not be blocked by the same gate
/// that guards `active`/`ready` transitions.
#[test]
fn allows_manual_archive_off_blocked_while_gated() {
    let path = temp_db_path("deps-allow-archive-move");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();
    db.update_work_item(
        &a.id,
        WorkItemPatch {
            status: Some("archived".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let a_after = db.get_work_item(&a.id).unwrap();
    let WorkItem::Chore(t) = a_after else { panic!() };
    assert_eq!(t.status, TaskStatus::Archived);
    let _ = std::fs::remove_file(path);
}

/// Reconcile downgrades a gated dependent's execution to
/// `waiting_dependency` instead of `ready`. When the prereq
/// completes, a follow-up reconcile promotes it back to `ready`.
#[test]
fn dispatcher_holds_gated_dependents_in_waiting_dependency() {
    let path = temp_db_path("deps-dispatcher");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();

    db.reconcile_product_executions(&product.id).unwrap();
    let exec_a = db.list_executions(Some(&a.id)).unwrap().pop().unwrap();
    assert_eq!(exec_a.status, ExecutionStatus::WaitingDependency);
    let exec_b = db.list_executions(Some(&b.id)).unwrap().pop().unwrap();
    assert_eq!(exec_b.status, ExecutionStatus::Ready);

    // Archiving B disposes of a prerequisite that will never complete, so it
    // must release A and promote its waiting execution to ready.
    db.update_work_item(
        &b.id,
        WorkItemPatch {
            status: Some("archived".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.reconcile_product_executions(&product.id).unwrap();
    let exec_a_after = db.list_executions(Some(&a.id)).unwrap().pop().unwrap();
    assert_eq!(exec_a_after.status, ExecutionStatus::Ready);
    let _ = std::fs::remove_file(path);
}

/// Explicit `RequestExecution` against a gated work item is
/// refused (Q8) — the user removes the edge or waits for the
/// prereq to complete.
#[test]
fn request_execution_refuses_gated_work_item() {
    let path = temp_db_path("deps-req-gated");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let a = create_test_chore(&db, product.id.clone(), "A");
    let b = create_test_chore(&db, product.id.clone(), "B");
    db.add_dependency(AddDependencyInput {
        dependent: a.id.clone(),
        prerequisite: b.id.clone(),
        relation: None,
    })
    .unwrap();
    let err = db
        .request_execution(RequestExecutionInput::builder().work_item_id(a.id.clone()).build())
        .unwrap_err()
        .to_string();
    assert!(err.contains("gated by"), "unexpected error: {err}");
    let _ = std::fs::remove_file(path);
}

/// Regression: a task stuck in `blocked` with `blocked_reason='dependency'`
/// whose prereq is now `done` must be dispatchable via `RequestExecution`.
/// This covers the user-override path (kanban drag-to-Doing / bossctl
/// work start) when the auto-unblock cascade failed to fire — e.g. because
/// a subsequent update reset `last_status_actor` to `'human'`.
///
/// The fix in `request_execution_in_tx_with_live_check` re-evaluates
/// prereqs on the verb, clears the stale block, and creates a `ready`
/// execution so the dispatcher can proceed.
#[test]
fn request_execution_clears_stale_dependency_block_when_prereqs_done() {
    let path = temp_db_path("deps-clear-stale-block");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let prereq = create_test_chore(&db, product.id.clone(), "prereq");
    let dependent = create_test_chore(&db, product.id.clone(), "dependent");
    // Add the edge: dependent is gated by prereq.
    db.add_dependency(AddDependencyInput {
        dependent: dependent.id.clone(),
        prerequisite: prereq.id.clone(),
        relation: None,
    })
    .unwrap();
    // dependent is now auto-blocked by the engine.
    let dep_after_add = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(t) = dep_after_add else { panic!() };
    assert_eq!(
        t.status,
        TaskStatus::Blocked,
        "engine should have auto-blocked dependent"
    );
    assert_eq!(t.blocked_reason.as_deref(), Some("dependency"));

    // Mark prereq done — the cascade should auto-unblock dependent.
    // But simulate a scenario where the cascade failed: manually
    // force last_status_actor back to 'human' on the dependent
    // (mimicking a subsequent update_work_item call that reset it).
    db.connect()
        .unwrap()
        .execute(
            // Clear blocked_reason so the cascade guard falls through to the
            // actor check (None => actor == "engine"). With blocked_reason =
            // 'dependency' still set, the new guard unconditionally unblocks
            // regardless of actor — nulling it out simulates the "stale block"
            // scenario where a human edit already cleared the reason.
            "UPDATE tasks SET last_status_actor = 'human', blocked_reason = NULL WHERE id = ?1",
            [&dependent.id],
        )
        .unwrap();

    // Complete the prereq. The cascade fires but skips dependent
    // because last_status_actor='human' (and blocked_reason is NULL).
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    // Verify the dependent is still stuck (cascade was skipped).
    // blocked_reason is NULL because we cleared it above to simulate
    // the stale-block scenario.
    let still_stuck = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(stuck) = still_stuck else { panic!() };
    assert_eq!(stuck.status, TaskStatus::Blocked, "cascade skipped — still stuck");
    assert_eq!(stuck.blocked_reason, None);

    // RequestExecution (the user-override path) must succeed and
    // clear the stale block.
    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .explicit_start(true)
                .work_item_id(dependent.id.clone())
                .build(),
        )
        .expect("RequestExecution should succeed when all prereqs are done");

    assert_eq!(execution.status, ExecutionStatus::Ready, "execution must be ready");

    // The task's kanban status must be cleared to 'todo' so
    // start_execution_run can advance it to 'active'.
    let dep_final = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(final_task) = dep_final else {
        panic!()
    };
    assert_eq!(
        final_task.status,
        TaskStatus::Todo,
        "blocked_reason=dependency must be cleared to todo on RequestExecution"
    );
    assert!(
        final_task.blocked_reason.is_none(),
        "blocked_reason must be NULL after clearing"
    );
    let _ = std::fs::remove_file(path);
}

/// Round-trip: stamping `created_via` on the input is preserved
/// across insert + read; omitting it lands `unknown` (the engine-
/// app handler is responsible for substituting a transport hint
/// before reaching this layer); the auto-created project design
/// task is always `engine_auto`.
#[test]
fn create_via_round_trip_per_source() {
    let path = temp_db_path("created-via");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "P", Some("git@github.com:test/repo.git"));

    let cli_chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("from cli")
                .autostart(false)
                .created_via(boss_protocol::CREATED_VIA_CLI)
                .build(),
        )
        .unwrap();
    assert_eq!(cli_chore.created_via, boss_protocol::CREATED_VIA_CLI);

    let unknown_chore = create_test_chore_manual(&db, product.id.clone(), "no source");
    assert_eq!(unknown_chore.created_via, CREATED_VIA_UNKNOWN);

    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Proj".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let project_tasks = db.list_tasks(&product.id, Some(&project.id), None, false).unwrap();
    let design_task = project_tasks
        .iter()
        .find(|t| t.kind == TaskKind::Design)
        .expect("project create should auto-spawn a design task");
    assert_eq!(design_task.created_via, CREATED_VIA_ENGINE_AUTO);

    let _ = std::fs::remove_file(path);
}

/// Fresh init (no pre-existing tables) lands the three pointer
/// columns via `CREATE TABLE`, not via the migration path. Verify
/// both routes converge on the same schema shape.
#[test]
fn fresh_init_includes_project_design_doc_columns() {
    let path = temp_db_path("design-doc-fresh");
    let db = WorkDb::open(path.clone()).unwrap();
    let conn = db.connect().unwrap();
    assert!(table_has_column(&conn, "projects", "design_doc_repo_remote_url").unwrap());
    assert!(table_has_column(&conn, "projects", "design_doc_branch").unwrap());
    assert!(table_has_column(&conn, "projects", "design_doc_path").unwrap());
    let _ = std::fs::remove_file(path);
}

/// Fresh init lands the new `tasks.repo_remote_url` column, the
/// partial `tasks_repo_idx` index, and records all named migrations.
#[test]
fn fresh_init_includes_tasks_repo_remote_url() {
    let path = temp_db_path("tasks-repo-fresh");
    let db = WorkDb::open(path.clone()).unwrap();
    let conn = db.connect().unwrap();

    assert!(table_has_column(&conn, "tasks", "repo_remote_url").unwrap());

    let index_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master \
                 WHERE type = 'index' AND name = 'tasks_repo_idx'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_exists, 1);

    crate::schema_init::assert_all_migrations_applied(&conn);

    let _ = std::fs::remove_file(path);
}

/// Regression (issue #1251): a redispatched investigation must keep its
/// `investigation_implementation` execution kind. The first dispatch
/// routes through the reconcile path (which passes the kind explicitly),
/// but the `abandon_stale_and_redispatch` branch of
/// `request_execution_in_tx_with_live_check` re-derives the kind from the
/// work item via `execution_kind_for_work_item`. That helper used to lack
/// an `investigation` arm, so the fresh execution silently downgraded to
/// `task_implementation` — the worker then got the generic implementation
/// prelude instead of the doc-output one and the card stranded in Doing
/// with a null `pr_url`.
#[test]
fn redispatch_preserves_investigation_execution_kind() {
    let path = temp_db_path("investigation-redispatch-kind");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                // No code repo on the product; the investigation carries its
                // own docs-repo resolution, mirroring the reported scenario.
                .docs_repo("git@github.com:spinyfin/docs.git")
                .build(),
        )
        .unwrap();
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Root-cause: lint gap")
                .build(),
        )
        .unwrap();

    // First dispatch: a live worker is assumed, so the execution is
    // created fresh with the investigation kind.
    let first = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(investigation.id.clone())
                .build(),
        )
        .unwrap();
    assert_eq!(
        first.kind,
        ExecutionKind::InvestigationImplementation,
        "first dispatch should carry the investigation kind"
    );

    // A worker actually attaches (stamping a `work_runs` row) and then
    // dies without cleaning up. Only once a run has genuinely started is
    // the `is_live` oracle meaningful — a still-`ready`, zero-run row
    // must be reused rather than liveness-tested (see
    // `request_execution_reuses_ready_row_with_no_run_within_pickup_window`).
    db.start_execution_run(&first.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();

    // The original worker is now gone. Re-issuing RequestExecution with an
    // `is_live` oracle that reports the slot dead drives the
    // abandon-and-redispatch path: the stale row is abandoned and a fresh
    // ready execution is created. It must keep the investigation kind.
    let redispatched = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(investigation.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_ne!(
        redispatched.id, first.id,
        "redispatch should create a fresh execution, not reuse the stale one"
    );
    assert_eq!(
        redispatched.kind,
        ExecutionKind::InvestigationImplementation,
        "redispatched investigation must NOT downgrade to task_implementation"
    );

    let _ = std::fs::remove_file(path);
}

/// Derived document-link regression: an
/// investigation task whose worker has opened its doc PR must expose a
/// doc link on the kanban card. The card derives that link
/// *live* from the task's `pr_url` (the stored doc-pointer was ripped
/// out — `investigation_detector.rs` and the `doc_url` / `investigation_doc_*`
/// columns are gone), so the single load-bearing invariant is:
///
///   investigation worker opens a PR  ⟹  `pr_url` is stamped on the TASK
///   and that task is delivered by `get_work_tree`.
///
/// This is the source the macOS card reads to render the link. It kept
/// regressing because the stamping depends on a chain of execution-kind-keyed
/// steps and nothing asserted the end result. This test drives the standard
/// dispatch chain end to end and pins the invariant.
#[test]
fn investigation_open_pr_exposes_derived_doc_link_in_work_tree() {
    let path = temp_db_path("investigation-doc-link-standard");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Feasibility: source checkleft from a prebuilts repo")
                .build(),
        )
        .unwrap();

    let exec = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(investigation.id.clone())
                .build(),
        )
        .unwrap();
    assert_eq!(
        exec.kind,
        ExecutionKind::InvestigationImplementation,
        "dispatch must keep the investigation kind so the PR-association path runs"
    );

    // Drive the execution live, like a real dispatch, so the worker's
    // PR-open signal is accepted.
    db.start_execution_run(&exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();

    // The worker opens the doc PR and stops. This is the PR-open signal
    // that stamps `pr_url` on the task — the doc-link source.
    let pr = "https://github.com/spinyfin/mono/pull/1324";
    db.record_worker_pr_completion(&exec.id, pr, None, None, WorkerPrCompletionTarget::InReview, None)
        .expect("PR completion must succeed")
        .expect("execution must not already be terminal");

    // The kanban reads `get_work_tree`; the investigation must arrive in
    // the `tasks` array carrying its `pr_url` (the live doc-link source)
    // and sitting in Review.
    let tree = db.get_work_tree(&product.id).unwrap();
    let found = tree
        .tasks
        .iter()
        .find(|t| t.id == investigation.id)
        .expect("investigation must be delivered in the work tree's tasks array");
    assert_eq!(found.kind, TaskKind::Investigation);
    assert_eq!(
        found.status,
        TaskStatus::InReview,
        "an open doc PR moves the card to Review"
    );
    assert_eq!(
        found.pr_url.as_deref(),
        Some(pr),
        "the card derives its doc link from this pr_url — it MUST be present, \
         or the Review-lane doc affordance silently disappears (the recurring bug)"
    );

    // Wire-format assertion: verify that the pr_url value actually appears in
    // the JSON serialization of the work tree — the IPC payload the macOS app
    // receives. The existing assertion above checks the Rust struct; this
    // checks the wire path so a serde annotation that silently drops pr_url
    // (e.g. a mistaken skip_serializing_if) would also fail here. This is the
    // Card projection check: if this passes but the live card shows no link,
    // the gap is in the app's IPC reception (parseTask) or render path.
    let tasks_json = serde_json::to_value(&tree.tasks).expect("work tree tasks must be JSON-serializable");
    let inv_json = tasks_json
        .as_array()
        .expect("tasks is an array")
        .iter()
        .find(|t| t["id"].as_str() == Some(investigation.id.as_str()))
        .expect("investigation must appear in the serialized tasks array");
    assert_eq!(
        inv_json["pr_url"].as_str(),
        Some(pr),
        "pr_url must be present and non-null in the JSON wire payload — \
         if this passes but the macOS card shows no link, the gap is in \
         parseTask() or the render path, not in get_work_tree delivery"
    );

    let _ = std::fs::remove_file(path);
}

/// Document-link redispatch regression (mono#1257): an
/// investigation that was dispatched, abandoned, then redispatched must
/// STILL expose a derived doc link once its PR opens. The redispatch fix restored the
/// execution kind on redispatch, but only asserted the kind — not that a
/// doc link ultimately materialises. This drives the abandon-and-redispatch
/// path all the way through PR completion and pins the end result, so a
/// future regression anywhere downstream of the kind fix is caught.
#[test]
fn redispatched_investigation_open_pr_exposes_derived_doc_link() {
    let path = temp_db_path("investigation-doc-link-redispatch");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Feasibility redispatch")
                .build(),
        )
        .unwrap();

    let first = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(investigation.id.clone())
                .build(),
        )
        .unwrap();
    // A worker actually attaches (stamping a `work_runs` row) and dies —
    // only then is the `is_live` oracle meaningful for this row (a
    // still-`ready`, zero-run row must instead be reused; see
    // `request_execution_reuses_ready_row_with_no_run_within_pickup_window`).
    db.start_execution_run(&first.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    // Original worker died → abandon-and-redispatch.
    let redispatched = db
        .request_execution_with_live_check(
            RequestExecutionInput::builder()
                .work_item_id(investigation.id.clone())
                .build(),
            |_| false,
        )
        .unwrap();
    assert_ne!(redispatched.id, first.id, "redispatch must create a fresh execution");
    assert_eq!(
        redispatched.kind,
        ExecutionKind::InvestigationImplementation,
        "redispatch must NOT downgrade the kind, or PR association never runs"
    );

    db.start_execution_run(&redispatched.id, "agent", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/1324";
    db.record_worker_pr_completion(
        &redispatched.id,
        pr,
        None,
        None,
        WorkerPrCompletionTarget::InReview,
        None,
    )
    .expect("PR completion must succeed")
    .expect("execution must not already be terminal");

    let tree = db.get_work_tree(&product.id).unwrap();
    let found = tree
        .tasks
        .iter()
        .find(|t| t.id == investigation.id)
        .expect("redispatched investigation must be delivered in the work tree");
    assert_eq!(
        found.pr_url.as_deref(),
        Some(pr),
        "a redispatched investigation's doc link must derive from pr_url just like a first dispatch"
    );

    let _ = std::fs::remove_file(path);
}

/// Recurrence lock for the COLD-PATH PR detector. The on-Stop hook is the
/// primary way `pr_url` gets stamped, but it can miss (transient `gh`
/// failure, a Stop that never reached the engine). The merge poller's
/// fallback sweep re-detects the PR for any execution surfaced by
/// `list_executions_pending_pr_detection` /
/// `list_recently_terminal_executions_pending_pr_detection`. Both queries
/// gate on a stringly-typed `kind IN (...)` allowlist that is NOT covered
/// by the exhaustive-enum hardening (#1266) — drop `'investigation'` from
/// either and investigations silently stop getting a `pr_url`, so the doc
/// link never appears. This pins `'investigation'` into both allowlists.
#[test]
fn cold_path_pr_detection_covers_investigations() {
    let path = temp_db_path("investigation-doc-link-coldpath");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Feasibility cold-path")
                .build(),
        )
        .unwrap();

    let exec = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(investigation.id.clone())
                .build(),
        )
        .unwrap();
    // Start (task → active, workspace recorded) then park at a Stop with
    // no PR detected: task active, pr_url NULL, execution waiting_human.
    let (exec, run) = db
        .start_execution_run(&exec.id, "agent", "repo", "lease", "ws", "/workspaces/ws")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::WaitingHuman)
            .run_status("completed")
            .build(),
    )
    .unwrap();

    // Primary fallback set (waiting_human) must include the investigation.
    let pending = db.list_executions_pending_pr_detection().unwrap();
    assert!(
        pending.contains(&exec.id),
        "cold-path PR detection must cover investigations (waiting_human sweep); \
         dropping 'investigation' from the allowlist silently kills the doc link"
    );

    // Late-PR fallback set (recently-terminal) must also include it.
    db.mark_execution_redundant(&exec.id).unwrap();
    let late = db.list_recently_terminal_executions_pending_pr_detection(3600).unwrap();
    assert!(
        late.iter().any(|c| c.execution_id == exec.id),
        "cold-path late-PR detection must cover investigations (recently-terminal sweep)"
    );

    let _ = std::fs::remove_file(path);
}

/// Companion to `investigation_open_pr_exposes_derived_doc_link_in_work_tree`:
/// once the doc detector has resolved the investigation's deliverable doc
/// (a single `docs/investigations/*.md` in the PR) into the task's own
/// `doc_*` columns, `get_work_tree` must surface that as a resolved
/// `doc_link_state` on the card — parity with how design cards carry the
/// project's resolved design-doc state. This is the load-bearing wire that
/// makes the Review-lane doc-link icon render for project-less
/// investigations. The gh PR scan that populates the
/// columns is covered by `design_detector`'s parse tests; here we write the
/// pointer directly and assert the delivery + JSON wire shape.
#[test]
fn investigation_with_doc_pointer_exposes_resolved_doc_link_in_work_tree() {
    let db = WorkDb::open(temp_db_path("investigation-doc-link-resolved")).unwrap();
    let (product, investigation) = seed_investigation_for_doc(&db);

    // Simulate the detector's post-scan write (PR head branch while open).
    db.sync_task_doc_pointer_from_detector(
        &investigation.id,
        None,
        Some("boss/exec_18b9_6ef"),
        "docs/investigations/checkleft-lib-test-wasm-compile-timeout.md",
    )
    .unwrap();

    let tree = db.get_work_tree(&product.id).unwrap();
    let found = tree
        .tasks
        .iter()
        .find(|t| t.id == investigation.id)
        .expect("investigation must be delivered in the work tree's tasks array");
    assert_eq!(found.kind, TaskKind::Investigation);

    match found
        .doc_link_state
        .as_ref()
        .expect("card must carry a resolved doc-link state")
    {
        ProjectDesignDocState::Resolved {
            resolved,
            raw_content_url,
            ..
        } => {
            assert_eq!(
                resolved.path,
                "docs/investigations/checkleft-lib-test-wasm-compile-timeout.md"
            );
            assert_eq!(resolved.branch, "boss/exec_18b9_6ef");
            assert!(
                raw_content_url.is_some(),
                "github repo -> raw-content fast path available"
            );
        }
        other => panic!("expected Resolved doc-link state, got {other:?}"),
    }

    // Wire-format assertion: the resolved state must survive serialization to
    // the IPC payload the macOS app decodes (the app keys the affordance off
    // `doc_link_state.type == "resolved"`). A serde annotation that dropped it
    // would fail here.
    let tasks_json = serde_json::to_value(&tree.tasks).expect("tasks must be JSON-serializable");
    let inv_json = tasks_json
        .as_array()
        .expect("tasks is an array")
        .iter()
        .find(|t| t["id"].as_str() == Some(investigation.id.as_str()))
        .expect("investigation must appear in the serialized tasks array");
    assert_eq!(
        inv_json["doc_link_state"]["type"].as_str(),
        Some("resolved"),
        "doc_link_state must be present and resolved in the JSON wire payload — \
         this is what drives the macOS Review-lane doc-link icon for investigations"
    );
    assert_eq!(
        inv_json["doc_link_state"]["resolved"]["path"].as_str(),
        Some("docs/investigations/checkleft-lib-test-wasm-compile-timeout.md"),
    );
}

/// Defect #1 — atomic create-with-dependency. A chore created with
/// `depends_on = [prereq]` must be born `blocked` and must never yield
/// a `ready` execution while the prereq is unsatisfied. This closes the
/// create→`depend add` race: before the fix the only way to gate a
/// dependent was a separate `add_dependency` call that necessarily
/// landed *after* the create, leaving a window where the dependent
/// autostarted and dispatched.
#[test]
fn create_time_depends_on_gates_dispatch_atomically() {
    let path = temp_db_path("create-depends-on");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    // Prerequisite — left in `todo` (unsatisfied).
    let prereq = create_test_chore_manual(&db, product.id.clone(), "Prereq: version-pin mechanism");

    // Dependent declared WITH the gate at create time.
    let dependent = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Dependent: reuse the mechanism")
                .depends_on(vec![prereq.id.clone()])
                .build(),
        )
        .unwrap();

    // Born blocked, atomically — no window where it was dispatchable.
    assert_eq!(
        dependent.status,
        TaskStatus::Blocked,
        "dependent must be created `blocked` when a create-time prereq is unsatisfied",
    );
    assert_eq!(
        dependent.blocked_reason.as_deref(),
        Some("dependency"),
        "create-time block must be attributed to the dependency",
    );
    // The edge actually exists (not a status-only block).
    let prereqs = db.gating_prereqs_for(&dependent.id).unwrap();
    assert_eq!(prereqs, vec![prereq.id.clone()], "the gating edge must be present");

    // Reconcile must NOT produce a `ready` execution for the gated
    // dependent — at most a non-dispatchable `waiting_dependency` row.
    db.reconcile_product_executions(&product.id).unwrap();
    for exec in db.list_executions(Some(&dependent.id)).unwrap() {
        assert_ne!(
            exec.status,
            ExecutionStatus::Ready,
            "a gated dependent must never have a `ready` execution (got {exec:?})",
        );
    }
    assert!(
        db.list_ready_executions()
            .unwrap()
            .iter()
            .all(|e| e.work_item_id != dependent.id),
        "the dependent must not appear in the dispatcher's ready pool while gated",
    );

    // Satisfy the prereq → the dependent unblocks and becomes dispatchable.
    db.update_work_item(
        &prereq.id,
        WorkItemPatch {
            status: Some("done".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.try_unblock_dependency_if_resolved(&dependent.id).unwrap();
    let after = db.get_work_item(&dependent.id).unwrap();
    let WorkItem::Chore(after_t) = after else {
        panic!("expected chore")
    };
    assert_eq!(
        after_t.status,
        TaskStatus::Todo,
        "dependent must unblock to `todo` once its create-time prereq is done",
    );

    let _ = std::fs::remove_file(path);
}

/// Defect #2 — a `blocked` task must never keep a live worker. When a
/// `blocks` edge lands on an actively-running dependent, the same
/// transaction that flips it to `blocked` must also cancel the live
/// execution (atomic DB invariant), and the engine must surface that
/// execution so the app layer can release its pane + cube lease.
#[test]
fn blocking_a_running_dependent_cancels_its_execution() {
    let path = temp_db_path("block-running-dependent");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let prereq = create_test_chore_manual(&db, product.id.clone(), "Prereq");
    let dependent = create_test_chore(&db, product.id.clone(), "Already running dependent");

    // Drive the dependent into the Doing column with a live worker.
    let execution = create_ready_chore_execution(&db, dependent.id.clone());
    db.start_execution_run(
        &execution.id,
        "la-forge",
        "mono",
        "lease-1",
        "mono-agent-006",
        "/tmp/mono-agent-006",
    )
    .unwrap();
    match db.get_work_item(&dependent.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => assert_eq!(t.status, TaskStatus::Active),
        other => panic!("expected chore/task, got {other:?}"),
    }
    assert!(
        db.get_live_execution_for_work_item(&dependent.id, "")
            .unwrap()
            .is_some(),
        "precondition: the dependent has a live execution",
    );

    // The gating edge lands while the worker is running.
    let (edge, reaped) = db
        .add_dependency_with_worker_reconcile(AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: prereq.id.clone(),
            relation: None,
        })
        .unwrap();
    assert_eq!(edge.dependent_id, dependent.id);

    // Invariant: blocked status AND no live execution, atomically.
    match db.get_work_item(&dependent.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => assert_eq!(
            t.status,
            TaskStatus::Blocked,
            "dependent must be `blocked` after the edge lands",
        ),
        other => panic!("expected chore/task, got {other:?}"),
    }
    let reaped = reaped.expect("blocking a running dependent must report the cancelled execution");
    assert_eq!(
        reaped.id, execution.id,
        "the reaped execution must be the one that was live"
    );
    assert_eq!(
        reaped.status,
        ExecutionStatus::Cancelled,
        "the live execution must be cancelled in the same transaction as the block",
    );
    assert!(
        reaped.finished_at.is_some(),
        "the cancelled execution must be stamped finished"
    );
    assert_eq!(
        db.get_execution(&execution.id).unwrap().status,
        ExecutionStatus::Cancelled,
        "the persisted execution row must be cancelled — no `blocked but executing` state",
    );
    assert!(
        db.get_live_execution_for_work_item(&dependent.id, "")
            .unwrap()
            .is_none(),
        "a blocked task must have no live execution",
    );

    let _ = std::fs::remove_file(path);
}

/// Companion to [`blocking_a_running_dependent_cancels_its_execution`]:
/// the block-cancel it exercises must also publish `ExecutionTerminal`
/// for the reaped execution, same as every other terminal-write producer.
#[tokio::test]
async fn blocking_a_running_dependent_publishes_execution_terminal() {
    let path = temp_db_path("block-running-dependent-publishes-terminal");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let prereq = create_test_chore_manual(&db, product.id.clone(), "Prereq");
    let dependent = create_test_chore(&db, product.id.clone(), "Already running dependent");

    let execution = create_ready_chore_execution(&db, dependent.id.clone());
    db.start_execution_run(
        &execution.id,
        "la-forge",
        "mono",
        "lease-1",
        "mono-agent-006",
        "/tmp/mono-agent-006",
    )
    .unwrap();

    let mut sub = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::ExecutionTerminal,
    ));

    let (_edge, reaped) = db
        .add_dependency_with_worker_reconcile(AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: prereq.id.clone(),
            relation: None,
        })
        .unwrap();
    let reaped = reaped.expect("blocking a running dependent must report the cancelled execution");

    let event = sub
        .recv()
        .await
        .expect("ExecutionTerminal published after the block-cancel");
    assert_eq!(
        event,
        Event::ExecutionTerminal {
            execution_id: reaped.id.clone(),
            task_id: dependent.id.clone(),
            host_id: "local".to_owned(),
            pool_claim: None,
        }
    );

    let _ = std::fs::remove_file(path);
}

#[test]
fn status_check_constraint_rejects_out_of_enum_values_on_both_tables() {
    let path = temp_db_path("status-check-constraint");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@github.com:test/repo.git"));
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "P".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let chore = create_test_chore(&db, product.id.clone(), "C");

    let conn = db.connect().unwrap();
    let project_err = conn
        .execute("UPDATE projects SET status = 'todo' WHERE id = ?1", [&project.id])
        .unwrap_err();
    assert!(
        project_err.to_string().to_lowercase().contains("constraint"),
        "expected a CHECK constraint violation, got: {project_err}"
    );

    let task_err = conn
        .execute("UPDATE tasks SET status = 'planned' WHERE id = ?1", [&chore.id])
        .unwrap_err();
    assert!(
        task_err.to_string().to_lowercase().contains("constraint"),
        "expected a CHECK constraint violation, got: {task_err}"
    );
    let _ = std::fs::remove_file(path);
}

/// For a resumed PR with a pre-run head, an applied PR proposal keeps only
/// its own live, active producer in the sweep; proposal existence alone is insufficient.
#[test]
fn resumed_bound_pr_detection_requires_own_applied_proposal_and_active_task() {
    let (_dir, path) = disk_db_path("bound-pr-sweep");
    let db = WorkDb::open(path).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Recorded PR");
    let ready = db
        .request_execution(RequestExecutionInput::builder().work_item_id(&chore.id).build())
        .unwrap();
    let (execution, _) = db
        .start_execution_run(&ready.id, "agent", "repo", "lease", "ws", "/workspaces/ws")
        .unwrap();
    db.set_execution_pr_head_before(&execution.id, "existing-pr-head")
        .unwrap();
    let other = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/7000' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    assert!(
        !db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution.id)
    );
    db.connect().unwrap().execute("INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at) VALUES ('sweep-proposal', ?1, ?2, 'pr_created', '{}', 'sweep', 'applied', '2026-01-01T00:00:00Z')", [&other.id, &chore.id]).unwrap();
    assert!(
        !db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution.id),
        "another execution's proposal must not qualify"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE worker_proposals SET execution_id = ?1, state = 'rejected' WHERE id = 'sweep-proposal'",
            [&execution.id],
        )
        .unwrap();
    assert!(
        !db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution.id),
        "non-applied proposals must not qualify"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE worker_proposals SET state = 'applied' WHERE id = 'sweep-proposal'",
            [],
        )
        .unwrap();
    assert!(
        db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution.id)
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
        .unwrap();
    assert!(
        !db.list_executions_pending_pr_detection()
            .unwrap()
            .contains(&execution.id),
        "a task that left active must not qualify"
    );
}
