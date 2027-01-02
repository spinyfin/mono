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
        pushes.record_head(&run, PUSHED);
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
    pushes.record_head(&run, PUSHED);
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

const OWN_PUSH: &str = "dddddddddddddddddddddddddddddddddddddddd";

/// C1: a declared delivery with no prior Stop must not credit an outside head
/// merely because it differs from the starting baseline.
#[tokio::test]
async fn declared_delivery_does_not_credit_an_outside_head_without_a_prior_stop() {
    for (conflict, skip_gate) in [(false, true), (false, false), (true, true)] {
        let workspace = tempdir().unwrap();
        let (_dir, db, run) = if conflict {
            let (dir, db, _, _, _, run, _) = conflict_revision_fixture(workspace.path(), PR, START);
            (dir, db, run)
        } else {
            let (dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
            (dir, db, run)
        };
        let flags = legacy_inference_flags(workspace.path());
        flags
            .set(
                boss_feature_flags::ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG,
                skip_gate,
            )
            .unwrap();
        db.pin_execution_pr_head_before(&run).unwrap();
        let verifier = StubBranchVerifier::ok("boss/parent");
        verifier.set_head_oid(Ok(OUTSIDE.into())).await;
        verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(conflict_delivery::published_verifier(verifier, Ok(OUTSIDE)))
            .with_merge_probe(conflict_delivery::published_probe(
                Arc::new(FixedMergeabilityProbe {
                    mergeability: boss_observation_contracts::OpenPrMergeability::Clean,
                }),
                OUTSIDE,
            ))
            .with_feature_flags(flags);

        report_pr_created(&db, &run, PR);
        crate::test_support::declare_delivered(&db, &run);
        let outcome = handler
            .finalize_declared_run_done(&run, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert!(
            matches!(
                outcome,
                StopOutcome::RunDoneDeclaredWithoutDelivery { .. } | StopOutcome::ConflictDeliveryUnverified { .. }
            ),
            "{outcome:?}"
        );
        assert_eq!(db.get_execution(&run).unwrap().status, ExecutionStatus::Failed);
        assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap());
        assert_eq!(db.execution_pr_nudge_baseline(&run).unwrap().as_deref(), Some(OUTSIDE));
        assert_eq!(db.get_revision_stop_contributed_head(&run).unwrap(), None);
    }
}

/// A declared delivery whose run pushed P before an outside push moved the PR
/// head to H completes on P, without stamping or recording H.
#[tokio::test]
async fn declared_delivery_credits_the_runs_own_push_under_an_outside_head() {
    for (conflict, skip_gate) in [(false, true), (false, false), (true, true)] {
        for pushed in [OWN_PUSH, &OWN_PUSH[..12]] {
            let workspace = tempdir().unwrap();
            let (_dir, db, run) = if conflict {
                let (dir, db, _, _, _, run, _) = conflict_revision_fixture(workspace.path(), PR, START);
                (dir, db, run)
            } else {
                let (dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
                (dir, db, run)
            };
            let flags = legacy_inference_flags(workspace.path());
            flags
                .set(
                    boss_feature_flags::ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG,
                    skip_gate,
                )
                .unwrap();
            db.pin_execution_pr_head_before(&run).unwrap();
            let verifier = StubBranchVerifier::ok("boss/parent");
            verifier.set_head_oid(Ok(OUTSIDE.into())).await;
            verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
                .handler
                .with_branch_verifier(conflict_delivery::published_verifier(verifier, Ok(OUTSIDE)))
                .with_merge_probe(conflict_delivery::published_probe(
                    Arc::new(FixedMergeabilityProbe {
                        mergeability: boss_observation_contracts::OpenPrMergeability::Clean,
                    }),
                    OUTSIDE,
                ))
                .with_staged_revision_pushes(staged_revision_push(&run, pushed))
                .with_feature_flags(flags);

            report_pr_created(&db, &run, PR);
            crate::test_support::declare_delivered(&db, &run);
            let outcome = handler
                .finalize_declared_run_done(&run, boss_protocol::RunDoneOutcome::Delivered)
                .await;
            let case = format!("conflict={conflict} skip_gate={skip_gate} pushed={pushed}");
            assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{case}: {outcome:?}");
            let execution = db.get_execution(&run).unwrap();
            assert_eq!(execution.status, ExecutionStatus::Completed, "{case}");
            assert_eq!(execution.pr_head_after.as_deref(), Some(pushed), "{case}");
            assert_eq!(
                db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
                (pushed == OWN_PUSH).then_some(OWN_PUSH),
                "{case}"
            );
        }
    }
}

/// C2: the run pushes P, then another party moves the PR head to H before
/// Stop. The staged push SHA proves P only, so H is absorbed on every Stop
/// route instead of being stamped as this run's contribution.
#[tokio::test]
async fn an_outside_push_after_the_runs_own_push_is_absorbed_on_every_stop_route() {
    for route in ["sha_delta", "staged_url", "proposal_url"] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
        db.pin_execution_pr_head_before(&run).unwrap();
        let pushes = Arc::new(crate::pr_url_capture::StagedRevisionPushCache::new());
        pushes.record_head(&run, OWN_PUSH);
        let staged_urls = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
        if route == "staged_url" {
            staged_urls.record_if_unset(&run, PR);
        }
        if route == "proposal_url" {
            report_pr_created(&db, &run, PR);
        }
        let verifier = StubBranchVerifier::ok("boss/parent");
        verifier.set_head_oid(Ok(OUTSIDE.into())).await;
        verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_staged_pr_urls(staged_urls)
            .with_staged_revision_pushes(pushes)
            .with_merge_probe(Arc::new(MergeableInFlightProbe))
            .with_feature_flags(legacy_inference_flags(workspace.path()));
        assert_eq!(handler.on_stop(&run).await, StopOutcome::AwaitingInput, "{route}");
        assert_eq!(db.get_execution(&run).unwrap().pr_head_before.as_deref(), Some(START));
        assert_eq!(
            db.execution_pr_nudge_baseline(&run).unwrap().as_deref(),
            Some(OUTSIDE),
            "{route}"
        );
        assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap(), "{route}");
        assert_eq!(db.get_revision_stop_contributed_head(&run).unwrap(), None, "{route}");
    }
}

