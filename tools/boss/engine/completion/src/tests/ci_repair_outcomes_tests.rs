//! Production-lifecycle completion tests for CI-repair outcomes:
//! - band-aid classification through both `finalize_declared_delivery` and
//!   `finalize_pr_transition` (Stop route), including compare errors and
//!   non-overwrite of existing measured values;
//! - pure-rebase detection recording `CiRepairExclusion::Rebase` through both
//!   completion routes for green and red CI without calling the explicit
//!   `mark_ci_remediation_succeeded_via_rebase` command;
//! - rebase-shaped compares isolating the worker's delta via `base_ref`
//!   three-dot diffs when `original_head` is not an ancestor of `repair_head`.

use super::*;
use crate::work::{
    CiRemediationInsertInput, CiRepairBandaid, CiRepairCiResult, CiRepairExclusion, CreateRevisionInput,
    PrPollStateInput, WorkItemPatch,
};
use boss_protocol::ExecutionKind;
use boss_work_db::WorkDbTestCreators;

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/4126";

fn ci_fix_fixture(
    workspace: &std::path::Path,
    orig_head: &str,
    head_sha_at_trigger: &str,
) -> (TempDir, Arc<WorkDb>, String, String, String, String) {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("RepairProd")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("parent-pr")
                .description("parent")
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR_URL.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product.id,
            work_item_id: chore.id.clone(),
            pr_url: PR_URL.into(),
            pr_number: 4126,
            head_branch: "feature".into(),
            head_sha_at_trigger: head_sha_at_trigger.into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("fix-ci-rev")
                .description("fix CI")
                .created_via(format!("ci-fix:{}", attempt.id))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();

    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let (exec, run) = db
        .start_execution_run(
            &exec.id,
            "agent-1",
            "repo-1",
            "lease-1",
            "ws-1",
            &workspace.display().to_string(),
        )
        .unwrap();
    db.set_execution_pr_head_before(&exec.id, orig_head).unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::WaitingHuman)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
        .unwrap();
    (dir, db, chore.id, revision.id, exec.id, attempt.id)
}

async fn wait_for_outcome<F>(db: &WorkDb, attempt_id: &str, pred: F) -> crate::work::CiRepairOutcome
where
    F: Fn(&crate::work::CiRepairOutcome) -> bool,
{
    for _ in 0..50 {
        if let Some(outcome) = db.ci_repair_outcome(attempt_id).unwrap()
            && pred(&outcome)
        {
            return outcome;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    db.ci_repair_outcome(attempt_id)
        .unwrap()
        .expect("expected ci_repair_outcome row")
}

#[tokio::test]
async fn bandaid_classification_runs_through_declared_delivery_and_stop_routes() {
    let bandaid_json =
        r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n-max_lines: 3000\n+max_lines: 4000\n"}]"#;
    let real_fix_json =
        r#"[{"filename":"src/lib.rs","status":"modified","patch":"@@\n+fn repair_bug() -> bool { true }\n"}]"#;

    let cases: &[(&str, Result<&str, &str>, CiRepairBandaid)] = &[
        ("bandaid", Ok(bandaid_json), CiRepairBandaid::Detected),
        ("real_fix", Ok(real_fix_json), CiRepairBandaid::NotDetected),
        (
            "compare_err",
            Err("gh api compare failed"),
            CiRepairBandaid::Unavailable,
        ),
    ];

    for declared in [true, false] {
        for &(label, compare_res, expected) in cases {
            let workspace = tempdir().unwrap();
            let (_dir, db, _root_id, _rev_id, exec_id, attempt_id) =
                ci_fix_fixture(workspace.path(), "orig-sha", "orig-sha");

            let verifier = StubBranchVerifier::ok("feature");
            verifier.set_head_oid(Ok("repair-sha".into())).await;
            verifier.set_fresh_head_oid(Ok("repair-sha".into())).await;
            verifier
                .is_ancestor_results
                .lock()
                .await
                .insert(("orig-sha".into(), "repair-sha".into()), Ok(true));
            verifier.compare_files_results.lock().await.insert(
                ("orig-sha".into(), "repair-sha".into()),
                compare_res.map(str::to_owned).map_err(str::to_owned),
            );

            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR_URL)))
                .handler
                .with_branch_verifier(verifier.clone())
                .with_staged_revision_pushes(staged_revision_push(&exec_id, "repair-sha"));

            let outcome = if declared {
                handler
                    .finalize_declared_delivery(&db.get_execution(&exec_id).unwrap())
                    .await
            } else {
                handler
                    .finalize_pr_transition(&exec_id, PR_URL.into(), WorkerPrCompletionTarget::InReview, "stop")
                    .await
            };
            assert!(
                matches!(outcome, StopOutcome::PrDetected { .. }),
                "declared={declared} case={label}: unexpected {outcome:?}"
            );

            let stored = wait_for_outcome(&db, &attempt_id, |o| o.bandaid == expected).await;
            assert_eq!(
                stored.bandaid, expected,
                "declared={declared} case={label}: wrong bandaid"
            );

            // An Err on a subsequent fill must not overwrite an existing measured value.
            if expected != CiRepairBandaid::Unavailable {
                verifier.compare_files_results.lock().await.insert(
                    ("orig-sha".into(), "repair-sha".into()),
                    Err("transient network error".into()),
                );
                crate::pr_transition::fill_ci_repair_bandaid_for_execution(
                    &db,
                    verifier.as_ref(),
                    &db.get_execution(&exec_id).unwrap(),
                    PR_URL,
                )
                .await;
                let after_err = db.ci_repair_outcome(&attempt_id).unwrap().unwrap();
                assert_eq!(
                    after_err.bandaid, expected,
                    "declared={declared} case={label}: Err must not overwrite measured bandaid"
                );
            }
        }
    }
}

