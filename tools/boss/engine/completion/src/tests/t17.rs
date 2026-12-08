//! A stamped `run_done` declaration must reach a terminal write without the
//! worker doing anything further: transient DB failures, an inconclusive
//! GitHub answer after one, a lost retry task (recovered by the sweep) and a
//! failed `no-changes-needed` write are all retried to a terminal state.

use super::*;

const OWN_PR: &str = "https://github.com/spinyfin/mono/pull/1764";

fn own_branch(execution_id: &str) -> String {
    expected_branch_name(execution_id, &BranchNaming::BossExecPrefix, None)
}

fn flags_on(workspace: &Path) -> Arc<crate::feature_flags::FeatureFlagsStore> {
    Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.join("feature-flags.toml"),
    ))
}

fn task_row(db: &WorkDb, id: &str) -> boss_protocol::Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        other => panic!("expected a task row, got {other:?}"),
    }
}

fn stamp_delivered(db: &WorkDb, execution_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET run_done_outcome = 'delivered', run_done_declared_at = '1' WHERE id = ?1",
            rusqlite::params![execution_id],
        )
        .unwrap();
}

const FAIL_TERMINAL_WRITE: &str = "CREATE TRIGGER fail_finalize BEFORE UPDATE OF status ON work_executions
     WHEN NEW.status IN ('completed', 'failed')
     BEGIN SELECT RAISE(ABORT, 'database is locked'); END;";

/// Detector that parks every lookup until released, holding one finalize
/// in flight.
struct GatedPrDetector {
    inner: Arc<StubPrDetector>,
    entered: std::sync::atomic::AtomicUsize,
    release: tokio::sync::Notify,
}

#[async_trait]
impl PrDetector for GatedPrDetector {
    async fn detect_pr(&self, repo_remote_url: &str, expected_branch: &str) -> Result<PrStatus> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.release.notified().await;
        self.inner.detect_pr(repo_remote_url, expected_branch).await
    }
}

/// A non-transient failure of the terminalizing write keeps the run live and
/// retrying; once it clears the run ends finalized with its slot released.
#[tokio::test]
async fn delivered_finalize_retries_a_failing_write_until_it_commits() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    stamp_delivered(&db, &execution_id);
    db.connect().unwrap().execute_batch(FAIL_TERMINAL_WRITE).unwrap();
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(OWN_PR)));
    let handler = Arc::new(handler.with_branch_verifier(StubBranchVerifier::ok(&own_branch(&execution_id))));

    let first = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert_eq!(first, StopOutcome::DbError);
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());

    let retrying = tokio::spawn({
        let handler = Arc::clone(&handler);
        let execution_id = execution_id.clone();
        async move {
            handler
                .finalize_declared_run_done_until_resolved(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!retrying.is_finished(), "still failing, so still retrying");
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_finalize;")
        .unwrap();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), retrying)
        .await
        .expect("retry commits once the failure clears")
        .unwrap();
    assert!(
        matches!(outcome, StopOutcome::PrDetected { ref pr_url } if pr_url == OWN_PR),
        "{outcome:?}"
    );
    let task = task_row(&db, &chore_id);
    assert_eq!(task.pr_url.as_deref(), Some(OWN_PR));
    assert_ne!(task.status, TaskStatus::Todo, "{task:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

/// A genuine SQLITE_BUSY (another connection holds the write lock past the
/// busy timeout) is retried and the run ends finalized once it is released.
#[tokio::test]
async fn delivered_finalize_survives_a_genuine_sqlite_busy() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    stamp_delivered(&db, &execution_id);
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(OWN_PR)));
    let handler = Arc::new(handler.with_branch_verifier(StubBranchVerifier::ok(&own_branch(&execution_id))));

    let path = db.path().to_path_buf();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        locked_tx.send(()).unwrap();
        // Longer than the engine's 5s busy timeout, so the first attempt fails.
        std::thread::sleep(std::time::Duration::from_millis(5500));
        conn.execute_batch("ROLLBACK").unwrap();
    });
    locked_rx.recv().unwrap();

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        handler.finalize_declared_run_done_until_resolved(&execution_id, boss_protocol::RunDoneOutcome::Delivered),
    )
    .await
    .expect("finalize resolves once the lock is released");
    holder.join().unwrap();
    assert!(
        matches!(outcome, StopOutcome::PrDetected { ref pr_url } if pr_url == OWN_PR),
        "{outcome:?}"
    );
    assert_eq!(task_row(&db, &chore_id).pr_url.as_deref(), Some(OWN_PR));
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

