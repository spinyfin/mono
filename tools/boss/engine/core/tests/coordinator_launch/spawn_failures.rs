//! Lease, repo-ensure, and pane-spawn failure handling: attention items,
//! dispatch-event stages, retry/backoff, and the requeue-vs-give-up branches.
//!
//! Shared fixtures live in [`super::helpers`].

use super::helpers::*;
use boss_engine_runtime::work::WorkDbTestCreators;
use boss_engine_test_support::log_capture;
use boss_work_db_fixtures::WorkDbFixtures;

/// Operators previously saw lease failures show up as a vague
/// "no slot available" because the engine swallowed the cube
/// stderr. The dispatcher now logs the full anyhow chain at
/// `tracing::error!` *before* `record_start_failure` writes its
/// own warn line, so the verbatim cube stderr lands in the
/// engine log. Stale-working-copy recovery is owned by cube
/// (cube PR #254); this test only pins the loud-logging
/// contract.
#[tokio::test]
async fn lease_failure_logs_cube_stderr_at_error_before_recording_failure() {
    let buffer = log_capture::install();
    let starting_offset = buffer.lock().len();

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        ..FakeCubeClient::default()
    });
    // No retries: go straight to permanent failure so the test does
    // not have to wait through exponential backoff delays.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    // Slice out only the bytes written after the test started so
    // we don't trip over events emitted by other parallel tests
    // sharing the same global subscriber.
    let captured = String::from_utf8_lossy(&buffer.lock()[starting_offset..]).to_string();
    let our_lines: Vec<&str> = captured.lines().filter(|line| line.contains(&execution_id)).collect();
    assert!(
        !our_lines.is_empty(),
        "expected captured log lines for execution {execution_id}, got nothing.\n\
             Full slice was:\n{captured}"
    );

    let error_idx = our_lines
        .iter()
        .position(|line| line.contains("ERROR") && line.contains("cube workspace lease attempt failed"))
        .unwrap_or_else(|| {
            panic!(
                "expected a tracing::error! log for the cube lease failure;\n\
                     captured lines for this execution were:\n{:#?}",
                our_lines
            )
        });
    let error_line = our_lines[error_idx];
    // The fake's lease error message *is* the simulated cube
    // stderr; the engine must surface it verbatim rather than
    // truncating or pattern-matching.
    assert!(
        error_line.contains("cube workspace lease failed"),
        "error log line must include the cube stderr verbatim, got:\n{error_line}"
    );

    let warn_idx = our_lines
        .iter()
        .position(|line| line.contains("WARN") && line.contains("recorded execution start failure"))
        .unwrap_or_else(|| {
            panic!(
                "expected a tracing::warn! log from record_start_failure;\n\
                     captured lines for this execution were:\n{:#?}",
                our_lines
            )
        });

    assert!(
        error_idx < warn_idx,
        "error log must precede record_start_failure's warn log; \
             got error at {error_idx}, warn at {warn_idx}.\n\
             Captured lines:\n{:#?}",
        our_lines
    );
}

/// Regression for the silent-release dispatch failure: when the
/// pane-spawn step inside `run_execution` fails — tmux session creation
/// failure, prompt composition error, runner panic, all surface
/// here as `Err(_)` from `ExecutionRunner::run_execution` — the
/// coordinator MUST raise a `WorkAttentionItem` AND emit a
/// structured `pane_spawned` error event. Before this fix
/// landed, the run flipped to `failed` and the lease was
/// released, but nothing surfaced to `bossctl agents list` or
/// the kanban view; operators had nothing to chase. The
/// `RecordingDispatchEventSink` below asserts the stage timeline
/// reaches `pane_spawned: error`; the `list_attention_items`
/// assertion proves the WorkAttentionItem made it to disk.
#[tokio::test]
async fn pane_spawn_failure_raises_attention_item_and_dispatch_event() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        record_admission_on_failure: true,
        work_db: Some(db.clone()),
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    assert!(
        db.driver_cli_refusals().unwrap().is_empty(),
        "launch refusal must trigger a fresh admission observation"
    );

    let failed = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        failed.last_error.as_deref(),
        Some("worker prompt failed"),
        "a local spawn failure must persist its cause on last_error",
    );

    // The execution went all the way through the lease + change creation.
    assert!(!cube.lease_calls.lock().await.is_empty());
    assert!(!cube.create_calls.lock().await.is_empty());
    // The lease is released after the pane-spawn failure — before
    // the fix, this release was the *only* observable signal that
    // anything went wrong.
    assert!(cube.release_calls.lock().await.iter().any(|id| id == "lease-1"));

    // Loud signal #1: the WorkAttentionItem is what surfaces in
    // the kanban "Attention" lane and through `ListAttentionItems`.
    // The failure is terminal and the card is demoted, so this execution
    // receives one durable attention item rather than silently re-spawning.
    let attention_items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !attention_items.is_empty(),
        "pane-spawn failure must raise at least one attention item; got nothing",
    );
    let first = &attention_items[0];
    assert_eq!(first.kind, "pane_spawn_failed");
    assert!(
        first.body_markdown.contains("worker pane never came up"),
        "attention body should describe the failure mode; got {:?}",
        first.body_markdown,
    );
    assert!(
        first.body_markdown.contains("worker prompt failed"),
        "attention body should include the original error; got {:?}",
        first.body_markdown,
    );

    let failed_execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        failed_execution.pre_start_failure_count, 1,
        "a spawn-config/pane failure happened before a worker became live and must increment the durable failure counter",
    );
    assert!(
        failed_execution
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("worker prompt failed")),
        "pane-spawn failure must persist the reason on the execution; got {:?}",
        failed_execution.last_error,
    );
    assert_eq!(
        failed_execution.transient_failure_count, 0,
        "a deterministic spawn refusal is not a transient worker failure",
    );

    // Loud signal #2: a structured `pane_spawned: error` event in
    // the dispatch stream, so external tooling can flag it
    // without scanning tracing logs.
    wait_for_dispatch_event(
        &recording,
        &execution_id,
        |event| event.stage == "status_transition" && event.details["to_status"] == "todo",
        "active-to-todo status_transition",
    )
    .await;
    let events = recording.events_for(&execution_id).await;
    let pane_event = events
        .iter()
        .find(|event| event.stage == "pane_spawned" && event.outcome == "error")
        .unwrap_or_else(|| panic!("expected a pane_spawned:error event for {execution_id}; got {events:#?}"));
    assert!(
        pane_event
            .error_message
            .as_deref()
            .is_some_and(|msg| msg.contains("worker prompt failed")),
        "pane_spawned event must include the underlying error; got {:?}",
        pane_event.error_message,
    );
    assert_eq!(pane_event.details["pre_start_failure_count"], 1);
    assert_eq!(pane_event.details["transient_failure_count"], 0);
    // The stage timeline before the failure should also be
    // visible — request_recorded, worker_claimed, cube stages,
    // run_started — so an operator can confirm dispatch did get
    // through every earlier handoff. `cube_workspace_lease_attempted`
    // sits between `cube_repo_ensured` and `cube_workspace_leased`
    // and pins what the engine asked cube to do (preferred
    // workspace, fallback policy) for diagnose visibility.
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();
    for expected in [
        "request_recorded",
        "worker_claimed",
        "cube_repo_ensured",
        "cube_workspace_lease_attempted",
        "cube_workspace_leased",
        "cube_change_created",
        "run_started",
        "pane_spawned",
        "status_transition",
    ] {
        assert!(
            stages.contains(&expected),
            "stage `{expected}` missing from dispatch timeline; got {stages:?}",
        );
    }
    let demote = events
        .iter()
        .find(|event| event.stage == "status_transition" && event.details["to_status"] == "todo")
        .unwrap_or_else(|| panic!("expected active-to-todo demotion event; got {events:#?}"));
    assert_eq!(demote.details["from_status"], "active");
    assert_eq!(demote.details["reason"], "pane_spawn_failure");
}

/// A local spawn refused because a blocking dialog was on screen must be
/// terminalized by the dispatcher, not the runner. The runner returns the
/// typed error while the execution is still live; this arm files the
/// attention item, stamps last_error, records the failure basis, and must
/// not fall into the double-fault "failed to record execution run failure"
/// path.
#[tokio::test]
async fn blocking_dialog_spawn_refusal_is_terminalized_by_the_dispatcher() {
    let buffer = log_capture::install();
    let starting_offset = buffer.lock().len();

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        fail_blocking_dialog: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let failed = db.get_execution(&execution_id).unwrap();
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("BlockingDialogOnScreen")),
        "dialog refusal must persist last_error; got {:?}",
        failed.last_error,
    );
    assert_eq!(failed.pre_start_failure_count, 1);

    let attention_items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        attention_items.iter().any(|item| item.kind == "pane_spawn_failed"),
        "dialog refusal must file pane_spawn_failed; got {attention_items:#?}",
    );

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

    let item = db.get_work_item(&chore.id).unwrap();
    match &item {
        WorkItem::Chore(task) | WorkItem::Task(task) => {
            assert_eq!(&task.status, &TaskStatus::Blocked);
            assert_eq!(task.blocked_reason.as_deref(), Some("worker_failed"));
        }
        other => panic!("expected chore, got {other:?}"),
    }

    wait_for_dispatch_event(
        &recording,
        &execution_id,
        |event| event.stage == "pane_spawned" && event.outcome == "error",
        "pane_spawned:error",
    )
    .await;
    let events = recording.events_for(&execution_id).await;
    assert!(
        !events
            .iter()
            .any(|event| event.stage == "status_transition" && event.details["to_status"] == "todo"),
        "a dialog refusal parks the task; it must not bounce to todo; got {events:#?}",
    );

    let captured = captured_lines_for(&buffer, starting_offset, &execution_id);
    assert!(
        !captured.contains("failed to record execution run failure"),
        "dispatcher must finish the live run instead of double-faulting; logs:\n{captured}"
    );
}

/// Coordinator persistence for a spawn that the runner refused because
/// no turn-start evidence arrived: the execution is `failed`, the
/// attention item is `pane_spawn_failed`, and the recorded reason names
/// the missing driver hook.
#[tokio::test]
async fn missing_turn_start_evidence_persists_pane_spawn_failed_status_and_reason() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let fail_source = boss_execution_contracts::SpawnConfirmationError::TurnDidNotStart {
        driver_name: "claude".to_owned(),
        run_id: "exec-silent-turn".to_owned(),
        timeout_secs: 45,
    };
    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        fail_source: Some(fail_source),
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let failed = db.get_execution(&execution_id).unwrap();
    assert_eq!(failed.status, ExecutionStatus::Failed);
    assert_eq!(failed.pre_start_failure_count, 1);

    let attention_items = db.list_attention_items(&execution_id).unwrap();
    let first = attention_items
        .first()
        .expect("missing turn-start evidence must raise pane_spawn_failed");
    assert_eq!(first.kind, "pane_spawn_failed");
    assert!(
        first.body_markdown.contains("no driver hook or session event"),
        "attention body must carry the turn-start reason; got {:?}",
        first.body_markdown,
    );
    assert!(
        first.body_markdown.contains("the driver started") && first.body_markdown.contains("the pane was reaped"),
        "confirmation failure must not claim the pane never came up; got {:?}",
        first.body_markdown,
    );

    let events = recording.events_for(&execution_id).await;
    let pane_event = events
        .iter()
        .find(|event| event.stage == "pane_spawned" && event.outcome == "error")
        .unwrap_or_else(|| panic!("expected pane_spawned:error for {execution_id}; got {events:#?}"));
    assert!(
        pane_event
            .error_message
            .as_deref()
            .is_some_and(|msg| msg.contains("no driver hook or session event")),
        "pane_spawned event must include the turn-start reason; got {:?}",
        pane_event.error_message,
    );
}