#[tokio::test]
async fn pure_rebase_exclusion_is_independent_of_reviewer_enqueue() {
    #[derive(Clone, Copy)]
    enum Gate {
        ReviewsOff,
        Parked,
        Merged,
    }
    for declared in [true, false] {
        for ci_state in ["success", "fail"] {
            for gate in [Gate::ReviewsOff, Gate::Parked, Gate::Merged] {
                let workspace = tempdir().unwrap();
                let (_dir, db, root_id, _rev_id, exec_id, attempt_id) =
                    ci_fix_fixture(workspace.path(), "orig-sha", "orig-sha");
                match gate {
                    Gate::Parked => {
                        // Revisions follow the parent PR; park the chain root.
                        db.park_work_item_as_actor(&root_id, true, Some("parked during repair"), "human")
                            .unwrap();
                    }
                    Gate::ReviewsOff | Gate::Merged => {}
                }

                let verifier = StubBranchVerifier::ok("feature");
                verifier.set_head_oid(Ok("rebased-sha".into())).await;
                verifier.set_fresh_head_oid(Ok("rebased-sha".into())).await;
                verifier.set_base_ref(Ok("main".into())).await;
                verifier
                    .diff_signature_results
                    .lock()
                    .await
                    .insert(("main".into(), "orig-sha".into()), Ok("same-sig".into()));
                verifier
                    .diff_signature_results
                    .lock()
                    .await
                    .insert(("main".into(), "rebased-sha".into()), Ok("same-sig".into()));

                // Reviewer enqueue is off: this is the production kill-switch /
                // parked / already-merged case the measurement step must cover.
                let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR_URL)))
                    .handler
                    .with_branch_verifier(verifier)
                    .with_staged_revision_pushes(staged_revision_push(&exec_id, "rebased-sha"))
                    .with_enable_revision_triggered_reviews(false);

                let handler = if matches!(gate, Gate::Merged) {
                    handler.with_merge_probe(Arc::new(FixedStateProbe(
                        boss_observation_contracts::PrLifecycleState::Merged,
                    )))
                } else {
                    handler
                };

                let target = match gate {
                    Gate::Merged => WorkerPrCompletionTarget::Done,
                    Gate::ReviewsOff | Gate::Parked => WorkerPrCompletionTarget::InReview,
                };
                let outcome = if declared {
                    handler
                        .finalize_declared_delivery(&db.get_execution(&exec_id).unwrap())
                        .await
                } else {
                    handler
                        .finalize_pr_transition(&exec_id, PR_URL.into(), target, "stop")
                        .await
                };
                match gate {
                    Gate::Merged => assert!(
                        matches!(outcome, StopOutcome::PrMerged { .. } | StopOutcome::PrDetected { .. }),
                        "declared={declared} ci={ci_state} merged: unexpected {outcome:?}"
                    ),
                    Gate::ReviewsOff | Gate::Parked => assert!(
                        matches!(outcome, StopOutcome::PrDetected { .. }),
                        "declared={declared} ci={ci_state}: unexpected {outcome:?}"
                    ),
                }

                let stored =
                    wait_for_outcome(&db, &attempt_id, |o| o.exclusion == Some(CiRepairExclusion::Rebase)).await;
                assert_eq!(
                    stored.exclusion,
                    Some(CiRepairExclusion::Rebase),
                    "declared={declared} ci={ci_state}: rebase exclusion must not depend on reviewer enqueue"
                );

                db.update_task_pr_poll_state(
                    &root_id,
                    PrPollStateInput {
                        pr_head_sha: Some("rebased-sha"),
                        ci_required_state: ci_state,
                        ..Default::default()
                    },
                )
                .unwrap();
                let after_poll = db.ci_repair_outcome(&attempt_id).unwrap().unwrap();
                let expected_ci = if ci_state == "success" {
                    Some(CiRepairCiResult::Success)
                } else {
                    Some(CiRepairCiResult::Fail)
                };
                assert_eq!(after_poll.ci_result, expected_ci);
                assert_eq!(after_poll.exclusion, Some(CiRepairExclusion::Rebase));

                let totals = db.ci_repair_outcome_totals_for_roots(&[&root_id]).unwrap();
                let row = totals.get(&root_id).unwrap();
                assert_eq!(row.countable, 0, "declared={declared} ci={ci_state}");
                assert_eq!(row.excluded_rebase, 1, "declared={declared} ci={ci_state}");
            }
        }
    }
}