/// After a DB failure, a transient GitHub failure on the next attempt must
/// not end the retry: ownership is kept until a terminal commit.
#[tokio::test]
async fn retry_outlives_a_transient_pr_resolution_failure_after_a_db_failure() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    stamp_delivered(&db, &execution_id);
    db.connect().unwrap().execute_batch(FAIL_TERMINAL_WRITE).unwrap();
    let detector = StubPrDetector::ok(Some(OWN_PR));
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), detector.clone());
    let handler = Arc::new(handler.with_branch_verifier(StubBranchVerifier::ok(&own_branch(&execution_id))));

    let retrying = tokio::spawn({
        let handler = Arc::clone(&handler);
        let execution_id = execution_id.clone();
        async move {
            handler
                .finalize_declared_run_done_until_resolved(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    // The DB recovers, but GitHub now cannot answer.
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_finalize;")
        .unwrap();
    detector.set_error("gh: connect: network is unreachable").await;
    tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
    assert!(!retrying.is_finished(), "a DetectorFailed attempt is not a resolution");
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());

    detector.set_result(PrStatus::Fresh { url: OWN_PR.to_owned() }).await;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), retrying)
        .await
        .expect("retry commits once GitHub answers")
        .unwrap();
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

/// A stamped declaration whose retry task was lost (engine restart, panic) is
/// recovered by the durable sweep run against a freshly built handler.
#[tokio::test]
async fn sweep_finalizes_a_stamped_declaration_after_handler_recreation() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    report_pr_created(&db, &execution_id, OWN_PR);
    stamp_delivered(&db, &execution_id);
    // A declaration made moments ago is left to the submission path.
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(Some(OWN_PR)));
    let handler = handler
        .with_branch_verifier(StubBranchVerifier::ok(&own_branch(&execution_id)))
        .with_feature_flags(flags_on(workspace.path()));
    assert_eq!(
        handler.sweep_pending_finalizes(0).await,
        PendingFinalizeSweepOutcome::default(),
        "a declaration newer than the cutoff is not swept"
    );
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());

    let outcome = handler.sweep_pending_finalizes(i64::MAX).await;
    assert_eq!(outcome.finalized, 1, "{outcome:?}");
    assert_eq!(task_row(&db, &chore_id).pr_url.as_deref(), Some(OWN_PR));
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
    assert_eq!(
        handler.sweep_pending_finalizes(i64::MAX).await,
        PendingFinalizeSweepOutcome::default(),
        "a terminal execution is not swept again"
    );
}

/// A failed `no-changes-needed` terminal write at the Stop boundary is
/// retained and retried by the sweep with no further worker event.
#[tokio::test]
async fn failed_no_op_completion_write_is_retried_without_another_worker_event() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    crate::test_support::declare_no_changes_needed(&db, &execution_id);
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_feature_flags(flags_on(workspace.path()));
    db.connect().unwrap().execute_batch(FAIL_TERMINAL_WRITE).unwrap();

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::DbError, "{outcome:?}");
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());

    let pass = handler.sweep_pending_finalizes(i64::MAX).await;
    assert_eq!(pass.no_ops_still_pending, 1, "{pass:?}");
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());

    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_finalize;")
        .unwrap();
    let pass = handler.sweep_pending_finalizes(i64::MAX).await;
    assert_eq!(pass.no_ops_finalized, 1, "{pass:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(cube.release_calls.lock().await.as_slice(), ["lease-1"]);
    assert_eq!(
        handler.sweep_pending_finalizes(i64::MAX).await,
        PendingFinalizeSweepOutcome::default(),
        "nothing left pending once the no-op committed"
    );
}

/// A turn-end arriving while a real finalize is in flight waits for it, then
/// runs against the resolved state instead of racing it.
#[tokio::test]
async fn turn_end_during_an_in_flight_finalize_waits_and_sees_the_terminal_state() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    stamp_delivered(&db, &execution_id);
    let gated = Arc::new(GatedPrDetector {
        inner: StubPrDetector::ok(Some(OWN_PR)),
        entered: Default::default(),
        release: tokio::sync::Notify::new(),
    });
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), gated.clone());
    let handler = Arc::new(handler.with_branch_verifier(StubBranchVerifier::ok(&own_branch(&execution_id))));

    let finalize = tokio::spawn({
        let handler = Arc::clone(&handler);
        let execution_id = execution_id.clone();
        async move {
            handler
                .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
                .await
        }
    });
    while gated.entered.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    let stop = tokio::spawn({
        let handler = Arc::clone(&handler);
        let execution_id = execution_id.clone();
        async move { handler.on_stop(&execution_id).await }
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(!stop.is_finished(), "the turn-end must wait for the in-flight finalize");
    assert_eq!(
        gated.entered.load(Ordering::SeqCst),
        1,
        "the turn-end ran inside the finalize"
    );

    gated.release.notify_one();
    let finalized = finalize.await.unwrap();
    assert!(matches!(finalized, StopOutcome::PrDetected { .. }), "{finalized:?}");
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), stop)
        .await
        .expect("turn-end handled once the finalize resolves")
        .unwrap();
    assert_eq!(stopped, StopOutcome::AlreadyTerminal);
    assert_eq!(
        cube.release_calls.lock().await.as_slice(),
        ["lease-1"],
        "released exactly once"
    );
}

fn item_snapshot(db: &WorkDb, id: &str) -> Vec<Option<String>> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT status, CAST(autostart AS TEXT), dispatch_failed_reason, dispatch_failed_error,
                    dispatch_failed_at, updated_at, description, pr_url FROM tasks WHERE id = ?1",
            [id],
            |row| (0..8).map(|i| row.get::<_, Option<String>>(i)).collect(),
        )
        .unwrap()
}

/// A stuck item carrying dispatch-failure evidence, with a started
/// `progression` execution bound to it.
fn stuck_item_with_started_progression(dir: &Path) -> (Arc<WorkDb>, String, crate::work::WorkExecution) {
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.join("boss.db")).unwrap());
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let chore = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "stuck item");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'todo', autostart = 1, dispatch_failed_reason = 'cube_workspace_lease_failed',
                    dispatch_failed_error = 'lease boom', dispatch_failed_at = '2026-11-01T00:00:00Z'
             WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(boss_protocol::ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_progression_run_on_local_host(
        &execution.id,
        "progression-1",
        "/tmp/boss-progression-scratch/t17",
        true,
    )
    .unwrap();
    (db, chore.id, execution)
}