/// Coordinator persistence for a spawn that the runner refused because
/// the composer never became ready: the attention item is still
/// `pane_spawn_failed`, but the body must not claim the driver started.
#[tokio::test]
async fn composer_never_ready_persists_pane_spawn_failed_without_claiming_the_driver_started() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let fail_source = boss_execution_contracts::SpawnConfirmationError::ComposerNotReady {
        driver_name: "claude".to_owned(),
        run_id: "exec-missing-composer".to_owned(),
        timeout_secs: 20,
    };
    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        fail_source: Some(fail_source),
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let attention_items = db.list_attention_items(&execution_id).unwrap();
    let first = attention_items
        .first()
        .expect("composer-not-ready must raise pane_spawn_failed");
    assert_eq!(first.kind, "pane_spawn_failed");
    assert!(
        first.body_markdown.contains("composer never became ready"),
        "attention body must carry the composer-not-ready reason; got {:?}",
        first.body_markdown,
    );
    assert!(
        first
            .body_markdown
            .contains("spawn confirmation failed and the pane was reaped"),
        "composer timeout must use the neutral confirmation wording; got {:?}",
        first.body_markdown,
    );
    assert!(
        !first.body_markdown.contains("the driver started"),
        "composer timeout must not claim the driver started; got {:?}",
        first.body_markdown,
    );
    assert!(
        !first.body_markdown.contains("never came up"),
        "confirmation failure must not claim the pane never came up; got {:?}",
        first.body_markdown,
    );
}

/// Every pre-start failure, including stages without a stage-specific error
/// event, carries the error, attempt number and retry/permanent decision
/// in a `pre_start_failure` dispatch record.
#[tokio::test]
async fn pre_start_failure_is_recorded_in_the_dispatch_stream_with_its_decision() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_create: true,
        ..FakeCubeClient::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![Duration::ZERO])
        .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;
    wait_for_dispatch_event(
        &recording,
        &execution_id,
        |event| event.stage == "pre_start_failure" && event.details["decision"] == "permanent",
        "permanent pre_start_failure",
    )
    .await;

    let events = recording.events_for(&execution_id).await;
    let failures: Vec<_> = events
        .iter()
        .filter(|event| event.stage == "pre_start_failure")
        .collect();
    assert_eq!(failures.len(), 2, "{events:?}");
    for (event, attempt, decision) in [(failures[0], 1, "retry"), (failures[1], 2, "permanent")] {
        assert_eq!(event.outcome, "error");
        assert_eq!(event.work_item_id.as_deref(), Some(chore.id.as_str()));
        assert!(event.worker_id.is_some());
        assert!(
            event
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("cube change create failed")),
            "{event:?}"
        );
        assert_eq!(event.details["attention_kind"], "cube_change_create_failed");
        assert_eq!(event.details["attempt"], attempt);
        assert_eq!(event.details["max_attempts"], 2);
        assert_eq!(event.details["decision"], decision);
    }
    assert_eq!(failures[0].details["retry_delay_secs"], 0);
    assert!(failures[1].details["retry_delay_secs"].is_null());
    assert_eq!(db.get_execution(&execution_id).unwrap().pre_start_failure_count, 2);
}