#[tokio::test]
async fn pure_rebase_exclusion_applies_to_ci_remediation_executions() {
    let workspace = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("RepairProd")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name("parent-pr")
                .description("parent")
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR_URL.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let attempt = db
        .insert_ci_remediation(CiRemediationInsertInput {
            product_id: product.id,
            work_item_id: chore.id.clone(),
            pr_url: PR_URL.into(),
            pr_number: 4126,
            head_branch: "feature".into(),
            head_sha_at_trigger: "orig-sha".into(),
            attempt_kind: "fix".into(),
            consumes_budget: 1,
            failed_checks: "[]".into(),
            failure_kind: "pr_branch_ci".into(),
            before_commit_sha: None,
        })
        .unwrap()
        .unwrap();
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::CiRemediation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let (exec, run) = db
        .start_execution_run(
            &exec.id,
            "agent-1",
            "repo-1",
            "lease-1",
            "ws-1",
            &workspace.path().display().to_string(),
        )
        .unwrap();
    db.set_execution_pr_head_before(&exec.id, "orig-sha").unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::WaitingHuman)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    db.mark_ci_remediation_running(&attempt.id, "lease-1", "ws-1", &exec.id)
        .unwrap();

    let verifier = StubBranchVerifier::ok("feature");
    verifier.set_head_oid(Ok("rebased-sha".into())).await;
    verifier.set_fresh_head_oid(Ok("rebased-sha".into())).await;
    verifier.set_base_ref(Ok("main".into())).await;
    verifier
        .diff_signature_results
        .lock()
        .await
        .insert(("main".into(), "orig-sha".into()), Ok("same-sig".into()));
    verifier
        .diff_signature_results
        .lock()
        .await
        .insert(("main".into(), "rebased-sha".into()), Ok("same-sig".into()));

    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR_URL)))
        .handler
        .with_branch_verifier(verifier)
        .with_enable_revision_triggered_reviews(false);
    let outcome = handler
        .finalize_pr_transition(&exec.id, PR_URL.into(), WorkerPrCompletionTarget::InReview, "stop")
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");

    let stored = wait_for_outcome(&db, &attempt.id, |o| o.exclusion == Some(CiRepairExclusion::Rebase)).await;
    assert_eq!(stored.exclusion, Some(CiRepairExclusion::Rebase));
}