#[tokio::test]
async fn a_progression_stop_without_a_declaration_fails_the_run_as_no_disposition_and_leaves_the_item_alone() {
    // A progression run holds no lease and no checkout. Its Stop must finalize
    // the execution and release the pane only: no PR detection, no nudge, no
    // cube call, and — above all — no change to the item it was sent to inspect.
    // A run that ended its turn without declaring how it ended has no disposition,
    // so it is a failed run (counted toward the infrastructure-failure cap), not a
    // completed one.
    let dir = tempdir().unwrap();
    let (db, chore_id, execution) = stuck_item_with_started_progression(dir.path());
    // The item's pre-existing stale-worker evidence must survive the Stop's
    // production teardown path.
    db.upsert_external_tracker_attention(&chore_id, "stale_worker", "stuck item", "pre-existing")
        .unwrap();
    let before = item_snapshot(&db, &chore_id);

    // A detector that would bind a PR if the progression run reached PR detection.
    let TestHarness {
        handler, cube, pane, ..
    } = TestHarness::new(
        db.clone(),
        StubPrDetector::ok(Some("https://github.com/spinyfin/mono/pull/1")),
    );
    let outcome = handler.on_stop(&execution.id).await;

    assert!(matches!(outcome, StopOutcome::Progression), "got {outcome:?}");
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Failed);
    let (run_status, error_text): (String, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, error_text FROM work_runs WHERE execution_id = ?1",
            [&execution.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(run_status, "failed");
    assert_eq!(error_text.as_deref(), Some("no disposition"));
    assert_eq!(db.progression_disposition(&execution.id).unwrap(), None);
    assert_eq!(pane.calls.lock().await.as_slice(), [execution.id.as_str()]);
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "no lease was held, so none is released"
    );
    assert_eq!(
        item_snapshot(&db, &chore_id),
        before,
        "the stuck item is untouched by the run ending"
    );
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .iter()
            .any(|item| item.kind == "stale_worker" && item.status == "open"),
        "the item's stale_worker attention stays open"
    );
}

/// Declare `done` for a progression run through the real submission path (the
/// proposal row, the disposition), as `boss propose done` does.
fn declare_progression_done(
    db: &WorkDb,
    execution_id: &str,
    payload: serde_json::Value,
) -> boss_protocol::WorkerProposal {
    use boss_engine_proposal_validation::{derive_idempotency_key, validate_payload};
    let execution = db.get_execution(execution_id).unwrap();
    let kind = boss_protocol::ProposalKind::RunDone;
    let validated = validate_payload(kind, &payload).expect("done payload validates");
    let key = derive_idempotency_key(execution_id, kind, &validated.canonical_json);
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id,
        work_item_id: &execution.work_item_id,
        kind,
        payload_json: &validated.canonical_json,
        idempotency_key: &key,
    })
    .unwrap()
    .expect("done submission accepted")
    .proposal
}

#[tokio::test]
async fn a_declared_progression_run_completes_at_submission_and_never_looks_for_a_pr() {
    // `delivered` and `no-changes-needed` both finish the run when the declaration
    // lands (a no-op is not deferred to the driver's Stop, which has no command
    // evidence to add for a run that holds no checkout), with the disposition the
    // declaration earned and no PR resolution.
    for (outcome, disposition) in [
        ("delivered", boss_protocol::ProgressionDisposition::Progressed),
        ("no_changes_needed", boss_protocol::ProgressionDisposition::NoAction),
    ] {
        let dir = tempdir().unwrap();
        let (db, chore_id, execution) = stuck_item_with_started_progression(dir.path());
        let before = item_snapshot(&db, &chore_id);
        let proposal = declare_progression_done(
            &db,
            &execution.id,
            serde_json::json!({"outcome": outcome, "summary": "Looked at it."}),
        );
        assert_eq!(proposal.state, boss_protocol::ProposalState::Applied);
        let detector = StubPrDetector::ok(Some("https://github.com/spinyfin/mono/pull/1"));
        let TestHarness { handler, pane, .. } = TestHarness::new(db.clone(), detector.clone());

        let run_outcome = handler
            .finalize_declared_run_done(
                &execution.id,
                if outcome == "delivered" {
                    boss_protocol::RunDoneOutcome::Delivered
                } else {
                    boss_protocol::RunDoneOutcome::NoChangesNeeded
                },
            )
            .await;

        assert!(
            matches!(run_outcome, StopOutcome::Progression),
            "{outcome}: {run_outcome:?}"
        );
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Completed,
            "{outcome}"
        );
        assert_eq!(
            db.progression_disposition(&execution.id).unwrap(),
            Some(disposition),
            "{outcome}"
        );
        assert!(
            detector.calls.lock().unwrap().is_empty(),
            "{outcome}: no PR lookup for a run with no branch"
        );
        assert_eq!(
            item_snapshot(&db, &chore_id),
            before,
            "{outcome}: the item is untouched"
        );
        assert_eq!(pane.calls.lock().await.as_slice(), [execution.id.as_str()]);
        // A late Stop finds a finished run.
        assert!(matches!(
            handler
                .finalize_declared_run_done(&execution.id, boss_protocol::RunDoneOutcome::Delivered)
                .await,
            StopOutcome::AlreadyTerminal
        ));
    }
}