/// Poll `recording` until an event for `execution_id` matches `predicate`,
/// returning it. Used by the spawn-abort tests below, which have to assert on
/// what is visible at a specific instant *while the cube release is still
/// parked* — a `wait_for_execution_status` would sail past that window,
/// because the whole point of the fix is that the failure is reported long
/// before the row is terminalized.
async fn wait_for_dispatch_event(
    recording: &boss_engine_runtime::dispatch_events::RecordingDispatchEventSink,
    execution_id: &str,
    predicate: impl Fn(&boss_engine_runtime::dispatch_events::DispatchEvent) -> bool,
    what: &str,
) -> boss_engine_runtime::dispatch_events::DispatchEvent {
    // Real recovery setup precedes spawn; allow its jj subprocesses to finish.
    for _ in 0..3000 {
        let events = recording.events_for(execution_id).await;
        if let Some(found) = events.iter().find(|event| predicate(event)) {
            return found.clone();
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "no {what} event for {execution_id}; got {:#?}",
        recording.events_for(execution_id).await
    );
}

/// Poll until `cube` has entered `release_workspace` for `lease_id`. The fake
/// records the call before parking on its gate, so this returning means the
/// release is in flight and being held open.
async fn wait_for_release_entered(cube: &FakeCubeClient, lease_id: &str) {
    // Release now verifies the recovery pointers through real jj.
    for _ in 0..3000 {
        if cube.release_calls.lock().await.iter().any(|id| id == lease_id) {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("cube release for `{lease_id}` was never entered");
}

/// Slice the shared log buffer from `offset` down to the lines mentioning
/// `needle` (an execution id), so a test's assertions are not polluted by the
/// other tests sharing the process-wide subscriber.
fn captured_lines_for(
    buffer: &boss_engine_test_support::log_capture::SharedBuffer,
    offset: usize,
    needle: &str,
) -> String {
    String::from_utf8_lossy(&buffer.lock()[offset..])
        .lines()
        .filter(|line| line.contains(needle))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The 2026-07-31 silent-abort regression, first half: when the spawn aborts
/// before any pane exists, the abort must be reported — in the log AND in the
/// dispatch stream — *before* the arm goes anywhere near the unbounded
/// `cube workspace release`.
///
/// The incident shape: a dispatch reached `run_started`, entered driver
/// teardown ~99 ms later, and then went silent for minutes because the only
/// rendering of the spawn error lived past a `cube workspace release` that was
/// taking 4-6 minutes. `bossctl dispatch diagnose` showed a timeline that
/// simply stopped at `run_started`, and no failure event existed to explain
/// why. The release being slow is a separately-filed problem and is
/// deliberately NOT what this test fixes: the gate here holds it open forever
/// on purpose, and the assertions all fire while it is still held.
#[tokio::test]
async fn spawn_abort_is_reported_before_the_cube_release_completes() {
    let buffer = log_capture::install();
    let starting_offset = buffer.lock().len();

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let gate = Arc::new(tokio::sync::Notify::new());
    let cube = Arc::new(
        FakeCubeClient {
            release_gate: Some(gate.clone()),
            ..FakeCubeClient::default()
        }
        .with_real_workspace(dir.path()),
    );
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();

    // Structured signal: a terminal `spawn_failed` stage carrying the full
    // error chain. `is_terminal_event` treats any `outcome=error` as terminal,
    // so `dispatch diagnose` now ends on a stage instead of trailing off.
    let event = wait_for_dispatch_event(
        &recording,
        &execution_id,
        |event| event.stage == "spawn_failed" && event.outcome == "error",
        "spawn_failed",
    )
    .await;
    assert!(
        event
            .error_message
            .as_deref()
            .is_some_and(|msg| msg.contains("worker prompt failed")),
        "spawn_failed must carry the spawn error; got {:?}",
        event.error_message,
    );
    assert!(
        event.details["run_id"].is_string(),
        "spawn_failed must carry the run_id; got {:?}",
        event.details,
    );

    // The release is held open, so nothing downstream of it has run: the row
    // is still `running` with its lease bound. That is precisely the state the
    // incident sat in for minutes — the difference is that the failure is now
    // already on record.
    wait_for_release_entered(cube.as_ref(), "lease-1").await;
    let mid_flight = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        mid_flight.status,
        ExecutionStatus::Running,
        "the row must still be mid-teardown when the abort is already reported — \
         otherwise this test is asserting nothing about ordering",
    );

    // Unstructured signal: the ERROR log naming the failing spawn, emitted at
    // the abort point rather than after the release.
    let our_lines = captured_lines_for(&buffer, starting_offset, &execution_id);
    assert!(
        our_lines.lines().any(|line| line.contains("ERROR")
            && line.contains("spawn aborted")
            && line.contains("worker prompt failed")),
        "expected an ERROR log naming the spawn error at the abort point; got:\n{our_lines}",
    );

    // Let the release finish; the pre-existing tail (attention item,
    // `pane_spawned: error`) is unchanged.
    gate.notify_one();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;
    let stages: Vec<String> = recording
        .events_for(&execution_id)
        .await
        .into_iter()
        .map(|event| event.stage)
        .collect();
    assert!(
        stages.contains(&"pane_spawned".to_owned()),
        "the existing pane_spawned:error event must still follow; got {stages:?}",
    );
}

/// The 2026-07-31 silent-abort regression, second half: the cancel race that
/// destroyed the evidence entirely.
///
/// Field sequence, reproduced here exactly: the spawn aborts, the arm blocks
/// in `cube workspace release`, an operator/cascade cancel lands during that
/// window, and `finish_execution_run` then rejects the terminalizing write
/// with "cannot finish a run from status `cancelled`". Every rendering of the
/// spawn error used to live in that write's success branch, so this path
/// produced a run whose abort cause reached no log and no event anywhere.
#[tokio::test]
async fn spawn_abort_survives_a_cancel_landing_during_the_cube_release() {
    let buffer = log_capture::install();
    let starting_offset = buffer.lock().len();

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let gate = Arc::new(tokio::sync::Notify::new());
    let cube = Arc::new(
        FakeCubeClient {
            release_gate: Some(gate.clone()),
            ..FakeCubeClient::default()
        }
        .with_real_workspace(dir.path()),
    );
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();

    wait_for_dispatch_event(
        &recording,
        &execution_id,
        |event| event.stage == "spawn_failed" && event.outcome == "error",
        "spawn_failed",
    )
    .await;
    wait_for_release_entered(cube.as_ref(), "lease-1").await;

    // The cancel lands mid-release, exactly as it did in the field.
    db.cancel_execution(&execution_id).unwrap();
    gate.notify_one();

    // `finish_execution_run` now rejects. The double-fault line must still
    // name the spawn error — it is the only tracing record of it left on this
    // path, because the `execution run failed` line lives in the branch that
    // never runs here.
    for _ in 0..200 {
        let lines = captured_lines_for(&buffer, starting_offset, &execution_id);
        if lines.lines().any(|line| {
            line.contains("failed to record execution run failure") && line.contains("worker prompt failed")
        }) {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let our_lines = captured_lines_for(&buffer, starting_offset, &execution_id);
    assert!(
        our_lines
            .lines()
            .any(|line| line.contains("failed to record execution run failure")),
        "expected the double-fault log line; got:\n{our_lines}",
    );
    assert!(
        our_lines.lines().any(|line| {
            line.contains("failed to record execution run failure") && line.contains("worker prompt failed")
        }),
        "the double-fault line must carry the original spawn error; got:\n{our_lines}",
    );

    // And the dispatch timeline still terminates on a stage. The
    // `pane_spawned: error` event is unreachable on this path (it is emitted
    // inside the rejected write's success branch) — `spawn_failed` is what
    // keeps `dispatch diagnose` from showing a timeline that just ends.
    let events = recording.events_for(&execution_id).await;
    let stages: Vec<&str> = events.iter().map(|event| event.stage.as_str()).collect();
    assert!(
        stages.contains(&"spawn_failed"),
        "spawn_failed must be present even when the terminalizing write is rejected; got {stages:?}",
    );
    assert!(
        !stages.contains(&"pane_spawned"),
        "this path must not reach pane_spawned — if it does, the test is no longer \
         exercising the double fault; got {stages:?}",
    );
    assert_eq!(
        events.last().map(|event| event.stage.as_str()),
        Some("spawn_failed"),
        "spawn_failed must be the terminal stage of the timeline; got {stages:?}",
    );

    // Emitting a TERMINAL `spawn_failed` this early is what takes this
    // execution off the dispatch-stream detectors: `is_terminal_event` marks
    // the timeline terminal, so `dispatch ghost-active` and the stage-stalled
    // detector stop reporting it from here on. That is only safe if the
    // row-level, DB-driven recovery still fires — so pin it rather than
    // assume it.
    //
    // `run_execution`'s own tail releases the pool claim unconditionally on
    // this path (`hold_slot_busy` is only ever set in the sibling `Ok`
    // branch, which the rejected write never reaches), and the cube lease was
    // already handed back before the write was attempted. `pool_claim_sweep`
    // is the backstop if that ever regresses, but it is not what these
    // assertions pin: a regression surfaces here, directly, as a claim that
    // never clears.
    let pool = coordinator.worker_pool();
    for _ in 0..200 {
        if pool.claimed_execution_ids().await.is_empty() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(
        pool.claimed_execution_ids().await.is_empty(),
        "the pool claim must be released even though the terminalizing write was rejected — \
         nothing on the dispatch stream is watching this execution any more",
    );
    let releases = cube.release_calls.lock().await.clone();
    assert!(
        releases.iter().any(|id| id == "lease-1"),
        "the cube lease must still be handed back on the double-fault path; releases: {releases:?}",
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(
        execution.status.is_terminal(),
        "the row must be terminal from the cancel that rejected the write, not left running; got {:?}",
        execution.status,
    );
}

/// A successful tmux spawn retains its slot and lease and remains tracked,
/// even when no app viewer is attached. Viewer failures are covered at the
/// spawn boundary; the coordinator sees an ordinary live worker outcome.
#[tokio::test]
async fn tmux_spawn_is_tracked_not_failed_or_duplicated() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        slot_id: Some(1),
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Running).await;

    // Tracked, not failed — the pane may be live and doing work.
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Running);
    // The lease is retained on the tracked row (a tmux worker
    // occupies the workspace) — clearing it would let the workspace
    // be re-leased out from under a live worker.
    assert_eq!(
        execution.cube_lease_id.as_deref(),
        Some("lease-1"),
        "the tracked tmux execution must keep its cube lease",
    );

    // No release-while-occupied: the coordinator must not hand the
    // workspace back to cube for a tmux spawn.
    let releases = cube.release_calls.lock().await.clone();
    assert!(
        !releases.iter().any(|id| id == "lease-1"),
        "cube lease must NOT be released for a tmux spawn; releases: {releases:?}",
    );

    // No duplicate dispatch: exactly one execution exists for the
    // chore. In the incident, the failed+demoted work item spawned a
    // second worker; keeping the run tracked (is_live) makes the
    // orphan-active sweep skip it, so no duplicate is created.
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(
        executions.len(),
        1,
        "a tmux spawn must not leave a duplicate execution behind; got {executions:#?}",
    );

    // The dispatch stream records a normal `pane_spawned: ok`, never a
    // `pane_spawned: error` — this was not a failure.
    let events = recording.events_for(&execution_id).await;
    assert!(
        events.iter().any(|e| e.stage == "pane_spawned" && e.outcome == "ok"),
        "expected a pane_spawned:ok event for the tmux spawn; got {events:#?}",
    );
    assert!(
        !events.iter().any(|e| e.stage == "pane_spawned" && e.outcome == "error"),
        "a tmux spawn must NOT emit a pane_spawned:error event; got {events:#?}",
    );
}

/// When a pane-spawn fails for an `automation_triage` execution, the
/// matching `automation_runs` row must be flipped from the scheduler's
/// pessimistic `failed_will_retry` to `failed_gave_up`. Without this,
/// a non-self-healing failure (e.g. invalid worker_id format) leaves
/// the Automations tab showing a pending retry that will never happen.
#[tokio::test]
async fn pane_spawn_failure_finalises_automation_run_to_failed_gave_up() {
    use boss_engine_runtime::work::{AutomationFireRecord, CreateAutomationInput};
    use boss_protocol::{AUTOMATION_OUTCOME_FAILED_GAVE_UP, AutomationTrigger};

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let automation = db
        .create_automation(CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Nightly check".to_owned(),
            repo_remote_url: None,
            trigger: AutomationTrigger::Schedule {
                cron: "0 2 * * *".to_owned(),
                timezone: "UTC".to_owned(),
            },
            standing_instruction: "audit the repo".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();

    // Create the triage execution that the scheduler would normally create.
    let triage_exec = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();

    // Record the automation run at the pessimistic `failed_will_retry`
    // that the scheduler stamps when it dispatches (schedule advanced).
    let scheduled_for: i64 = 1_000_000;
    db.record_automation_run_and_advance(
        AutomationFireRecord::builder()
            .automation_id(automation.id.clone())
            .scheduled_for(scheduled_for)
            .started_at(scheduled_for)
            .outcome(boss_protocol::AUTOMATION_OUTCOME_FAILED_WILL_RETRY)
            .triage_execution_id(triage_exec.id.clone())
            .build(),
    )
    .unwrap();

    // Confirm the run is `failed_will_retry` before we touch the coordinator.
    let run_before = db
        .automation_run_for_triage_execution(&triage_exec.id)
        .unwrap()
        .expect("automation run must exist");
    assert_eq!(
        run_before.outcome, "failed_will_retry",
        "precondition: scheduler stamps failed_will_retry on dispatch"
    );

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        ..FakeExecutionRunner::default()
    });
    let mut coord = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone());
    // Wire in a 1-slot automation pool so the triage execution gets
    // dispatched (it targets the automation pool, not the main pool).
    coord.set_automation_pool(WorkerPool::new_automation(1));
    let coordinator = Arc::new(coord);
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &triage_exec.id, ExecutionStatus::Failed).await;

    // The automation run must now show `failed_gave_up`, not `failed_will_retry`.
    let run_after = db
        .automation_run_for_triage_execution(&triage_exec.id)
        .unwrap()
        .expect("automation run must still exist");
    assert_eq!(
        run_after.outcome, AUTOMATION_OUTCOME_FAILED_GAVE_UP,
        "pane-spawn failure must finalize automation run to failed_gave_up; \
             got {:?} — the Automations tab would show a phantom pending retry",
        run_after.outcome,
    );
}

/// A `pr_review` spawn failure must NOT demote the work item back to
/// `todo`. The PrReview exception in the pane-spawn failure handler
/// skips `demote_active_work_item_to_todo` so the kanban card stays
/// in its current state (here: `active`, as it would be just after an
/// implementation run that produced a PR). The symmetrical chore path
/// (`pane_spawn_failure_raises_attention_item_and_dispatch_event`) DOES
/// demote — this test pins the carve-out in the opposite direction.
#[tokio::test]
async fn pane_spawn_failure_for_pr_review_does_not_demote_work_item() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    // Create the chore with autostart=false so `rescan_active_dispatch`
    // never re-queues it after the PrReview execution fails. Only the
    // PrReview execution we inject below reaches the dispatcher.
    let chore = create_test_chore_manual(&db, product.id.clone(), "Reviewed chore");

    // Simulate the post-implementation state: the chore is `active`
    // (auto-advanced by `start_execution_run` when the implementation
    // run began) and a PrReview execution was just enqueued by the
    // completion handler. `autostart = 0` is already set, so the
    // rescan sweep skips this chore even after the review pool frees up.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', updated_at = '1' WHERE id = ?1",
            rusqlite::params![chore.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_executions
                   (id, work_item_id, kind, status, repo_remote_url, priority, created_at)
                 VALUES (?1, ?2, ?3, 'ready', ?4, 0, '1')",
            rusqlite::params![
                "exec-pr-review-1",
                chore.id,
                EXECUTION_KIND_PR_REVIEW,
                "git@github.com:spinyfin/mono.git"
            ],
        )
        .unwrap();
    }

    let cube = Arc::new(FakeCubeClient::default());
    // fail=true simulates the pane-spawn failure path (tmux session creation
    // error, prompt composition failure, etc.) for the pr_review
    // execution. The coordinator must NOT call demote_active_work_item_to_todo.
    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        ..FakeExecutionRunner::default()
    });
    // The coordinator already has a review pool (DEFAULT_REVIEW_POOL_SIZE
    // slots) by default — no extra setup needed; the PrReview execution
    // routes there automatically.
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        runner.clone(),
    ));
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), "exec-pr-review-1", ExecutionStatus::Failed).await;

    let item = db.get_work_item(&chore.id).unwrap();
    let status = match item {
        WorkItem::Chore(t) | WorkItem::Task(t) => t.status,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_ne!(
        status,
        TaskStatus::Todo,
        "pr_review spawn failure must not demote the work item to `todo`; \
             got `{status}` — the skip-demote guard for pr_review is absent or broken",
    );
}