#[tokio::test]
async fn rebased_bandaid_compare_isolates_worker_change_via_base_ref() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _root_id, _rev_id, exec_id, attempt_id) = ci_fix_fixture(workspace.path(), "orig-sha", "orig-sha");

    let before_base_compare = r#"[
        {"filename":"src/app.rs","status":"modified","patch":"@@ -1,3 +1,4 @@\n+fn original_pr_change() {}\n"},
        {"filename":"tests/foo.rs","status":"modified","patch":"@@ -1,2 +1,4 @@\n+#[test]\n+fn test_feature() {}\n"}
    ]"#;
    let after_base_compare_bandaid = r#"[
        {"filename":"src/app.rs","status":"modified","patch":"@@ -40,3 +40,4 @@\n+fn original_pr_change() {}\n"},
        {"filename":"tests/foo.rs","status":"modified","patch":"@@ -20,2 +20,5 @@\n+#[test]\n+#[ignore]\n+fn test_feature() {}\n"}
    ]"#;

    let verifier = StubBranchVerifier::ok("feature");
    verifier.set_head_oid(Ok("rebased-fix-sha".into())).await;
    verifier.set_fresh_head_oid(Ok("rebased-fix-sha".into())).await;
    verifier.set_base_ref(Ok("main".into())).await;
    // Worker rebased onto main before pushing, so orig-sha is NOT an ancestor of rebased-fix-sha.
    verifier
        .is_ancestor_results
        .lock()
        .await
        .insert(("orig-sha".into(), "rebased-fix-sha".into()), Ok(false));
    verifier
        .compare_files_results
        .lock()
        .await
        .insert(("main".into(), "orig-sha".into()), Ok(before_base_compare.into()));
    verifier.compare_files_results.lock().await.insert(
        ("main".into(), "rebased-fix-sha".into()),
        Ok(after_base_compare_bandaid.into()),
    );

    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR_URL)))
        .handler
        .with_branch_verifier(verifier)
        .with_staged_revision_pushes(staged_revision_push(&exec_id, "rebased-fix-sha"));

    let outcome = handler
        .finalize_declared_delivery(&db.get_execution(&exec_id).unwrap())
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");

    let stored = wait_for_outcome(&db, &attempt_id, |o| o.bandaid == CiRepairBandaid::Detected).await;
    assert_eq!(stored.bandaid, CiRepairBandaid::Detected);
}

#[tokio::test]
async fn merge_cancellation_classifies_recorded_heads() {
    for rebase in [false, true] {
        for (patch, expected) in [
            ("+#[ignore]", CiRepairBandaid::Detected),
            ("+fn repair() {}", CiRepairBandaid::NotDetected),
        ] {
            let workspace = tempdir().unwrap();
            let (_dir, db, root, _, exec, attempt) = ci_fix_fixture(workspace.path(), "orig", "orig");
            db.update_task_pr_poll_state(
                &root,
                PrPollStateInput {
                    pr_head_sha: Some("repair"),
                    ci_required_state: "success",
                    ..Default::default()
                },
            )
            .unwrap();
            db.set_revision_stop_contributed_head(&exec, "repair").unwrap();
            let verifier = StubBranchVerifier::ok("feature");
            verifier.set_base_ref(Ok("main".into())).await;
            if rebase {
                for head in ["orig", "repair"] {
                    verifier
                        .diff_signature_results
                        .lock()
                        .await
                        .insert(("main".into(), head.into()), Ok("identical".into()));
                }
            }
            verifier
                .is_ancestor_results
                .lock()
                .await
                .insert(("orig".into(), "repair".into()), Ok(true));
            verifier.compare_files_results.lock().await.insert(
                ("orig".into(), "repair".into()),
                Ok(
                    serde_json::json!([{"filename":"src/lib.rs","status":"modified","patch":format!("@@\n{patch}\n")}])
                        .to_string(),
                ),
            );
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR_URL)))
                .handler
                .with_branch_verifier(verifier);
            let cancelled = db.cancel_execution(&exec).unwrap();
            handler
                .record_parent_pr_merge_cancellation(&cancelled, ExecutionStatus::WaitingHuman, &root)
                .await;
            let outcome = db.ci_repair_outcome(&attempt).unwrap().unwrap();
            assert_eq!(outcome.ci_result, Some(CiRepairCiResult::Success));
            if rebase {
                assert_eq!(outcome.exclusion, Some(CiRepairExclusion::Rebase));
            } else {
                assert_eq!(outcome.bandaid, expected);
            }
        }
    }
}