#[tokio::test]
async fn an_asking_progression_run_parks_the_item_on_its_question_and_completes_as_asked() {
    let dir = tempdir().unwrap();
    let (db, chore_id, execution) = stuck_item_with_started_progression(dir.path());
    let proposal = declare_progression_done(
        &db,
        &execution.id,
        serde_json::json!({
            "outcome": "blocked", "summary": "Needs the owner", "criterion": "3",
            "question": {
                "text": "Should the old importer be removed?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nThe brief and the code disagree.\nYes:\nRemove it.\nNo:\nKeep it.\nRecommendation:\nI recommend Yes because it has no callers."
            }
        }),
    );
    assert_eq!(proposal.state, boss_protocol::ProposalState::Applied);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));

    let outcome = handler
        .finalize_declared_run_done(&execution.id, boss_protocol::RunDoneOutcome::Blocked)
        .await;

    assert!(matches!(outcome, StopOutcome::Progression), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution.id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(
        db.progression_disposition(&execution.id).unwrap(),
        Some(boss_protocol::ProgressionDisposition::Asked)
    );
    let task = task_row(&db, &chore_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(
        task.dispatch_failed_reason, None,
        "the question supersedes the halt stamp"
    );
    let questions = db.list_operator_questions(&chore_id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(questions[0].question.execution_id, execution.id);
}

#[tokio::test]
async fn a_progression_stop_with_a_no_changes_needed_stamp_and_both_flags_on_leaves_the_item_alone() {
    // The no-op finalizer closes PR-less work as done. A progression run must
    // never reach it, even if a declaration got stamped on its execution.
    let dir = tempdir().unwrap();
    let (db, chore_id, execution) = stuck_item_with_started_progression(dir.path());
    crate::test_support::declare_no_changes_needed(&db, &execution.id);
    let before = item_snapshot(&db, &chore_id);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_feature_flags(flags_on(dir.path()));
    let outcome = handler.on_stop(&execution.id).await;

    assert!(matches!(outcome, StopOutcome::Progression), "got {outcome:?}");
    assert_eq!(item_snapshot(&db, &chore_id), before, "the stuck item is unchanged");
}

#[tokio::test]
async fn a_progression_driver_error_stop_records_a_failed_execution_and_run_but_leaves_the_item_alone() {
    // Start from the real post-spawn state: the pane spawn already closed the
    // run as `completed` and the execution is still live. A driver-reported
    // fatal error at Stop must still land as a failed execution and run, so the
    // candidate view's infrastructure-failure cap can see it.
    let dir = tempdir().unwrap();
    let (db, chore_id, execution) = stuck_item_with_started_progression(dir.path());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_runs SET status = 'completed', finished_at = '2026-11-01T00:00:01Z' WHERE execution_id = ?1",
            [&execution.id],
        )
        .unwrap();
    let before = item_snapshot(&db, &chore_id);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let turn_end = crate::driver::TurnEnd {
        session_id: "progression-session".to_owned(),
        reason: boss_protocol::StopReason::Other,
        continuation: false,
    };
    let outcome = handler.on_stop_with_turn_end(&execution.id, Some(&turn_end)).await;

    assert!(matches!(outcome, StopOutcome::Progression), "got {outcome:?}");
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Failed);
    let (run_status, summary): (String, Option<String>) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, result_summary FROM work_runs WHERE execution_id = ?1",
            [&execution.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(run_status, "failed");
    assert!(
        summary
            .as_deref()
            .is_some_and(|s| s.contains("progression: driver error")),
        "the failure detail is recorded on the run: {summary:?}"
    );
    assert_eq!(item_snapshot(&db, &chore_id), before, "the item is unchanged");
}

#[tokio::test]
async fn failed_verification_command_ends_run_and_surfaces_error_without_gatekeeper_delay() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("gk-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("background_coordinator", true).unwrap();
    let payload = serde_json::json!({
        "outcome": "blocked", "summary": "Cannot rebase for queue verification",
        "blocked_command_evidence": {
            "command": "cube workspace local-rebase --pr 42 --json",
            "exit_code": 255, "output": "packed-refs lock could not be obtained"
        }
    });
    let accepted = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &chore_id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: &payload.to_string(),
            idempotency_key: "infra-blocked",
        })
        .unwrap()
        .unwrap();
    assert_eq!(accepted.proposal.state, boss_protocol::ProposalState::Applied);
    let TestHarness { handler, publisher, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_feature_flags(flags);
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Blocked)
        .await;
    assert!(matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }));
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, boss_protocol::ExecutionStatus::Failed);
    assert!(execution.workspace_path.is_none());
    assert!(db.get_active_gatekeeper_event_for_item(&chore_id).unwrap().is_none());
    let attention = db
        .list_open_attention_items_of_kind(crate::RUN_DONE_BLOCKED_ATTENTION_KIND)
        .unwrap();
    assert_eq!(attention.len(), 1);
    assert!(
        attention[0]
            .body_markdown
            .contains("Cannot rebase for queue verification"),
        "the worker summary stays on the attention card: {}",
        attention[0].body_markdown
    );
    assert!(
        attention[0]
            .body_markdown
            .contains("packed-refs lock could not be obtained")
    );
    assert_eq!(publisher.attention_items_created().await, 1);
    let blocked_detail = task_row(&db, &chore_id).blocked_detail.unwrap();
    assert!(blocked_detail.contains("255"));
    let summary = "Cannot rebase for queue verification";
    assert_eq!(
        blocked_detail.matches(summary).count(),
        1,
        "worker summary must appear once in blocked_detail: {blocked_detail}"
    );
}