/// The automation-dispatch consistency fix (the engine/app slot-occupancy-disagreement incident,
/// 2026-07-15): a `SlotBusy` app rejection means the engine and the
/// app disagree about a slot's occupancy — it is an engine-side
/// infrastructure issue, not a genuine dispatch failure of the task
/// itself. On `SlotBusy` the coordinator must NOT demote the work
/// item back to `todo` (which would require a human to notice and
/// manually re-drag the card) and must NOT hand the offending slot
/// straight back to the free pool (which would just let the very
/// next dispatch pass re-select it and repeat the rejection). Instead
/// the item stays `active`, a fresh `ready` execution is queued via
/// the ordinary `rescan_active_dispatch_after_release` path, and the
/// bad slot is left claimed (for `pool_claim_sweep` to reclaim once
/// its grace period passes) — exactly the "stays in Doing, dispatches
/// on the next free slot" behavior a plain pool-exhaustion wait gets.
#[tokio::test]
async fn slot_busy_pane_spawn_failure_requeues_without_demoting_and_holds_slot() {
    let buffer = log_capture::install();
    let starting_offset = buffer.lock().len();

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();
    let first_execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        slot_busy: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        runner.clone(),
    ));
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &first_execution_id, ExecutionStatus::Failed).await;

    // Give the requeue's own kick a moment to land — the fresh `ready`
    // execution is created synchronously inside `run_execution`'s tail,
    // but dispatch of it happens on a follow-up scheduler pass.
    for _ in 0..50 {
        if db
            .list_executions(Some(&chore.id))
            .unwrap()
            .iter()
            .any(|e| e.id != first_execution_id)
        {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let item = db.get_work_item(&chore.id).unwrap();
    let status = match item {
        WorkItem::Chore(t) | WorkItem::Task(t) => t.status,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_ne!(
        status,
        TaskStatus::Todo,
        "slot-busy spawn failure must not demote the work item to `todo`; got `{status}`",
    );

    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert!(
        executions.iter().any(|e| e.id != first_execution_id),
        "slot-busy spawn failure must queue a fresh execution for redispatch; got {executions:#?}",
    );

    assert_eq!(
        coordinator.worker_pool().idle_count().await,
        0,
        "the slot-busy slot must be held (not freed) so the next dispatch pass doesn't \
             immediately re-select and repeat the rejection — pool_claim_sweep reclaims it later",
    );

    let failed = db.get_execution(&first_execution_id).unwrap();
    assert!(
        failed.last_error.as_deref().is_some_and(|err| !err.is_empty()),
        "SlotBusy pane-spawn failure must persist last_error even though it does not increment \
         the pre-start failure counter; got {:?}",
        failed.last_error,
    );

    // Reconciliation has already exhausted its stale-viewer retry. The
    // remaining conflict must be loud and retain its structured reason.
    let our_lines = captured_lines_for(&buffer, starting_offset, &first_execution_id);
    let abort_lines: Vec<&str> = our_lines
        .lines()
        .filter(|line| line.contains("spawn aborted"))
        .collect();
    assert!(
        !abort_lines.is_empty(),
        "a slot-busy abort must still be reported at the abort point; got:\n{our_lines}",
    );
    for line in &abort_lines {
        assert!(
            line.contains("ERROR") && !line.contains("WARN"),
            "an unreconciled slot-busy abort must be logged at ERROR; got:\n{line}",
        );
        assert!(
            line.contains("slot_busy=true"),
            "the abort line must carry `slot_busy=true` so the two classes stay filterable; got:\n{line}",
        );
    }
}

#[tokio::test]
async fn viewer_abort_failure_retains_the_workspace_and_records_the_reason() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Viewer conflict");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    let cube = Arc::new(FakeCubeClient::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        cube.clone(),
        Arc::new(FakeExecutionRunner {
            viewer_abort_failed: true,
            work_db: Some(db.clone()),
            ..FakeExecutionRunner::default()
        }),
    ));
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "unreaped worker must retain its workspace"
    );
    assert_eq!(
        coordinator.worker_pool().idle_count().await,
        1,
        "one slot stays held for the unreaped spawn; the other remains free"
    );
    let attention = db.list_attention_items(&execution_id).unwrap();
    assert!(
        attention
            .iter()
            .any(|item| item.body_markdown.contains("injected tmux teardown failure"))
    );
    let recovery = attention
        .iter()
        .find(|item| item.kind == boss_engine_runtime::coordinator::PANE_SPAWN_FAILED_ATTENTION_KIND)
        .unwrap();
    assert!(recovery.body_markdown.contains("intentionally retained"));
    assert!(recovery.body_markdown.contains("Manual recovery is required"));
    assert!(recovery.body_markdown.contains("release the retained cube lease"));
    assert!(recovery.body_markdown.contains("requeue the failed work item"));
    assert!(!recovery.body_markdown.contains("release failed"));

    for _ in 0..50 {
        if db
            .list_executions(Some(&chore.id))
            .unwrap()
            .iter()
            .any(|execution| execution.id != execution_id)
        {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(
        executions.len(),
        1,
        "unconfirmed teardown must not request a replacement execution; got {executions:#?}"
    );

    assert!(
        db.record_tmux_session_created_for_execution(&execution_id, "tok-unreaped", 4242)
            .unwrap(),
        "session confirmation is keyed by spawn token, not execution status"
    );
    {
        let conn = db.connect().unwrap();
        let epoch = boss_engine_utils::epoch_time::now_epoch_secs()
            - boss_engine_runtime::pool_claim_sweep::LEAK_GRACE_SECS
            - 5;
        conn.execute(
            "UPDATE work_executions SET finished_at = ?2 WHERE id = ?1",
            rusqlite::params![execution_id, epoch.to_string()],
        )
        .unwrap();
    }

    struct AllowViewerDetach;
    #[async_trait]
    impl boss_engine_runtime::pool_claim_sweep::WorkerViewerDetach for AllowViewerDetach {
        async fn confirm_process_torn_down(&self, _: &str) -> Result<(), String> {
            Err("test teardown refused".into())
        }

        async fn confirm_viewers_detached(&self, run_ids: &[String]) -> Vec<Result<(), String>> {
            run_ids.iter().map(|_| Ok(())).collect()
        }
    }

    let outcome = boss_engine_runtime::pool_claim_sweep::run_one_pass(
        db.as_ref(),
        &boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new(),
        coordinator.clone(),
        &boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new(),
        &AllowViewerDetach,
        &mut boss_engine_runtime::pool_claim_sweep::TeardownRetries::default(),
    )
    .await;
    assert_eq!(outcome.released, 0);
    assert_eq!(outcome.process_teardown_pending, 1);
    assert_eq!(
        coordinator.worker_pool().idle_count().await,
        1,
        "sweep must not release a claim whose process teardown is unconfirmed"
    );
}

/// Sibling of the above for the `automation_triage` execution kind,
/// whose synthetic "work item" is the automation itself (no `tasks`
/// row, so `rescan_active_dispatch` cannot requeue it). On `SlotBusy`
/// the coordinator must fire a fresh triage execution immediately —
/// mirroring `EngineTriageDispatcher::fire` — and re-point the
/// occurrence's `automation_runs` row at it with the scheduler's own
/// pessimistic `failed_will_retry` outcome, rather than giving up with
/// the terminal `failed_gave_up` a genuine (non-desync) spawn failure
/// gets (see `pane_spawn_failure_finalises_automation_run_to_failed_gave_up`).
#[tokio::test]
async fn slot_busy_pane_spawn_failure_requeues_automation_triage_instead_of_giving_up() {
    use boss_engine_runtime::work::{AutomationFireRecord, CreateAutomationInput};
    use boss_protocol::AutomationTrigger;

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let automation = db
        .create_automation(CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Nightly check".to_owned(),
            repo_remote_url: None,
            trigger: AutomationTrigger::Schedule {
                cron: "0 2 * * *".to_owned(),
                timezone: "UTC".to_owned(),
            },
            standing_instruction: "audit the repo".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();

    let triage_exec = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();

    let scheduled_for: i64 = 1_000_000;
    db.record_automation_run_and_advance(
        AutomationFireRecord::builder()
            .automation_id(automation.id.clone())
            .scheduled_for(scheduled_for)
            .started_at(scheduled_for)
            .outcome(boss_protocol::AUTOMATION_OUTCOME_FAILED_WILL_RETRY)
            .triage_execution_id(triage_exec.id.clone())
            .build(),
    )
    .unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        slot_busy: true,
        ..FakeExecutionRunner::default()
    });
    let mut coord = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone());
    coord.set_automation_pool(WorkerPool::new_automation(1));
    let coordinator = Arc::new(coord);
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &triage_exec.id, ExecutionStatus::Failed).await;

    // The automation run must now point at a NEW triage execution,
    // still `failed_will_retry` (not `failed_gave_up`) — a fresh
    // attempt was queued rather than the occurrence being abandoned.
    // The re-point happens in `run_execution`'s tail, after the DB
    // commit `wait_for_execution_status` observes, so poll briefly
    // for it to land instead of racing a single read.
    let mut run_after = db.list_automation_runs(&automation.id).unwrap().into_iter().next();
    for _ in 0..50 {
        if run_after
            .as_ref()
            .is_some_and(|r| r.triage_execution_id.as_deref() != Some(triage_exec.id.as_str()))
        {
            break;
        }
        sleep(Duration::from_millis(10)).await;
        run_after = db.list_automation_runs(&automation.id).unwrap().into_iter().next();
    }
    let run_after = run_after.expect("automation run must still exist");
    assert_ne!(
        run_after.triage_execution_id.as_deref(),
        Some(triage_exec.id.as_str()),
        "slot-busy failure must re-point the run at a fresh triage execution, not leave it on the failed one",
    );
    // With a 1-slot automation pool held busy by the just-failed
    // execution, the fresh retry execution this requeue created has
    // nowhere to dispatch yet — the drain correctly reports pool
    // exhaustion and marks it `pool_throttled` (the SAME "queued,
    // will dispatch when a slot frees" state a genuine full pool
    // gets). Either that or the scheduler's own initial
    // `failed_will_retry` stamp is acceptable here; what must NEVER
    // happen is the terminal `failed_gave_up` a real (non-desync)
    // spawn failure gets.
    assert_ne!(
        run_after.outcome,
        boss_protocol::AUTOMATION_OUTCOME_FAILED_GAVE_UP,
        "slot-busy failure must requeue, not give up; got {:?}",
        run_after.outcome,
    );
    assert!(
        matches!(run_after.outcome.as_str(), "failed_will_retry" | "pool_throttled"),
        "slot-busy failure must leave the run in a retryable (non-terminal) state; got {:?}",
        run_after.outcome,
    );

    // The new triage execution must actually exist and be dispatchable
    // (not itself already terminal).
    let new_execution_id = run_after
        .triage_execution_id
        .clone()
        .expect("requeued run must carry a triage_execution_id");
    assert_ne!(new_execution_id, triage_exec.id);
    let new_execution = db.get_execution(&new_execution_id).unwrap();
    assert_ne!(
        new_execution.status,
        ExecutionStatus::Failed,
        "the requeued triage execution must not itself be pre-failed",
    );
}

