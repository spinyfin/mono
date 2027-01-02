use super::*;

const PR: &str = "https://github.com/spinyfin/mono/pull/5378";
const START: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PUSHED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OUTSIDE: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// The push event is consumed before finalization, which can fail. A second
/// Stop must recover the exact durable contribution, including after restart.
#[tokio::test]
async fn own_push_survives_repeated_stops_and_handler_restart() {
    for recovery_enabled in [true, false] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
        db.pin_execution_pr_head_before(&run).unwrap();
        db.set_execution_stop_seen(&run).unwrap();
        let pushes = Arc::new(crate::pr_url_capture::StagedRevisionPushCache::new());
        pushes.record(&run);
        let verifier = StubBranchVerifier::ok("boss/parent");
        verifier.set_head_oid(Ok(PUSHED.into())).await;
        verifier.set_fresh_head_oid(Ok(PUSHED.into())).await;
        let flags = legacy_inference_flags(workspace.path());
        flags.set("retain_repair_push_evidence", recovery_enabled).unwrap();
        let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let handler = harness
            .handler
            .with_branch_verifier(verifier.clone())
            .with_merge_probe(Arc::new(MergeableInFlightProbe))
            .with_staged_revision_pushes(pushes.clone())
            .with_feature_flags(flags.clone());
        db.connect()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_repair_finalize BEFORE UPDATE OF status ON work_executions
                WHEN NEW.status = 'completed' BEGIN SELECT RAISE(ABORT, 'test finalization failure'); END;",
            )
            .unwrap();
        assert_eq!(handler.on_stop(&run).await, StopOutcome::DbError);
        assert!(!pushes.take(&run), "the first stop consumed the event");
        assert_eq!(
            db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
            Some(PUSHED)
        );
        drop(handler);

        db.connect()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_repair_finalize")
            .unwrap();
        let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let handler = harness
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(MergeableInFlightProbe))
            .with_feature_flags(flags);
        let outcome = handler.on_stop(&run).await;
        assert_eq!(db.get_execution(&run).unwrap().pr_head_before.as_deref(), Some(START));
        assert_eq!(db.execution_pr_head_baseline_absorbed(&run).unwrap(), !recovery_enabled);
        if recovery_enabled {
            assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
            assert_eq!(db.get_execution(&run).unwrap().status, ExecutionStatus::Completed);
            assert_eq!(db.get_execution(&run).unwrap().pr_head_after.as_deref(), Some(PUSHED));
        } else {
            assert_eq!(outcome, StopOutcome::AwaitingInput);
        }
    }
}

#[tokio::test]
async fn another_partys_push_is_not_covered_by_a_retained_own_push() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    db.set_execution_stop_seen(&run).unwrap();
    db.set_revision_stop_contributed_head(&run, PUSHED).unwrap();
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(OUTSIDE.into())).await;
    verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_feature_flags(legacy_inference_flags(workspace.path()));
    for _ in 0..2 {
        assert_eq!(handler.on_stop(&run).await, StopOutcome::AwaitingInput);
        assert_eq!(db.get_execution(&run).unwrap().pr_head_before.as_deref(), Some(START));
        assert_eq!(db.execution_pr_nudge_baseline(&run).unwrap().as_deref(), Some(OUTSIDE));
        assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap());
        assert_eq!(
            db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
            Some(PUSHED)
        );
    }
}

#[tokio::test]
async fn an_absorbed_outside_push_is_not_accepted_as_declared_delivery() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(START.into())).await;
    verifier.set_fresh_head_oid(Ok(START.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone())
        .with_merge_probe(Arc::new(MergeableInFlightProbe));

    let _ = handler.on_stop(&run).await;
    assert!(!db.execution_pr_head_baseline_absorbed(&run).unwrap());

    verifier.set_head_oid(Ok(OUTSIDE.into())).await;
    verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
    assert_eq!(handler.on_stop(&run).await, StopOutcome::AwaitingInput);
    assert_eq!(db.execution_pr_nudge_baseline(&run).unwrap().as_deref(), Some(OUTSIDE));
    assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap());

    crate::test_support::declare_delivered(&db, &run);
    let outcome = handler
        .finalize_declared_run_done(&run, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&run).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn a_url_less_push_after_a_first_stop_is_credited_to_the_run() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let pushes = Arc::new(crate::pr_url_capture::StagedRevisionPushCache::new());
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(START.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone())
        .with_merge_probe(Arc::new(MergeableInFlightProbe))
        .with_staged_revision_pushes(pushes.clone());

    let _ = handler.on_stop(&run).await;
    assert!(db.execution_stop_seen(&run).unwrap());
    assert!(!db.execution_pr_head_baseline_absorbed(&run).unwrap());

    verifier.set_head_oid(Ok(PUSHED.into())).await;
    verifier.set_fresh_head_oid(Ok(PUSHED.into())).await;
    pushes.record(&run);
    let outcome = handler.on_stop(&run).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert!(!db.execution_pr_head_baseline_absorbed(&run).unwrap());
    assert_eq!(
        db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
        Some(PUSHED)
    );
}

#[tokio::test]
async fn an_outside_push_before_the_first_stop_is_absorbed() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(OUTSIDE.into())).await;
    verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(MergeableInFlightProbe))
        .with_feature_flags(legacy_inference_flags(workspace.path()));
    assert_eq!(handler.on_stop(&run).await, StopOutcome::AwaitingInput);
    assert_eq!(db.get_execution(&run).unwrap().pr_head_before.as_deref(), Some(START));
    assert_eq!(db.execution_pr_nudge_baseline(&run).unwrap().as_deref(), Some(OUTSIDE));
    assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap());
    assert_eq!(db.get_revision_stop_contributed_head(&run).unwrap(), None);
}

#[tokio::test]
async fn an_outside_push_seen_through_staged_url_is_absorbed() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(&run, PR);
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(OUTSIDE.into())).await;
    verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_staged_pr_urls(staged)
        .with_merge_probe(Arc::new(MergeableInFlightProbe))
        .with_feature_flags(legacy_inference_flags(workspace.path()));
    assert_eq!(handler.on_stop(&run).await, StopOutcome::AwaitingInput);
    assert_eq!(db.get_execution(&run).unwrap().pr_head_before.as_deref(), Some(START));
    assert_eq!(db.execution_pr_nudge_baseline(&run).unwrap().as_deref(), Some(OUTSIDE));
    assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap());
    assert_eq!(db.get_revision_stop_contributed_head(&run).unwrap(), None);
}

#[tokio::test]
async fn ordinary_revision_delivery_refuses_when_nudge_baseline_read_fails() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    let mut missing = db.get_execution(&run).unwrap();
    missing.id = "exec_missing_baseline".into();
    let handler = TestHarness::new(db, StubPrDetector::ok(None)).handler;
    let detail = handler
        .ordinary_revision_unpublished_detail(&missing, PR, Some(PUSHED), false)
        .expect("baseline read error must refuse delivery as unproven");
    assert!(
        detail.contains("baseline could not be read"),
        "unexpected refusal detail: {detail}"
    );
}