#[tokio::test]
async fn background_coordinator_routes_bare_declared_blocked_and_stop_signals_in_completion() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        workspace.path().join("gk-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("background_coordinator", true).unwrap();

    // 1. A live `boss propose blocked` enqueues a `live_blocked` gatekeeper event.
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_feature_flags(flags.clone());
    db.submit_worker_proposal_with_apply_flags(
        crate::work::SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &chore_id,
            kind: boss_protocol::ProposalKind::Blocked,
            payload_json: r#"{"reason":"waiting on fixture update"}"#,
            idempotency_key: "live-blocked-1",
        },
        crate::work::ProposalApplyFlags {
            background_coordinator: true,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let live_ev = db
        .get_active_gatekeeper_event_for_item(&chore_id)
        .unwrap()
        .expect("blocked proposal must enqueue live_blocked gatekeeper event when flag is on");
    assert_eq!(live_ev.trigger_kind, boss_protocol::GatekeeperTriggerKind::LiveBlocked);

    // 2. Bare `done --outcome blocked` supersedes the live event, queues an answerable question,
    //    and holds the task in `awaiting_gatekeeper`.
    let payload = serde_json::json!({
        "outcome": "blocked",
        "summary": "Could not build without fixture",
    });
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            crate::work::SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &chore_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &payload.to_string(),
                idempotency_key: "bare-blocked-1",
            },
            crate::work::ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Applied);

    let stop_outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Blocked)
        .await;
    assert!(
        matches!(stop_outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "{stop_outcome:?}"
    );
    let task = task_row(&db, &chore_id);
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(
        task.blocked_reason.as_deref(),
        Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
    );
    let active = db
        .get_active_gatekeeper_event_for_item(&chore_id)
        .unwrap()
        .expect("bare declared_blocked must enqueue gatekeeper event");
    assert_eq!(
        active.trigger_kind,
        boss_protocol::GatekeeperTriggerKind::OperatorQuestion
    );
    assert!(
        active
            .operator_question_id
            .as_deref()
            .unwrap()
            .starts_with("oq_incomplete_")
    );
    assert!(
        task.operator_question.is_none(),
        "the coordinator reviews before the owner"
    );
    let payload: serde_json::Value = serde_json::from_str(&active.original_payload_json).unwrap();
    assert_eq!(payload["summary"], "Could not build without fixture");
}

#[tokio::test]
async fn question_completion_preserves_flag_off_cap_and_timeout_paths() {
    for (enabled, capped, unparkable) in [
        (false, false, false),
        (true, true, false),
        (true, false, false),
        (true, false, true),
        (true, true, true),
    ] {
        let workspace = tempdir().unwrap();
        let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
        let flags = flags_on(workspace.path());
        flags.set("background_coordinator", enabled).unwrap();
        if unparkable {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                    rusqlite::params![chore_id, OWN_PR],
                )
                .unwrap();
        }
        if capped {
            for n in 0..boss_protocol::DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
                db.connect().unwrap().execute(
                    "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, disposition, created_at, resolved_at) VALUES (?1, ?2, ?3, ?4, 'operator_question', '{}', '1', 'sha', 'resolved', 'answered', ?5, ?5)",
                    rusqlite::params![format!("gk_prior_{n}"), chore_id, product_id, execution_id, (n + 1).to_string()],
                ).unwrap();
            }
        }
        let question = boss_protocol::OperatorQuestion {
            text: "Approve changing the configuration default?".into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
            explanation: "Context:\nThe default needs a decision.\nYes:\nChange the default.\nNo:\nKeep the current default.\nRecommendation:\nI recommend Yes because the new default handles the fixture.".into(),
        };
        let payload =
            serde_json::json!({ "outcome": "blocked", "summary": "Configuration decision", "question": question });
        let applied = db
            .submit_worker_proposal_with_apply_flags(
                crate::work::SubmitWorkerProposalInput {
                    execution_id: &execution_id,
                    work_item_id: &chore_id,
                    kind: boss_protocol::ProposalKind::RunDone,
                    payload_json: &payload.to_string(),
                    idempotency_key: "question",
                },
                crate::work::ProposalApplyFlags {
                    background_coordinator: enabled,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(applied.proposal.state, boss_protocol::ProposalState::Applied);
        let TestHarness { handler, publisher, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let handler = handler.with_feature_flags(flags);
        let outcome = handler
            .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Blocked)
            .await;
        assert!(
            matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
            "{outcome:?}"
        );
        assert!(!db.get_execution(&execution_id).unwrap().status.is_live());
        let stored = db.list_operator_questions(&chore_id).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].question.text, question.text);
        assert_eq!(stored[0].question.answer_type, question.answer_type);
        assert_eq!(stored[0].question.explanation, question.explanation);
        let waiting = enabled && !capped && !unparkable;
        if waiting {
            let event = db.get_active_gatekeeper_event_for_item(&chore_id).unwrap().unwrap();
            assert_eq!(
                task_row(&db, &chore_id).blocked_reason.as_deref(),
                Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
            );
            assert!(task_row(&db, &chore_id).operator_question.is_none());
            let created: i64 = event.created_at.parse().unwrap();
            let promoted = db.promote_overdue_gatekeeper_events(created + 180, 180, 300).unwrap();
            assert_eq!(promoted.len(), 1);
            assert_eq!(
                promoted[0].disposition,
                boss_protocol::GatekeeperDisposition::PassthroughTimeout
            );
        }
        if unparkable {
            assert_eq!(task_row(&db, &chore_id).status, boss_protocol::TaskStatus::InReview);
            let grouping_key = if enabled {
                let event = db.list_gatekeeper_events_for_item(&chore_id).unwrap().pop().unwrap();
                assert_eq!(event.state, boss_protocol::GatekeeperEventState::Resolved);
                assert_eq!(
                    event.disposition,
                    Some(boss_protocol::GatekeeperDisposition::QuestionWithdrawn)
                );
                assert_eq!(
                    event.decision_summary.as_deref(),
                    Some("question withdrawn: task_not_parkable")
                );
                assert!(db.get_active_gatekeeper_event_for_item(&chore_id).unwrap().is_none());
                assert_eq!(applied.preserved_attentions.len(), 1);
                format!("worker_question|{execution_id}|{}", event.operator_question_id.unwrap())
            } else {
                format!("worker_question|{execution_id}")
            };
            let count: i64 = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM attention_groups WHERE grouping_key = ?1",
                    [grouping_key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
            assert_eq!(
                publisher
                    .typed_events
                    .lock()
                    .await
                    .iter()
                    .any(|(_, event)| matches!(event, boss_protocol::FrontendEvent::AttentionCreated { .. })),
                !enabled,
                "completion publishes a fallback only when ingress has not already created it"
            );
        } else {
            let task = task_row(&db, &chore_id);
            assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
            assert_eq!(task.operator_question.unwrap().text, question.text);
            assert!(
                !publisher.events.lock().await.is_empty(),
                "completion must publish the terminal transition"
            );
        }
    }
}