/// Regression for the automation-pool dispatch stall (2026-06-03):
/// an `automation_triage` execution must drive PAST `worker_claimed`
/// — through host selection and the cube repo-ensure handoff — to the
/// `cube_workspace_lease_attempted` stage, exactly like every other
/// pool. The original symptom was the execution sitting silently at
/// `worker_claimed` with no further dispatch event until the stall
/// watchdog reaped it ~30s later. This test pins that the
/// previously-silent gap now emits `host_selected:ok` and
/// `cube_repo_ensure_attempted`, and that the lease stage is reached.
#[tokio::test]
async fn automation_triage_execution_advances_past_worker_claimed_to_lease() {
    use boss_engine_runtime::work::CreateAutomationInput;
    use boss_protocol::AutomationTrigger;

    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let automation = db
        .create_automation(CreateAutomationInput {
            product_id: product.id.clone(),
            name: "Nightly check".to_owned(),
            repo_remote_url: None,
            trigger: AutomationTrigger::Schedule {
                cron: "0 2 * * *".to_owned(),
                timezone: "UTC".to_owned(),
            },
            standing_instruction: "audit the repo".to_owned(),
            open_task_limit: 1,
            catch_up_window_secs: None,
            enabled: true,
            created_via: None,
        })
        .unwrap();
    let triage_exec = db
        .create_automation_triage_execution(&automation.id, "git@github.com:spinyfin/mono.git")
        .unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner::default());
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let mut coord = ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
        .with_dispatch_events(recording.clone());
    // Wire a 1-slot automation pool so the triage execution (which
    // targets the automation pool, not the main pool) is dispatched.
    coord.set_automation_pool(WorkerPool::new_automation(1));
    let coordinator = Arc::new(coord);
    coordinator.kick();

    // Poll the dispatch stream directly rather than a specific
    // execution status: the contract under test is "advances to the
    // lease stage", independent of the final run state.
    let mut reached_lease = false;
    for _ in 0..200 {
        let events = recording.events_for(&triage_exec.id).await;
        if events.iter().any(|e| e.stage == "cube_workspace_lease_attempted") {
            reached_lease = true;
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let events = recording.events_for(&triage_exec.id).await;
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();
    assert!(
        reached_lease,
        "automation execution never reached `cube_workspace_lease_attempted` \
             (stalled at worker_claimed?); timeline was {stages:?}",
    );

    // The previously-silent claimed -> repo-ensure handoff now emits
    // explicit milestones.
    for expected in [
        "worker_claimed",
        "host_selected",
        "cube_repo_ensure_attempted",
        "cube_workspace_lease_attempted",
    ] {
        assert!(
            stages.contains(&expected),
            "automation execution must advance through `{expected}`; got {stages:?}",
        );
    }

    // Host selection resolved successfully — it did not fail out.
    let host_selected = events
        .iter()
        .find(|e| e.stage == "host_selected")
        .expect("host_selected event present");
    assert_eq!(
        host_selected.outcome, "ok",
        "automation host selection must succeed; got {host_selected:?}",
    );

    // The watchdog signature we are fixing must be absent.
    assert!(
        !stages.contains(&"stage_stalled"),
        "automation execution must not stall; got {stages:?}",
    );
}

/// Regression for the regular-pool dispatch stall: a
/// `revision_implementation` execution (main pool) must drive PAST
/// `worker_claimed` — through host selection and the cube repo-ensure
/// handoff — to `cube_workspace_lease_attempted`, exactly like the
/// automation pool. The original symptom was the three early-exit guards
/// in `schedule_execution` (redundant-spawn, chain-serializer,
/// gating-prereqs) returning `Err` without emitting any dispatch event,
/// so the timeline sat at `worker_claimed/ok` until the stall watchdog
/// fired ~30s later and the orphan sweep abandoned the execution.
#[tokio::test]
async fn revision_implementation_execution_advances_past_worker_claimed_to_lease() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    // Seed an automatically admitted implementation for the dispatch timeline.
    let chore = create_test_chore(&db, product.id.clone(), "Impl chore");
    let impl_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner::default());
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    coordinator.kick();

    // Poll the dispatch stream directly — the contract is "advances to
    // the lease stage", independent of the final run state.
    let mut reached_lease = false;
    for _ in 0..200 {
        let events = recording.events_for(&impl_exec.id).await;
        if events.iter().any(|e| e.stage == "cube_workspace_lease_attempted") {
            reached_lease = true;
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let events = recording.events_for(&impl_exec.id).await;
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();
    assert!(
        reached_lease,
        "revision_implementation execution never reached `cube_workspace_lease_attempted` \
             (stalled at worker_claimed?); timeline was {stages:?}",
    );

    // The previously-silent gap must now emit explicit milestones.
    for expected in [
        "worker_claimed",
        "host_selected",
        "cube_repo_ensure_attempted",
        "cube_workspace_lease_attempted",
    ] {
        assert!(
            stages.contains(&expected),
            "revision_implementation execution must advance through `{expected}`; got {stages:?}",
        );
    }

    // Host selection resolved successfully — it must not have failed out.
    let host_selected = events
        .iter()
        .find(|e| e.stage == "host_selected")
        .expect("host_selected event present");
    assert_eq!(
        host_selected.outcome, "ok",
        "revision_implementation host selection must succeed; got {host_selected:?}",
    );

    // The stall-watchdog signature we are fixing must be absent.
    assert!(
        !stages.contains(&"stage_stalled"),
        "revision_implementation execution must not stall; got {stages:?}",
    );
}

/// The `pane_spawned: ok` event must carry the resolved spawn
/// knobs (effort level, claude effort value, model) so
/// `bossctl dispatch diagnose <exec-id>` can answer "what did
/// this worker actually launch with" — design §Q2 ("surfaces the
/// chosen model, effort value, and level on the dispatch
/// instrumentation stream"). The fake runner reports a synthetic
/// `SpawnConfig`; this test pins that the coordinator forwards
/// it into the event's `details.spawn_config` field.
#[tokio::test]
async fn pane_spawned_event_carries_spawn_config_details() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("Trivial chore")
                .effort_level(boss_engine_runtime::work::EffortLevel::Trivial)
                .build(),
        )
        .unwrap();
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        slot_id: Some(1),
        spawn_config: Some(boss_engine_runtime::effort::SpawnConfig {
            effort_level: Some(boss_engine_runtime::work::EffortLevel::Trivial),
            reasoning: Some(boss_engine_runtime::work::ReasoningMode::Standard),
            effort_value: Some("low"),
            effort_source: boss_engine_runtime::effort::EffortResolutionSource::EffortLevel,
            model: "sonnet".to_owned(),
            model_source: boss_engine_runtime::effort::ModelResolutionSource::Reasoning,
            driver: boss_engine_runtime::effort::ENGINE_DEFAULT_DRIVER.to_owned(),
            driver_source: boss_engine_runtime::effort::DriverResolutionSource::EngineDefault,
            prompt_addendum: None,
            experiment_arms: Some(r#"{"batched_search":"treatment","ranged_reads":"control"}"#.to_owned()),
            matched_experiments: None,
            investigation_routing_qualifies: None,
        }),
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube, runner).with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Running).await;

    let events = recording.events_for(&execution_id).await;
    let pane_event = events
        .iter()
        .find(|event| event.stage == "pane_spawned" && event.outcome == "ok")
        .unwrap_or_else(|| panic!("expected pane_spawned:ok event for {execution_id}; got {events:#?}"));
    let spawn = pane_event.details.get("spawn_config").unwrap_or_else(|| {
        panic!(
            "pane_spawned event missing spawn_config in details: {:?}",
            pane_event.details
        )
    });
    assert_eq!(spawn["effort_level"], "trivial");
    assert_eq!(spawn["effort_value"], "low");
    assert_eq!(spawn["model"], "sonnet");
    assert_eq!(spawn["model_source"], "reasoning");
    assert_eq!(spawn["driver"], boss_engine_runtime::effort::ENGINE_DEFAULT_DRIVER);
    assert_eq!(spawn["driver_source"], "engine_default");
    assert_eq!(spawn["prompt_addendum_applied"], false);
    assert!(spawn.get("worker_output_channel").is_none());
    // The arm set rides the event as an object, so a diagnose verb can show
    // which arm of each experiment this launch ran under.
    assert_eq!(spawn["experiment_arms"]["batched_search"], "treatment");
    assert_eq!(spawn["experiment_arms"]["ranged_reads"], "control");
    // The same arm set is what the dispatch site stamped on the launch record.
    assert_eq!(
        db.stored_experiment_arms(&execution_id).unwrap(),
        boss_engine_runtime::work::StoredExperimentArms::Recorded(
            r#"{"batched_search":"treatment","ranged_reads":"control"}"#.to_owned()
        ),
    );
}

/// Cube lease failures also need the loud-failure contract: a
/// `WorkAttentionItem` AND a structured event. This pins both —
/// the older `lease_failure_logs_cube_stderr_at_error_before_recording_failure`
/// test only asserts the tracing log shape.
#[tokio::test]
async fn cube_lease_failure_raises_attention_item_and_dispatch_event() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        ..FakeCubeClient::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    // No retries: go straight to permanent failure so the test does
    // not have to wait through exponential backoff delays.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![])
        .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let attention_items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        attention_items.len(),
        1,
        "cube lease failure must raise exactly one attention item",
    );
    assert_eq!(attention_items[0].kind, "cube_workspace_lease_failed");
    assert!(attention_items[0].body_markdown.contains("cube workspace lease failed"));

    let events = recording.events_for(&execution_id).await;
    // The lease attempt event is emitted before the call, so the
    // timeline pins what the engine *intended* to do even when
    // cube refuses.
    let attempt_event = events
        .iter()
        .find(|event| event.stage == "cube_workspace_lease_attempted")
        .expect("cube_workspace_lease_attempted event missing");
    assert_eq!(attempt_event.outcome, "ok");
    assert_eq!(
        attempt_event.details.get("attempt").and_then(|v| v.as_u64()),
        Some(1),
        "first attempt event should carry attempt=1; got {:?}",
        attempt_event.details,
    );

    let lease_failed = events
        .iter()
        .find(|event| event.stage == "cube_workspace_lease_failed")
        .expect("cube_workspace_lease_failed event missing");
    assert_eq!(lease_failed.outcome, "error");
    assert!(
        lease_failed
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("cube workspace lease failed")),
        "lease_failed event must carry the verbatim cube error; got {:?}",
        lease_failed.error_message,
    );
    assert_eq!(
        lease_failed.details.get("reason").and_then(|v| v.as_str()),
        Some("cube_error"),
        "lease_failed event must classify reason; got {:?}",
        lease_failed.details,
    );

    // The success event must NOT be emitted, and the timeline
    // must NOT include later stages — dispatch bailed at the
    // lease step.
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();
    assert!(
        !stages.contains(&"cube_workspace_leased"),
        "cube_workspace_leased (success) must not appear when lease fails; got {stages:?}",
    );
    assert!(!stages.contains(&"cube_change_created"));
    assert!(!stages.contains(&"run_started"));
    assert!(!stages.contains(&"pane_spawned"));
}