fn jj_commit_id(workspace: &std::path::Path, revset: &str) -> String {
    boss_engine_test_git::jj::JjRepo::run(workspace, &["log", "-r", revset, "--no-graph", "-T", "commit_id"])
        .trim()
        .to_owned()
}

/// Abbreviated push output proves publication even after the workspace moves
/// away from the pushed commit.
#[tokio::test]
async fn an_abbreviated_push_is_credited_after_the_workspace_moves() {
    let root = tempdir().unwrap();
    let repo = boss_engine_test_git::jj::JjRepo::new(root.path());
    std::fs::write(repo.worker.join("fix.txt"), "fix\n").unwrap();
    boss_engine_test_git::jj::JjRepo::run(&repo.worker, &["describe", "-m", "Revision fix"]);
    let published = jj_commit_id(&repo.worker, "@");
    assert_ne!(published, START);
    let abbreviated = &published[..7];
    boss_engine_test_git::jj::JjRepo::run(&repo.worker, &["new", "root()", "-m", "Other work"]);
    assert_ne!(jj_commit_id(&repo.worker, "@"), published);
    assert_ne!(jj_commit_id(&repo.worker, "@-"), published);

    let (_dir, db, _, _, run) = revision_fixture(&repo.worker, PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let pushes = Arc::new(crate::pr_url_capture::StagedRevisionPushCache::new());
    pushes.record_head(&run, &abbreviated.to_ascii_uppercase());
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(published.clone())).await;
    verifier.set_fresh_head_oid(Ok(published.clone())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_staged_revision_pushes(pushes)
        .with_merge_probe(Arc::new(MergeableInFlightProbe))
        .with_feature_flags(legacy_inference_flags(root.path()));
    let outcome = handler.on_stop(&run).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
        Some(published.as_str())
    );
    assert!(!db.execution_pr_head_baseline_absorbed(&run).unwrap());
}

#[tokio::test]
async fn a_checked_out_outside_parent_head_is_absorbed() {
    let root = tempdir().unwrap();
    let repo = boss_engine_test_git::jj::JjRepo::new(root.path());
    std::fs::write(repo.worker.join("outside.txt"), "outside\n").unwrap();
    boss_engine_test_git::jj::JjRepo::run(&repo.worker, &["describe", "-m", "Outside head"]);
    let outside = jj_commit_id(&repo.worker, "@");
    boss_engine_test_git::jj::JjRepo::run(&repo.worker, &["new"]);
    assert_eq!(jj_commit_id(&repo.worker, "@-"), outside);
    assert_ne!(outside, START);

    let (_dir, db, _, _, run) = revision_fixture(&repo.worker, PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let pushes = Arc::new(crate::pr_url_capture::StagedRevisionPushCache::new());
    pushes.record_head(&run, OWN_PUSH);
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(outside.clone())).await;
    verifier.set_fresh_head_oid(Ok(outside.clone())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_staged_revision_pushes(pushes)
        .with_merge_probe(Arc::new(MergeableInFlightProbe))
        .with_feature_flags(legacy_inference_flags(root.path()));
    assert_eq!(handler.on_stop(&run).await, StopOutcome::AwaitingInput);
    assert!(db.execution_pr_head_baseline_absorbed(&run).unwrap());
    assert_eq!(
        db.execution_pr_nudge_baseline(&run).unwrap().as_deref(),
        Some(outside.as_str())
    );
    assert_eq!(db.get_revision_stop_contributed_head(&run).unwrap(), None);
}

/// C6: with the attribution kill switch off, the first Stop auto-credits the
/// live head exactly as before.
#[tokio::test]
async fn attribution_flag_off_restores_legacy_first_stop_credit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    let flags = legacy_inference_flags(workspace.path());
    flags
        .set(crate::flags::ATTRIBUTE_REPAIR_HEAD_TO_KNOWN_PUBLICATION.name, false)
        .unwrap();
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(OUTSIDE.into())).await;
    verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(MergeableInFlightProbe))
        .with_feature_flags(flags);
    let outcome = handler.on_stop(&run).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
        Some(OUTSIDE)
    );
    assert!(!db.execution_pr_head_baseline_absorbed(&run).unwrap());
}