fn publication_question() -> boss_protocol::OperatorQuestion {
    boss_protocol::OperatorQuestion {
        text: "Change the configuration default?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nChoose the default.\nYes:\nChange it.\nNo:\nKeep it.\nRecommendation:\nKeep it.".into(),
    }
}

#[tokio::test]
async fn committed_attention_batch_publishes_every_payload_on_its_product() {
    let workspace = tempdir().unwrap();
    let publisher = RecordingPublisher::default();
    let mut attentions = Vec::new();
    let mut fixtures = Vec::new();
    for _ in 0..2 {
        let fixture = fixture(workspace.path());
        let (_, db, _, _, execution_id) = &fixture;
        let result = db
            .record_worker_awaiting_operator_answer(execution_id, "decision", &publication_question())
            .unwrap()
            .unwrap();
        assert_eq!(result.attentions.len(), 1);
        let count: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM attentions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "the returned attention is committed before publication");
        attentions.extend(result.attentions);
        fixtures.push(fixture);
    }
    publisher.publish_attention_batch(&attentions).await;
    let events = publisher.typed_events.lock().await;
    assert_eq!(events.len(), 2);
    for ((product, event), (attention, group)) in events.iter().zip(&attentions) {
        assert_eq!(product, &group.product_id);
        let boss_protocol::FrontendEvent::AttentionCreated {
            attention: published_attention,
            group: published_group,
        } = event
        else {
            panic!("expected an attention event");
        };
        assert_eq!(published_attention, attention);
        assert_eq!(published_group, group);
    }
}