/// An execution that fails during provisioning lists under its allocated
/// driver, with its failed status and last error.
#[tokio::test]
async fn provisioning_failure_lists_the_execution_under_its_allocated_driver() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    for cap in ["driver=kiro", "drivers-probed=true", "os=macos"] {
        boss_engine_test_support::insert_host_capability(&db, "local", cap, "auto");
    }
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Kiro admission");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some("kiro".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.reconcile_product_executions(&product.id).unwrap();

    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient {
                fail_lease: true,
                ..FakeCubeClient::default()
            }),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    assert_eq!(
        db.get_execution(&execution_id).unwrap().driver.as_deref(),
        Some("kiro"),
        "the allocated driver must be on the execution before provisioning"
    );
    // A queued execution can have a saved decision without an execution stamp.
    let saved = db.get_execution_driver_decision(&execution_id).unwrap().unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET driver=NULL, model=NULL WHERE id=?1",
            [&execution_id],
        )
        .unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    assert_eq!(db.get_execution_driver_decision(&execution_id).unwrap(), Some(saved));
    let listed = db
        .query_executions(
            &boss_protocol::ExecutionQuery::builder()
                .driver(vec!["kiro".into()])
                .build(),
        )
        .unwrap();
    let row = listed
        .rows
        .iter()
        .find(|row| row.id == execution_id)
        .unwrap_or_else(|| panic!("failed provisioning must list under --driver kiro; got {listed:#?}"));
    assert_eq!(row.status, "failed");
    assert_eq!(row.driver.as_deref(), Some("kiro"));
    assert!(
        row.last_error
            .as_deref()
            .is_some_and(|text| text.contains("cube workspace lease failed")),
        "listed row must carry the provisioning error; got {row:#?}",
    );
    let grouped = db
        .query_executions(
            &boss_protocol::ExecutionQuery::builder()
                .group_by(vec![boss_protocol::ExecutionQueryDimension::Driver])
                .build(),
        )
        .unwrap();
    assert!(
        grouped.groups.iter().any(|group| {
            group.keys.get("driver").and_then(|value| value.as_deref()) == Some("kiro") && group.count >= 1
        }),
        "--group-by driver must include the allocated kiro failure; got {grouped:#?}",
    );
}

/// The anaplian failure-mode A produced an opaque `reason: "cube_error"`
/// even though the engine held the real cause (cube granted the lease,
/// then a setup step exited non-zero). Pin that a typed `CubeCliError`
/// now propagates its exit code + stderr into the `cube_workspace_lease_failed`
/// event `details` so the failure is attributable in one read.
#[tokio::test]
async fn cube_lease_failure_surfaces_exit_code_and_stderr_in_details() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_lease_with_cube_cli_error: true,
        ..FakeCubeClient::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![])
        .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let events = recording.events_for(&execution_id).await;
    let lease_failed = events
        .iter()
        .find(|event| event.stage == "cube_workspace_lease_failed")
        .expect("cube_workspace_lease_failed event missing");
    // The structured exit code is now attributable without parsing.
    assert_eq!(
        lease_failed.details.get("cube_exit_code").and_then(|v| v.as_i64()),
        Some(1),
        "lease_failed must carry the cube exit code; got {:?}",
        lease_failed.details,
    );
    // The real cause (the setup-step stderr) rides the event, not just
    // the flattened error_message.
    assert!(
        lease_failed
            .details
            .get("cube_stderr")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.contains("copy-config-secrets")),
        "lease_failed must carry the cube stderr; got {:?}",
        lease_failed.details,
    );
    assert_eq!(
        lease_failed.details.get("cube_host").and_then(|v| v.as_str()),
        Some("anaplian"),
    );
    // The verbatim message is still preserved for humans.
    assert!(
        lease_failed
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("copy-config-secrets")),
    );
}

/// `cube repo ensure` failures used to be recorded as
/// `cube_repo_ensured` with `outcome=error` — a success-shaped stage
/// name with an error attached, which is exactly how the anaplian
/// incident's `command not found: cube` failure hid in plain sight in
/// `dispatch.jsonl` for 12 consecutive attempts. Pin that the failure
/// now emits its own terminal `cube_repo_ensure_failed:error` stage,
/// and that the success-shaped `cube_repo_ensured` stage never
/// appears at all when the ensure call fails.
#[tokio::test]
async fn cube_repo_ensure_failure_emits_dedicated_failed_stage() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let chore = create_test_chore(&db, product.id.clone(), "Ensure Failure");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_ensure: true,
        ..FakeCubeClient::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    // No retries: go straight to permanent failure so the test does
    // not have to wait through backoff delays.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![])
        .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let events = recording.events_for(&execution_id).await;
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();

    let failed_event = events
        .iter()
        .find(|event| event.stage == "cube_repo_ensure_failed")
        .unwrap_or_else(|| panic!("cube_repo_ensure_failed event missing; got {stages:?}"));
    assert_eq!(failed_event.outcome, "error");
    assert!(
        failed_event
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("cube repo ensure failed")),
        "failed event must carry the verbatim cube error; got {:?}",
        failed_event.error_message,
    );

    // The success-shaped stage must never appear for a failed attempt
    // — that ambiguity is exactly the bug this split fixes.
    assert!(
        !stages.contains(&"cube_repo_ensured"),
        "cube_repo_ensured (success-shaped) must not appear when ensure fails; got {stages:?}",
    );
    assert!(!stages.contains(&"cube_workspace_lease_attempted"));
    assert!(!stages.contains(&"run_started"));
    assert!(!stages.contains(&"pane_spawned"));
}

/// The "failing to start" vs. "waiting for a slot" ambiguity this
/// bounce closes: a chore whose lease keeps failing (e.g. the
/// `jj bookmark set pr/<n> … refusing to move backwards` incident)
/// must not be left silently looping — the loop is over, and the
/// operator must be able to see it's broken and why straight from
/// the kanban card (`dispatch_failed_reason` / `dispatch_failed_error`),
/// not just from a `WorkAttentionItem` a separate list call surfaces.
#[tokio::test]
async fn cube_lease_failure_bounces_work_item_to_backlog_with_error() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();
    assert!(
        match db.get_work_item(&chore.id).unwrap() {
            WorkItem::Chore(t) | WorkItem::Task(t) => t.autostart,
            other => panic!("expected chore, got {other:?}"),
        },
        "autostart must start true — otherwise the bounce assertion below is vacuous",
    );

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        ..FakeCubeClient::default()
    });
    // No retries: go straight to permanent failure.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(
        task.status.as_str(),
        "todo",
        "a chore that fails to start must bounce back to Backlog, not strand in Doing",
    );
    assert!(
        !task.autostart,
        "autostart must be cleared so the card renders as parked in Backlog, \
             not as a phantom \"waiting for a slot\" card",
    );
    assert_eq!(
        task.dispatch_failed_reason.as_deref(),
        Some("cube_workspace_lease_failed"),
        "the failure reason must be stamped on the task for the kanban card to render",
    );
    assert_eq!(
        task.dispatch_failed_error.as_deref(),
        Some("cube workspace lease failed"),
        "the underlying cube error must be stamped on the task, not just buried in an attention item",
    );
    assert!(task.dispatch_failed_at.is_some());

    // A deliberate retry (mirroring a kanban drag or `bossctl work
    // start`) must clear the stale error — the card shouldn't keep
    // showing last time's failure once a fresh attempt is under way.
    db.request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();
    let retried_task = match db.get_work_item(&chore.id).unwrap() {
        WorkItem::Chore(t) | WorkItem::Task(t) => t,
        other => panic!("expected chore, got {other:?}"),
    };
    assert_eq!(retried_task.dispatch_failed_reason, None);
    assert_eq!(retried_task.dispatch_failed_error, None);
    assert_eq!(retried_task.dispatch_failed_at, None);
}

/// Pre-start failures (cube lease error, cube ensure error, etc.) should
/// be retried automatically before surfacing to the operator.
///
/// This test uses zero-length backoff delays and a single retry slot so
/// it runs quickly. It verifies:
/// 1. A single pre-start failure resets the execution to `ready` (not
///    `failed`) and `pre_start_failure_count` is incremented.
/// 2. A second failure (after retry) permanently marks the execution
///    `failed` and surfaces an attention item.
/// 3. Only one execution row exists (no sibling rows).
#[tokio::test]
async fn pre_start_failure_retries_then_permanently_fails() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Retry Chore");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        ..FakeCubeClient::default()
    });
    // One retry (two attempts total), immediate backoff.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![Duration::ZERO]),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();

    coordinator.kick();
    // Wait for permanent failure — after 1 retry (2 total attempts)
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Failed);
    assert_eq!(
        execution.pre_start_failure_count, 2,
        "expected 2 pre-start failures (initial + 1 retry); got {}",
        execution.pre_start_failure_count
    );

    // Intermediate pre-start retries do not insert work_runs rows; only
    // the permanent failure leaves a single failed bookkeeping run.
    let runs = db.list_runs(&execution_id).unwrap();
    assert_eq!(
        runs.len(),
        1,
        "expected 1 permanent-fail run row (intermediate retries insert none); got {}",
        runs.len()
    );
    assert_eq!(runs[0].status, "failed");
    assert!(
        execution.last_error.as_deref().is_some_and(|err| !err.is_empty()),
        "permanent pre-start failure must persist the reason on the execution; got {:?}",
        execution.last_error,
    );
    let json = serde_json::to_value(&execution).unwrap();
    assert!(
        json["last_error"].as_str().is_some_and(|err| !err.is_empty()),
        "task-show JSON executions must include last_error; got {}",
        json["last_error"],
    );

    // Exactly one execution row — retries reuse the same row.
    let all_executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(
        all_executions.len(),
        1,
        "retries must not create sibling execution rows; got {}",
        all_executions.len()
    );

    // Permanent failure surfaces exactly one attention item.
    let attention_items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        attention_items.len(),
        1,
        "permanent pre-start failure must raise exactly one attention item"
    );
    assert_eq!(attention_items[0].kind, "cube_workspace_lease_failed");
}

