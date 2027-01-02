use super::*;

const PR: &str = "https://github.com/spinyfin/mono/pull/2070";
const BEFORE: &str = "1111111111111111111111111111111111111111";
const AFTER: &str = "2222222222222222222222222222222222222222";
const OUTSIDE: &str = "3333333333333333333333333333333333333333";

#[tokio::test]
async fn publication_requires_successful_ref_update_not_workspace_ancestry_or_remote_claims() {
    for case in [
        "noop",
        "failed",
        "missing_sha",
        "outside_start",
        "remote",
        "remote_no_sha",
    ] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, BEFORE);
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_fresh_head_oid(Ok(AFTER.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier.clone())
            .with_workspace_diff_verifier(StubWorkspaceDiffVerifier::dirty());
        if case.starts_with("remote") {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET host_id = 'remote-worker' WHERE id = ?1",
                    [&run],
                )
                .unwrap();
        }
        let output = match case {
            "noop" => format!("{PR}\nhead {AFTER}\nNothing changed."),
            "missing_sha" | "remote_no_sha" => PR.into(),
            "outside_start" => format!("cube ref-update {OUTSIDE} {AFTER}\n{PR}\nhead {AFTER}"),
            _ => format!("cube ref-update {BEFORE} {AFTER}\n{PR}\nhead {AFTER}"),
        };
        assert!(
            handler
                .verify_publication_after_capture(&run, &output, case != "failed", PR)
                .await
                .is_none(),
            "{case}"
        );
        db.record_worker_failure(&run, "failed after command").unwrap();
        assert!(!db.execution_has_verified_push(&run).unwrap(), "{case}");
    }
}

#[tokio::test]
async fn stale_or_failed_github_reads_retry_until_the_transport_head_is_visible() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, BEFORE);
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.fresh_head_sequence.lock().await.extend([
        Ok(BEFORE.into()),
        Err("temporary read error".into()),
        Ok(AFTER.into()),
    ]);
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone())
        .with_workspace_diff_verifier(StubWorkspaceDiffVerifier::dirty());
    let output = format!("cube ref-update {BEFORE} {AFTER}\n{PR}\nhead {AFTER}");
    let push = handler
        .verify_publication_after_capture(&run, &output, true, PR)
        .await
        .unwrap();
    assert_eq!(push.head_before.as_deref(), Some(BEFORE));
    assert_eq!(push.head_after, AFTER);
    assert_eq!(verifier.fresh_head_calls.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[tokio::test]
async fn switch_off_ignores_existing_push_rows_and_never_reads_github() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, BEFORE);
    db.record_verified_execution_ref_update(&run, PR, BEFORE, AFTER)
        .unwrap()
        .unwrap();
    db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
    let verifier = StubBranchVerifier::ok("my-feature");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone());
    let execution = db.get_execution(&run).unwrap();
    assert!(!handler.execution_has_published_push_evidence(&execution));
    handler.background_children_tracker.record_intent(
        &run,
        crate::BackgroundNudgeIntent {
            probe_text: "push the fix".into(),
            fingerprint: format!("nocontribution:{PR}"),
            bound_pr_url: Some(PR.into()),
            proceed_outcome: StopOutcome::AwaitingInput,
            activity_watermark: None,
            hold: crate::NudgeHold::Debounced,
            recovery: false,
        },
    );
    handler.retire_pre_push_unpublished_nudge(&run);
    assert!(handler.background_children_tracker.intent(&run).is_some());
    handler.await_run_done_declaration(&execution, PR, false).await;
    assert_eq!(
        handler.background_children_tracker.intent(&run).unwrap().fingerprint,
        format!("nocontribution:{PR}")
    );
    let output = format!("cube ref-update {BEFORE} {AFTER}\n{PR}\nhead {AFTER}");
    assert!(
        handler
            .verify_publication_after_capture(&run, &output, true, PR)
            .await
            .is_none()
    );
    assert_eq!(verifier.fresh_head_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn absorbed_baseline_without_a_push_still_refuses_delivery() {
    for stored_push in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, run) = revision_fixture(workspace.path(), PR, BEFORE);
        if stored_push {
            db.record_verified_execution_ref_update(&run, PR, BEFORE, AFTER)
                .unwrap()
                .unwrap();
            db.set_merge_intent_failed_repair_push_evidence(false).unwrap();
        }
        db.set_execution_pr_head_before(&run, AFTER).unwrap();
        db.mark_execution_pr_head_baseline_absorbed(&run).unwrap();
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok(AFTER.into())).await;
        verifier.set_fresh_head_oid(Ok(AFTER.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier);
        let outcome = handler
            .finalize_declared_run_done(&run, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert!(
            matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
            "{outcome:?}"
        );
        assert_eq!(db.get_execution(&run).unwrap().status, ExecutionStatus::Failed);
    }
}