#[tokio::test]
async fn worker_question_rollback_suppresses_publication_and_retry_publishes_once() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = fixture(workspace.path());
    let TestHarness { handler, publisher, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let execution = db.get_execution(&execution_id).unwrap();
    let question = publication_question();
    // The failure-history update follows attention insertion in the transaction.
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_failure_history BEFORE UPDATE ON work_runs
        BEGIN SELECT RAISE(ABORT, 'reject failure history'); END;",
        )
        .unwrap();
    assert!(
        !handler
            .finalize_worker_failure_or_question(
                &execution,
                "decision",
                Some(&question),
                WorkerFailureBasis::DeclaredBlocked
            )
            .await
    );
    assert!(publisher.typed_events.lock().await.is_empty());
    assert!(db.get_execution(&execution_id).unwrap().status.is_live());
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM attentions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0, "the failed transaction rolls back its attention");
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_failure_history")
        .unwrap();
    for _ in 0..2 {
        assert!(
            handler
                .finalize_worker_failure_or_question(
                    &execution,
                    "decision",
                    Some(&question),
                    WorkerFailureBasis::DeclaredBlocked
                )
                .await
        );
    }
    let events = publisher.typed_events.lock().await;
    assert_eq!(
        events
            .iter()
            .filter(|(_, event)| matches!(event, boss_protocol::FrontendEvent::AttentionCreated { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn multi_attention_worker_failure_supersession_publishes_all_on_commit_and_none_on_rollback() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, exec_fin_id) = fixture(workspace.path());
    let exec1 = create_ready_chore_execution(&db, chore_id.clone());
    let exec2 = create_ready_chore_execution(&db, chore_id.clone());
    let exec3 = create_ready_chore_execution(&db, chore_id.clone());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id IN (?1, ?2, ?3)",
            rusqlite::params![&exec1.id, &exec2.id, &exec3.id],
        )
        .unwrap();
    let flags = boss_work_db::ProposalApplyFlags {
        background_coordinator: true,
        ..boss_work_db::ProposalApplyFlags::default()
    };
    let submit_q = |execution_id: &str, text: &str, key: &str| {
        let payload = serde_json::json!({
            "outcome": "blocked",
            "summary": "needs human decision",
            "question": {
                "text": text,
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nNeeds decision.\nYes:\nProceed.\nNo:\nKeep current.\nRecommendation:\nYes."
            }
        })
        .to_string();
        let outcome = db
            .submit_worker_proposal_with_apply_flags(
                boss_work_db::SubmitWorkerProposalInput {
                    execution_id,
                    work_item_id: &chore_id,
                    kind: boss_protocol::ProposalKind::RunDone,
                    payload_json: &payload,
                    idempotency_key: key,
                },
                flags,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome.proposal.state,
            boss_protocol::ProposalState::Applied,
            "proposal must apply: {:?}",
            outcome.proposal
        );
    };
    // exec1 opens the card when exec2 arrives; exec2 and exec3 both remain
    // `pending_gatekeeper` behind it (exec2 with a resolved event, exec3 with
    // the active queued event).
    submit_q(&exec1.id, "Use strategy A?", "multi-att-1");
    submit_q(&exec2.id, "Use strategy B?", "multi-att-2");
    submit_q(&exec3.id, "Use strategy C?", "multi-att-3");
    // Clear exec1's open card so exec_fin's over-limit split fallback can open
    // its question row and supersede BOTH pending_gatekeeper rows (exec2 & exec3)
    // in one transaction.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'test_clear'
             WHERE work_item_id = ?1 AND status = 'open'",
            [&chore_id],
        )
        .unwrap();

    let split_q: boss_protocol::OperatorQuestion = serde_json::from_value(serde_json::json!({
        "text": "Create prerequisite task 'Extract part 1'? This task will wait for it.",
        "answer_type": {
            "kind": "create_prerequisite_task",
            "name": "Extract part 1",
            "brief": "Land part 1 first.",
            "file_count_bypass": {"files": 48, "limit": 30}
        },
        "explanation": "Context:\n48 files vs 30 limit.\nRecommendation:\nSplit."
    }))
    .unwrap();
    let split_payload = serde_json::json!({
        "outcome": "blocked",
        "summary": "48 files vs 30 limit",
        "question": {
            "answer_type": {
                "kind": "create_prerequisite_task",
                "name": "Extract part 1",
                "brief": "Land part 1 first.",
                "file_count_bypass": {"files": 48, "limit": 30}
            },
            "explanation": "Context:\n48 files vs 30 limit.\nRecommendation:\nSplit."
        }
    })
    .to_string();
    let split_outcome = db
        .submit_worker_proposal_with_apply_flags(
            boss_work_db::SubmitWorkerProposalInput {
                execution_id: &exec_fin_id,
                work_item_id: &chore_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &split_payload,
                idempotency_key: "multi-att-split",
            },
            boss_work_db::ProposalApplyFlags::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(split_outcome.proposal.state, boss_protocol::ProposalState::Applied);

    let TestHarness { handler, publisher, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let exec_fin = db.get_execution(&exec_fin_id).unwrap();

    // Abort auto-split savepoint (so `record_worker_failure_or_question` falls
    // through to `insert_question_with_liveness`), and abort `work_runs` update
    // so the enclosing transaction rolls back AFTER both preserved attentions
    // are inserted.
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_multi_split_prereq BEFORE INSERT ON tasks
             BEGIN SELECT RAISE(ABORT, 'simulated split failure'); END;
             CREATE TRIGGER reject_multi_att_runs BEFORE UPDATE ON work_runs
             BEGIN SELECT RAISE(ABORT, 'reject failure history'); END;",
        )
        .unwrap();
    assert!(
        !handler
            .finalize_worker_failure_or_question(
                &exec_fin,
                "48 files vs 30 limit",
                Some(&split_q),
                WorkerFailureBasis::DeclaredBlocked,
            )
            .await
    );
    assert!(
        publisher.typed_events.lock().await.is_empty(),
        "rolled-back worker failure must not publish any AttentionCreated"
    );
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM attentions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0, "rolled-back transaction must not persist attentions");

    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_multi_att_runs;")
        .unwrap();
    assert!(
        handler
            .finalize_worker_failure_or_question(
                &exec_fin,
                "48 files vs 30 limit",
                Some(&split_q),
                WorkerFailureBasis::DeclaredBlocked,
            )
            .await
    );
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM attentions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2, "both superseded questions must be persisted as attentions");

    let events = publisher.typed_events.lock().await;
    let attention_keys: Vec<String> = events
        .iter()
        .filter_map(|(prod, event)| match event {
            boss_protocol::FrontendEvent::AttentionCreated { group, .. } => {
                assert_eq!(prod, &product_id);
                Some(group.grouping_key.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        attention_keys.len(),
        2,
        "committed worker failure must publish AttentionCreated for every preserved attention: {attention_keys:?}"
    );
    assert!(
        attention_keys
            .iter()
            .any(|k| k.starts_with(&format!("worker_question|{}|", exec2.id))),
        "missing attention for exec2 in {attention_keys:?}"
    );
    assert!(
        attention_keys
            .iter()
            .any(|k| k.starts_with(&format!("worker_question|{}|", exec3.id))),
        "missing attention for exec3 in {attention_keys:?}"
    );
}

#[tokio::test]
async fn progression_completion_supersession_publishes_preserved_attention_and_suppresses_on_rollback() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, exec1_id) = fixture(workspace.path());
    // Terminalize exec1 first so the progression run can declare its over-limit split.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed', finished_at = '1' WHERE id = ?1",
            [&exec1_id],
        )
        .unwrap();

    // Create a live progression execution on the same item and record an `asked`
    // over-limit split declaration.
    let prog_exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(boss_protocol::ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_progression_run_on_local_host(
        &prog_exec.id,
        "progression-supersession",
        "/tmp/boss-progression-scratch/t17-sup",
        true,
    )
    .unwrap();
    let split_payload = serde_json::json!({
        "outcome": "blocked",
        "summary": "The change is 48 files against a limit of 30",
        "criterion": "3",
        "question": {
            "answer_type": {
                "kind": "create_prerequisite_task",
                "name": "Extract the first capability",
                "brief": "Land the first capability as its own PR.",
                "file_count_bypass": {"files": 48, "limit": 30}
            },
            "explanation": "Context:\nThe change is 48 files against a limit of 30.\nRecommendation:\nSplit."
        }
    })
    .to_string();
    let split_outcome = db
        .submit_worker_proposal_with_apply_flags(
            boss_work_db::SubmitWorkerProposalInput {
                execution_id: &prog_exec.id,
                work_item_id: &chore_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &split_payload,
                idempotency_key: "prog-sup-split",
            },
            boss_work_db::ProposalApplyFlags::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        split_outcome.proposal.state,
        boss_protocol::ProposalState::Applied,
        "split proposal must apply: {:?}",
        split_outcome.proposal
    );
    assert_eq!(
        db.progression_disposition(&prog_exec.id).unwrap(),
        Some(boss_protocol::ProgressionDisposition::Asked)
    );

    // Now another execution queues a `pending_gatekeeper` question on the same
    // item before `progression_done` finalizes.
    let exec2 = create_ready_chore_execution(&db, chore_id.clone());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&exec2.id],
        )
        .unwrap();
    let q1_payload = serde_json::json!({
        "outcome": "blocked",
        "summary": "needs human decision",
        "question": {
            "text": "Keep legacy migration flag?",
            "answer_type": {"kind": "yes_no"},
            "explanation": "Context:\nNeeds decision.\nYes:\nKeep it.\nNo:\nRemove it.\nRecommendation:\nYes."
        }
    })
    .to_string();
    let q1_outcome = db
        .submit_worker_proposal_with_apply_flags(
            boss_work_db::SubmitWorkerProposalInput {
                execution_id: &exec2.id,
                work_item_id: &chore_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &q1_payload,
                idempotency_key: "prog-sup-1",
            },
            boss_work_db::ProposalApplyFlags {
                background_coordinator: true,
                ..boss_work_db::ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(q1_outcome.proposal.state, boss_protocol::ProposalState::Applied);
    let oq1_id = db
        .get_active_gatekeeper_event_for_item(&chore_id)
        .unwrap()
        .expect("exec2 question queued")
        .operator_question_id
        .expect("oq1 id");

    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_split_prereq BEFORE INSERT ON tasks
             BEGIN SELECT RAISE(ABORT, 'simulated split failure'); END;
             CREATE TRIGGER reject_prog_finish BEFORE UPDATE OF status ON work_executions
             WHEN NEW.status = 'completed'
             BEGIN SELECT RAISE(ABORT, 'reject progression finish'); END;",
        )
        .unwrap();

    let TestHarness { handler, publisher, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let prog_exec = db.get_execution(&prog_exec.id).unwrap();
    assert_eq!(
        handler.finalize_progression_run(&prog_exec, None, true).await,
        StopOutcome::DbError
    );
    assert!(
        publisher.typed_events.lock().await.is_empty(),
        "rolled-back progression completion must not publish AttentionCreated"
    );
    let count: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM attentions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        count, 0,
        "rolled-back progression completion must not persist attentions"
    );

    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_prog_finish;")
        .unwrap();
    let _ = handler.finalize_progression_run(&prog_exec, None, true).await;
    let events = publisher.typed_events.lock().await;
    let expected_key = format!("worker_question|{}|{oq1_id}", exec2.id);
    assert!(
        events.iter().any(|(prod, event)| {
            prod == &product_id
                && matches!(
                    event,
                    boss_protocol::FrontendEvent::AttentionCreated { group, .. }
                        if group.grouping_key == expected_key
                )
        }),
        "committed progression completion must publish AttentionCreated for {expected_key}, got {events:?}"
    );
}