/// Pre-start retry: when the FIRST attempt fails but a second succeeds,
/// the execution reaches `running` and only one execution row is created.
#[tokio::test]
async fn pre_start_failure_retries_and_succeeds_on_second_attempt() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Retry Then Succeed");
    db.reconcile_product_executions(&product.id).unwrap();

    // `lease_workspace_with_fallback` makes two `lease_workspace`
    // calls per dispatch attempt (primary + `any_free` fallback).
    // Fail both calls in the first attempt so the retry path
    // actually triggers; calls 3+ succeed.
    let cube = Arc::new(FakeCubeClient {
        fail_first_n_leases: 2,
        ..FakeCubeClient::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            // pending=true keeps the execution in `running` so we can
            // assert on it without racing against the WaitingHuman
            // transition.
            Arc::new(FakeExecutionRunner {
                pending: true,
                ..FakeExecutionRunner::default()
            }),
        )
        .with_pre_start_retry_delays(vec![Duration::ZERO]),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();

    coordinator.kick();
    // On the retry the lease succeeds → execution reaches `running`.
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Running).await;

    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Running);
    assert_eq!(
        execution.pre_start_failure_count, 1,
        "expected exactly 1 pre-start failure before the successful attempt; got {}",
        execution.pre_start_failure_count
    );

    // Intermediate pre-start retries insert no work_runs row — only the
    // successful start_execution_run does.
    let runs = db.list_runs(&execution_id).unwrap();
    assert_eq!(
        runs.len(),
        1,
        "expected only the active agent-session run after a retried pre-start; got {}",
        runs.len()
    );
    assert_eq!(runs[0].status, "active");

    // No attention items — the retry succeeded.
    let attention_items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        attention_items.is_empty(),
        "successful retry must not surface an attention item"
    );

    // Exactly one execution row.
    let all_executions = db.list_executions(Some(&chore.id)).unwrap();
    assert_eq!(all_executions.len(), 1);
}

/// When `preferred_workspace_id` is set and cube refuses that workspace,
/// the engine must NOT fall back to any other workspace — doing so would
/// silently lose state continuity (the resuming worker needs that specific
/// workspace). The dispatch must fail so the scheduler can retry with
/// the correct workspace later.
#[tokio::test]
async fn lease_failure_retries_clean_scratch_even_with_old_preference() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();
    db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .explicit_start(true)
            .preferred_workspace_id("mono-agent-003")
            .build(),
    )
    .unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        ..FakeCubeClient::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    // No retries: go straight to permanent failure to avoid backoff
    // delays and to keep the lease-call assertion at exactly 1.
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube.clone(),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![])
        .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

    // Exactly one cube lease invocation: the engine must not retry
    // with a different workspace when a preferred workspace is set.
    let calls = cube.lease_calls.lock().await;
    assert_eq!(
        calls.len(),
        2,
        "engine retries clean scratch independently of old preference; got {:?}",
        calls
    );
    assert!(calls.iter().all(|call| call.2.is_none() && !call.3));
    drop(calls);

    let events = recording.events_for(&execution_id).await;
    let stages: Vec<&str> = events.iter().map(|e| e.stage.as_str()).collect();

    let attempt_events: Vec<&boss_engine_runtime::dispatch_events::DispatchEvent> = events
        .iter()
        .filter(|e| e.stage == "cube_workspace_lease_attempted")
        .collect();
    assert_eq!(
        attempt_events.len(),
        2,
        "expected two clean lease attempts; got stages {stages:?}"
    );
    assert_eq!(
        attempt_events[0]
            .details
            .get("prefer_workspace_id")
            .and_then(|v| v.as_str()),
        None,
    );
    assert_eq!(
        attempt_events[0]
            .details
            .get("fallback_policy")
            .and_then(|v| v.as_str()),
        Some("any_free"),
        "workspace identity must not gate recovery",
    );

    // Execution must fail, not succeed on a different workspace.
    assert!(
        !stages.contains(&"cube_workspace_leased"),
        "cube_workspace_leased must not appear; engine must not land on a different workspace; got {stages:?}",
    );

    let attention_items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        attention_items.len(),
        1,
        "terminal lease failure must raise exactly one attention item",
    );
    assert_eq!(attention_items[0].kind, "cube_workspace_lease_failed");
}

// ── reconcile_workspace_recovery: cube first, patch second ────────────

/// A spawn abort preserves allocated identity and records its cause.
///
/// `work_executions.driver` is copied from the allocator as soon as it
/// picks a driver; `model` is frozen by `record_execution_launch_config`
/// only on the successful-spawn arm. A spawn abort therefore terminalizes
/// with the allocated driver and a NULL model. The abort's cause is
/// recorded and exposed through execution queries and attention items.
///
/// Both abort shapes are covered, because they are bookkept differently:
/// a genuine spawn failure increments `pre_start_failure_count`, while a
/// `SlotBusy` engine/app desync deliberately does not (it is not the
/// task's failure). Neither is allowed to skip the recorded reason.
#[tokio::test]
async fn a_spawn_abort_never_terminalizes_driverless_without_a_recorded_reason() {
    for (label, runner) in [
        (
            "generic spawn failure",
            FakeExecutionRunner {
                fail: true,
                ..FakeExecutionRunner::default()
            },
        ),
        (
            "slot-busy desync",
            FakeExecutionRunner {
                slot_busy: true,
                ..FakeExecutionRunner::default()
            },
        ),
    ] {
        let dir = tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        seed_local_claude_driver(&db);
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
        db.reconcile_product_executions(&product.id).unwrap();

        let coordinator = Arc::new(ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            Arc::new(runner),
        ));
        let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
        coordinator.kick();
        wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;

        let execution = db.get_execution(&execution_id).unwrap();
        assert!(
            execution.model.is_none(),
            "{label}: a spawn abort must not freeze a launch model it never launched with; \
             got model={:?}",
            execution.model,
        );
        assert_eq!(
            execution.driver.as_deref(),
            Some("claude"),
            "{label}: allocation must stamp the chosen driver before spawn so a pre-start \
             failure is still listed under that driver; got {:?}",
            execution.driver,
        );
        let listed = db
            .query_executions(
                &boss_protocol::ExecutionQuery::builder()
                    .driver(vec!["claude".into()])
                    .status(vec!["failed".into()])
                    .build(),
            )
            .unwrap();
        let row = listed
            .rows
            .iter()
            .find(|row| row.id == execution_id)
            .unwrap_or_else(|| panic!("{label}: failed spawn must list under --driver claude; got {listed:#?}"));
        assert_eq!(row.status, "failed");
        assert!(
            row.last_error.as_deref().is_some_and(|text| !text.trim().is_empty()),
            "{label}: listed row must carry the spawn error; got {row:#?}",
        );

        // Recorded: the terminal run row carries the abort's own error
        // chain, so the cause survives the process that produced it.
        let runs = db.list_runs(&execution_id).unwrap();
        assert!(
            runs.iter()
                .any(|run| run.error_text.as_deref().is_some_and(|text| !text.trim().is_empty())),
            "{label}: a pre-start terminal failure must record its cause on the run row; got {runs:#?}",
        );

        // Surfaced: the operator-visible attention item is what turns that
        // record into something anybody sees without reading the engine log.
        let attention_items = db.list_attention_items(&execution_id).unwrap();
        assert!(
            attention_items.iter().any(|item| item.kind == "pane_spawn_failed"),
            "{label}: a pre-start terminal failure must surface a pane_spawn_failed attention \
             item; got {attention_items:#?}",
        );
    }
}

/// A pane-spawn failure of a `PrReviewGuide` execution must fail the bound
/// attempt with the full anyhow cause chain (`{err:#}`), invalidate the
/// owning card (`notify_review_guide_pre_start_failure`), and paint
/// `Task.review_guide_error` / `ReviewGuideSummary.error`.
#[tokio::test]
async fn pane_spawn_failure_fails_review_guide_attempt_with_cause_chain() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let fixture = seed_review_guide_dispatch(&db);

    let runner = Arc::new(FakeExecutionRunner {
        fail: true,
        fail_message: Some("inner cause".to_owned()),
        fail_context: Some("outer label".to_owned()),
        ..FakeExecutionRunner::default()
    });
    let publisher = Arc::new(RecordingPublisher::default());
    let coordinator = Arc::new(
        ExecutionCoordinator::with_publisher(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            runner,
            publisher.clone(),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &fixture.execution_id, ExecutionStatus::Failed).await;
    wait_for_review_guide_failed(publisher.as_ref(), &fixture.product_id, &fixture.root_id).await;

    let failed = db.get_execution(&fixture.execution_id).unwrap();
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("inner cause") && err.contains("outer label")),
        "pane-spawn failure must persist the full cause chain on last_error; got {:?}",
        failed.last_error,
    );

    let status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM pr_review_guide_attempts WHERE id = ?1",
            [&fixture.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
    let stored: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT error FROM pr_review_guide_attempts WHERE id = ?1",
            [&fixture.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "The review guide worker could not be started");

    let summary = db
        .get_pr_review_guide_summary_for_root(&fixture.root_id)
        .unwrap()
        .unwrap();
    assert_eq!(summary.lifecycle, "failed");
    assert_eq!(
        summary.error.as_deref(),
        Some("The review guide worker could not be started")
    );

    let card = review_guide_root_card(db.as_ref(), &fixture.root_id);
    assert_eq!(card.review_guide_lifecycle.as_deref(), Some("failed"));
    assert_eq!(
        card.review_guide_error.as_deref(),
        Some("The review guide worker could not be started")
    );
}

/// `SlotBusy` on a `PrReviewGuide` execution still records `last_error` and
/// fails the bound attempt (it skips only the pre-start failure counter),
/// so the summary error is not empty.
#[tokio::test]
async fn slot_busy_pane_spawn_failure_fails_review_guide_attempt() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let fixture = seed_review_guide_dispatch(&db);

    let runner = Arc::new(FakeExecutionRunner {
        slot_busy: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            runner,
        )
        .with_pre_start_retry_delays(vec![]),
    );
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &fixture.execution_id, ExecutionStatus::Failed).await;

    let failed = db.get_execution(&fixture.execution_id).unwrap();
    assert!(
        failed.last_error.as_deref().is_some_and(|err| !err.is_empty()),
        "SlotBusy review-guide spawn failure must persist last_error; got {:?}",
        failed.last_error,
    );

    let status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM pr_review_guide_attempts WHERE id = ?1",
            [&fixture.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "failed");
    let stored: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT error FROM pr_review_guide_attempts WHERE id = ?1",
            [&fixture.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !stored.is_empty(),
        "bound attempt error must be non-empty after SlotBusy; got {stored:?}"
    );

    let summary = db
        .get_pr_review_guide_summary_for_root(&fixture.root_id)
        .unwrap()
        .unwrap();
    assert_eq!(summary.lifecycle, "failed");
    assert_eq!(
        summary.error.as_deref(),
        Some(stored.as_str()),
        "summary error must match the bound attempt error",
    );
}