#[tokio::test]
async fn incomplete_signature_does_not_exclude_a_repair() {
    for files in [
        serde_json::json!([{"filename":"model.bin","status":"modified","patch":null}]),
        serde_json::Value::Array(
            (0..300)
                .map(|i| serde_json::json!({"filename":format!("{i}.rs"),"status":"modified","patch":"@@\n+x\n"}))
                .collect(),
        ),
    ] {
        let signature = crate::diff_signature_from_json(&files.to_string());
        assert!(signature.is_err());
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, exec, attempt) = ci_fix_fixture(workspace.path(), "orig", "orig");
        let verifier = StubBranchVerifier::ok("feature");
        verifier.set_base_ref(Ok("main".into())).await;
        for head in ["orig", "repair"] {
            verifier
                .diff_signature_results
                .lock()
                .await
                .insert(("main".into(), head.into()), Err("incomplete compare".into()));
        }
        db.record_worker_pr_completion(
            &exec,
            PR_URL,
            Some("repair"),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap();
        crate::pr_transition::fill_ci_repair_bandaid_for_execution(
            &db,
            verifier.as_ref(),
            &db.get_execution(&exec).unwrap(),
            PR_URL,
        )
        .await;
        assert_eq!(db.ci_repair_outcome(&attempt).unwrap().unwrap().exclusion, None);
    }
}

#[tokio::test]
async fn declared_no_push_outcomes_are_retained() {
    for blocked in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, root, _, exec, attempt) = ci_fix_fixture(workspace.path(), "orig", "orig");
        let verifier = StubBranchVerifier::ok("feature");
        verifier.set_head_oid(Ok("orig".into())).await;
        verifier.set_fresh_head_oid(Ok("orig".into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier);
        let _bookmark = seed_empty_execution_bookmark(&db, &exec).await;
        db.set_execution_stop_seen(&exec).unwrap();
        if blocked {
            let payload =
                serde_json::json!({"outcome":"blocked","summary":"required credential unavailable"}).to_string();
            db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                execution_id: &exec,
                work_item_id: &db.get_execution(&exec).unwrap().work_item_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "blocked-no-push",
            })
            .unwrap()
            .unwrap();
            handler
                .finalize_declared_run_done(&exec, boss_protocol::RunDoneOutcome::Blocked)
                .await;
        } else {
            declare_no_changes_needed(&db, &exec);
            handler
                .finalize_declared_run_done(&exec, boss_protocol::RunDoneOutcome::NoChangesNeeded)
                .await;
            handler.on_stop(&exec).await;
        }
        let outcome = db
            .ci_repair_outcome(&attempt)
            .unwrap()
            .expect("terminal declaration retains attempt");
        assert_eq!(outcome.exclusion, Some(CiRepairExclusion::NoPush));
        assert_eq!(outcome.repair_head, None);
        assert_eq!(
            db.ci_repair_outcome_totals_for_roots(&[&root]).unwrap()[&root].excluded_no_push,
            1
        );
    }
}