/// C5: with the switch on an unreadable staged-URL head is retryable; with the
/// switch off finalization proceeds as it did before the switch existed.
#[tokio::test]
async fn staged_url_unreadable_head_is_retryable_when_flag_on_and_legacy_when_off() {
    for attribution_on in [true, false] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
        db.pin_execution_pr_head_before(&run).unwrap();
        let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
        staged.record_if_unset(&run, PR);
        let flags = legacy_inference_flags(workspace.path());
        flags
            .set(
                crate::flags::ATTRIBUTE_REPAIR_HEAD_TO_KNOWN_PUBLICATION.name,
                attribution_on,
            )
            .unwrap();
        let verifier = StubBranchVerifier::ok("boss/parent");
        verifier.set_head_oid(Err("head read failed".into())).await;
        verifier.set_fresh_head_oid(Err("head read failed".into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_staged_pr_urls(staged)
            .with_merge_probe(Arc::new(MergeableInFlightProbe))
            .with_feature_flags(flags);
        let outcome = handler.on_stop(&run).await;
        if attribution_on {
            assert_eq!(outcome, StopOutcome::DetectorFailed);
            assert!(db.get_execution(&run).unwrap().status.is_live());
        } else {
            assert_ne!(outcome, StopOutcome::DetectorFailed);
            assert!(!db.execution_pr_head_baseline_absorbed(&run).unwrap());
        }
    }
}

#[tokio::test]
async fn metadata_delivery_at_an_absorbed_head_does_not_stamp_or_hold_it() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
    db.pin_execution_pr_head_before(&run).unwrap();
    db.mark_execution_metadata_fix_confirmed(&run).unwrap();
    let verifier = StubBranchVerifier::ok("boss/parent");
    verifier.set_head_oid(Ok(OUTSIDE.into())).await;
    verifier.set_fresh_head_oid(Ok(OUTSIDE.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(conflict_delivery::published_probe(
            Arc::new(MergeableInFlightProbe),
            OUTSIDE,
        ))
        .with_enable_revision_triggered_reviews(true)
        .with_feature_flags(legacy_inference_flags(workspace.path()));
    report_pr_created(&db, &run, PR);
    crate::test_support::declare_delivered(&db, &run);
    let outcome = handler
        .finalize_declared_run_done(&run, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(db.get_revision_stop_contributed_head(&run).unwrap(), None);
    let execution = db.get_execution(&run).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert_eq!(db.execution_pr_nudge_baseline(&run).unwrap().as_deref(), Some(OUTSIDE));
}

#[tokio::test]
async fn retryable_contribution_write_keeps_staged_push_evidence() {
    for attribution_read_fails in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, START);
        db.pin_execution_pr_head_before(&run).unwrap();
        let pushes = staged_revision_push(&run, PUSHED);
        let verifier = StubBranchVerifier::ok("boss/parent");
        verifier
            .set_head_oid(Ok(if attribution_read_fails { OUTSIDE } else { PUSHED }.into()))
            .await;
        verifier.set_fresh_head_oid(Ok(PUSHED.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier.clone())
            .with_merge_probe(Arc::new(MergeableInFlightProbe))
            .with_staged_revision_pushes(pushes.clone())
            .with_feature_flags(legacy_inference_flags(workspace.path()));
        let column = if attribution_read_fails {
            "pr_head_nudge_baseline"
        } else {
            "revision_stop_contributed_head"
        };
        db.connect().unwrap().execute_batch(&format!("CREATE TRIGGER fail_contribution BEFORE UPDATE OF {column} ON work_executions BEGIN SELECT RAISE(ABORT, 'retry contribution'); END;")).unwrap();
        let outcome = handler.on_stop(&run).await;
        assert_eq!(
            outcome,
            if attribution_read_fails {
                StopOutcome::DetectorFailed
            } else {
                StopOutcome::DbError
            }
        );
        assert_eq!(pushes.heads(&run), vec![PUSHED.to_owned()]);
        db.connect()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_contribution")
            .unwrap();
        verifier.set_head_oid(Ok(PUSHED.into())).await;
        let outcome = handler.on_stop(&run).await;
        assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
        assert_eq!(
            db.get_revision_stop_contributed_head(&run).unwrap().as_deref(),
            Some(PUSHED)
        );
    }
}