/// `record_start_failure` must persist `{error:#}` so a chained cube-lease
/// error keeps its inner cause on `last_error`, while the bound attempt
/// stores a plain sentence.
#[tokio::test]
async fn cube_lease_failure_fails_review_guide_attempt_with_cause_chain() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let fixture = seed_review_guide_dispatch(&db);

    let cube = Arc::new(FakeCubeClient {
        fail_lease: true,
        fail_lease_inner: Some("inner cause".to_owned()),
        fail_lease_context: Some("outer label".to_owned()),
        ..FakeCubeClient::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube,
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &fixture.execution_id, ExecutionStatus::Failed).await;

    let failed = db.get_execution(&fixture.execution_id).unwrap();
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("inner cause") && err.contains("outer label")),
        "record_start_failure must persist the full cause chain on last_error; got {:?}",
        failed.last_error,
    );

    let stored: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT error FROM pr_review_guide_attempts WHERE id = ?1",
            [&fixture.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, "The review guide worker could not be started");

    let summary = db
        .get_pr_review_guide_summary_for_root(&fixture.root_id)
        .unwrap()
        .unwrap();
    assert_eq!(summary.lifecycle, "failed");
    assert_eq!(
        summary.error.as_deref(),
        Some("The review guide worker could not be started")
    );
}

/// A `--host` constraint whose requested host becomes ineligible must cancel
/// the review-guide execution with the full ineligibility cause, refresh the
/// owning card, and paint `Task.review_guide_error`.
#[tokio::test]
async fn requested_host_became_ineligible_fails_review_guide_card() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let fixture = seed_review_guide_dispatch(&db);
    let publisher = Arc::new(RecordingPublisher::default());
    let coordinator = Arc::new(
        ExecutionCoordinator::with_publisher(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            Arc::new(FakeExecutionRunner::default()),
            publisher.clone(),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    coordinator.mark_requested_host_for_test(&fixture.execution_id, "local".to_owned());
    db.set_host_enabled("local", false).unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &fixture.execution_id, ExecutionStatus::Cancelled).await;
    wait_for_review_guide_failed(publisher.as_ref(), &fixture.product_id, &fixture.root_id).await;

    let cancelled = db.get_execution(&fixture.execution_id).unwrap();
    assert!(
        cancelled
            .last_error
            .as_deref()
            .is_some_and(|err| { err.contains("requested host became ineligible") && err.contains("disabled") }),
        "host-ineligible cancel must persist the inner ineligibility cause on last_error; got {:?}",
        cancelled.last_error,
    );

    let card = review_guide_root_card(db.as_ref(), &fixture.root_id);
    assert_eq!(card.review_guide_lifecycle.as_deref(), Some("failed"));
    assert!(
        card.review_guide_error
            .as_deref()
            .is_some_and(|err| err.contains("disabled")),
        "Task.review_guide_error must carry the inner ineligibility cause; got {:?}",
        card.review_guide_error,
    );
}

struct ReviewGuideDispatchFixture {
    product_id: String,
    root_id: String,
    attempt_id: String,
    execution_id: String,
}

fn seed_review_guide_dispatch(db: &WorkDb) -> ReviewGuideDispatchFixture {
    boss_engine_test_support::insert_host_capability(db, "local", "driver=codex", "auto");
    let product_id = create_product(db);
    let root_id = create_test_chore_manual(db, product_id.clone(), "Review guide root").id;
    db.update_work_item(
        &root_id,
        WorkItemPatch {
            pr_url: Some("https://github.com/acme/widget/pull/9".to_owned()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET repo_remote_url = ?1 WHERE id = ?2",
            rusqlite::params!["https://github.com/acme/widget.git", root_id],
        )
        .unwrap();
    let (series_id, comparison_id) = seed_review_guide_series(db, &root_id);
    let attempt = db
        .create_pr_review_guide_attempt(&series_id, &comparison_id, "review-guide-v1")
        .unwrap();
    let execution = db
        .create_pr_review_guide_execution(&comparison_id, "https://github.com/acme/widget.git")
        .unwrap();
    db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
        .unwrap();
    ReviewGuideDispatchFixture {
        product_id,
        root_id,
        attempt_id: attempt.id,
        execution_id: execution.id,
    }
}

fn review_guide_root_card(db: &WorkDb, root_id: &str) -> boss_protocol::Task {
    match db.get_work_item(root_id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("expected root task/chore, got {other:?}"),
    }
}

async fn wait_for_review_guide_failed(publisher: &RecordingPublisher, product_id: &str, root_id: &str) {
    for _ in 0..100 {
        let events = publisher.events.lock().await;
        if events.iter().any(|(published_product, work_item_id, reason)| {
            published_product == product_id && work_item_id == root_id && reason == "review_guide_failed"
        }) {
            return;
        }
        drop(events);
        sleep(Duration::from_millis(10)).await;
    }
    let events = publisher.events.lock().await;
    panic!("expected publish_work_item_changed review_guide_failed for {root_id} on {product_id}, got {events:?}");
}

// ── pane-spawn precondition rejection: the three operator surfaces ──────

/// The precondition text the codex-driver spawn outage of 2026-08-06/07
/// left on `dispatch.jsonl` fifteen times over a day and a half without
/// producing a single operator-visible signal.
const INGRESS_PRECONDITION: &str = "/tmp/boss-test-missing/sessions is not a real directory";

/// Force the exact failure that outage produced — `prepare_progress_ingress`
/// refusing a root that is not a real directory — and pin all three surfaces
/// an operator actually reads:
///
/// 1. an attention item reachable **from the work item**, carrying the
///    underlying cause rather than a bare "spawn failed";
/// 2. `details.spawn_failure` on the `spawn_failed` dispatch event, which is
///    what `bossctl dispatch diagnose`'s SIG-I keys on;
/// 3. the run row's `error_text`, which is what `boss task show --json`
///    renders, carrying the flattened chain and not just its outermost
///    context.
///
/// Each was independently broken: the attention item was filed
/// execution-scoped and the work-item query only matched `work_item_id`; the
/// event carried the cause in prose only; and `error_text` was
/// `err.to_string()`, i.e. `spawning worker pane for run <id>` with the
/// entire cause discarded.
#[tokio::test]
async fn pane_spawn_precondition_failure_reaches_all_three_operator_surfaces() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        progress_ingress_failure: Some(INGRESS_PRECONDITION.to_owned()),
        ..FakeExecutionRunner::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution_id, ExecutionStatus::Failed).await;
    wait_for_spawn_dispatch_finished(&coordinator).await;

    // ── Surface 1: the work item's own attention list ───────────────────
    // This is `ListAttentionItemsForWorkItem` — `boss chore show` /
    // `boss task show --json`. Before the fix it returned nothing at all
    // for this failure class, because `finish_execution_run` files
    // execution-scoped rows by contract.
    let items = db.list_attention_items_for_work_item(&chore.id).unwrap();
    let spawn_item = items
        .iter()
        .find(|item| item.kind == "pane_spawn_failed")
        .unwrap_or_else(|| panic!("work item must surface the pane-spawn failure; got {items:#?}"));
    assert_eq!(spawn_item.status, "open");
    assert_eq!(
        spawn_item.execution_id.as_deref(),
        Some(execution_id.as_str()),
        "the item stays execution-scoped; only the work-item query had to learn to resolve through it",
    );
    assert!(
        spawn_item.body_markdown.contains(INGRESS_PRECONDITION),
        "the attention body must carry the underlying cause, not just 'spawn failed'; got {:?}",
        spawn_item.body_markdown,
    );
    assert!(
        spawn_item.body_markdown.contains("progress_ingress"),
        "the attention body must name the step that refused; got {:?}",
        spawn_item.body_markdown,
    );

    // ── Surface 2: the dispatch event's structured classification ───────
    let events = recording.events_for(&execution_id).await;
    let spawn_failed = events
        .iter()
        .find(|event| event.stage == "spawn_failed" && event.outcome == "error")
        .unwrap_or_else(|| panic!("expected a spawn_failed:error event; got {events:#?}"));
    assert_eq!(spawn_failed.details["spawn_failure"]["class"], "progress_ingress");
    assert_eq!(spawn_failed.details["spawn_failure"]["cause"], INGRESS_PRECONDITION);
    let pane_failed = events
        .iter()
        .find(|event| event.stage == "pane_spawned" && event.outcome == "error")
        .expect("spawn failure must also emit pane_spawned:error");
    assert_eq!(
        pane_failed.details["spawn_failure"],
        spawn_failed.details["spawn_failure"]
    );
    assert!(
        spawn_failed
            .error_message
            .as_deref()
            .is_some_and(|msg| msg.contains(INGRESS_PRECONDITION)),
        "the event's flattened chain must still carry the cause; got {:?}",
        spawn_failed.error_message,
    );

    // ── Surface 3: the run row's error_text ─────────────────────────────
    let runs = db.list_runs(&execution_id).unwrap();
    let failed_run = runs
        .iter()
        .find(|run| run.status == "failed")
        .unwrap_or_else(|| panic!("expected a failed run row; got {runs:#?}"));
    let error_text = failed_run
        .error_text
        .as_deref()
        .unwrap_or_else(|| panic!("failed run must record an error_text; got {failed_run:#?}"));
    assert!(
        error_text.contains("spawning worker pane for run"),
        "error_text must keep the outer context; got {error_text:?}",
    );
    assert!(
        error_text.contains(INGRESS_PRECONDITION),
        "error_text must carry the flattened cause, not just the outermost context; got {error_text:?}",
    );
}

/// A redispatch that fails to spawn identically is NOT evidence that the
/// previous pane-spawn failure is over — but the generic `WorkResumed`
/// evidence clause used to accept it, because `work_runs.started_at` is
/// stamped when the row is inserted, before the pane is ever asked for. That
/// is how fifteen consecutive failures kept clearing their own predecessor.
#[tokio::test]
async fn a_repeat_pane_spawn_failure_does_not_resolve_the_previous_signal() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();

    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        progress_ingress_failure: Some(INGRESS_PRECONDITION.to_owned()),
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        runner.clone(),
    ));

    let first = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &first, ExecutionStatus::Failed).await;
    wait_for_spawn_dispatch_finished(&coordinator).await;

    // The operator explicitly retries the item; the host precondition is
    // still broken, so it fails identically.
    let second = request_manual_execution(&db, chore.id.clone()).id;
    assert_ne!(second, first);
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &second, ExecutionStatus::Failed).await;
    wait_for_spawn_dispatch_finished(&coordinator).await;

    let outcome = db.reconcile_stale_attention_signals().unwrap();

    let items = db.list_attention_items_for_work_item(&chore.id).unwrap();
    let spawn_items: Vec<_> = items.iter().filter(|item| item.kind == "pane_spawn_failed").collect();
    assert_eq!(
        spawn_items.len(),
        2,
        "each failed spawn keeps its own row — recurrence must stay visible, not be collapsed; got {items:#?}",
    );
    assert!(
        spawn_items.iter().all(|item| item.status == "open"),
        "a redispatch that failed the same way is not evidence the condition ended \
         (reconcile outcome: {outcome:?}); got {spawn_items:#?}",
    );
}

async fn wait_for_spawn_dispatch_finished(coordinator: &ExecutionCoordinator) {
    // The failed row is committed before the item is parked and the slot is
    // released. A deliberate retry must wait for that entire dispatch to finish.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !coordinator.inflight_dispatches().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("failed spawn dispatch must finish cleanup");
}

mod review_recovery;