#[tokio::test]
async fn declared_prerequisite_wait_releases_resources_without_failure_or_manual_question() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, task_id, execution_id) = fixture(workspace.path());
    let prerequisite = create_test_chore(&db, product_id, "Land prerequisite");
    // Simulate an edge observed by a running worker before edge reconciliation.
    db.connect().unwrap().execute(
        "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at) VALUES (?1, ?2, 'blocks', '1')",
        rusqlite::params![task_id, prerequisite.id],
    ).unwrap();
    let submitted = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &task_id,
            kind: boss_protocol::ProposalKind::RunDone,
            payload_json: r#"{"outcome":"waiting_prerequisites","summary":"Wait for the recorded prerequisite"}"#,
            idempotency_key: "prerequisite-wait",
        })
        .unwrap()
        .unwrap();
    assert_eq!(submitted.proposal.state, boss_protocol::ProposalState::Applied);
    let TestHarness {
        handler, cube, probes, ..
    } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::WaitingPrerequisites)
        .await;
    assert_eq!(outcome, StopOutcome::WaitingPrerequisites);
    assert_eq!(*cube.release_calls.lock().await, vec!["lease-1".to_owned()]);
    assert!(probes.calls.lock().unwrap().is_empty());
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        boss_protocol::ExecutionStatus::Cancelled
    );
    assert_eq!(task_row(&db, &task_id).blocked_reason.as_deref(), Some("dependency"));
    assert!(db.list_operator_questions(&task_id).unwrap().is_empty());
    let executions = db.list_executions(Some(&task_id)).unwrap();
    assert_eq!(executions.len(), 2);
    let continuation = executions.iter().find(|e| e.id != execution_id).unwrap();
    assert_eq!(continuation.status, boss_protocol::ExecutionStatus::WaitingDependency);
    assert_eq!(continuation.preferred_workspace_id.as_deref(), Some("mono-agent-001"));
}
