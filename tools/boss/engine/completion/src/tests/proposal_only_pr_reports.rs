//! Reader retirement and rollback through production completion boundaries.
use super::*;

const PR: &str = "https://github.com/spinyfin/mono/pull/458";

fn normal_flags(dir: &Path) -> Arc<crate::feature_flags::FeatureFlagsStore> {
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(dir.join("flags.toml")));
    flags.load().unwrap();
    flags
}

fn report_pr(db: &WorkDb, execution: &str, item: &str) -> boss_protocol::WorkerProposal {
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: execution,
        work_item_id: item,
        kind: ProposalKind::PrCreated,
        payload_json: &serde_json::json!({"pr_url": PR}).to_string(),
        idempotency_key: "published-pr",
    })
    .unwrap()
    .unwrap()
    .proposal
}

fn declare_delivery(db: &WorkDb, execution: &str, item: &str) {
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: execution,
        work_item_id: item,
        kind: ProposalKind::RunDone,
        payload_json: r#"{"outcome":"delivered","summary":"Published and verified"}"#,
        idempotency_key: "done",
    })
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn artifact_and_prose_reports_are_ignored_and_rollback_restores_each_reader() {
    for prose in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, item, execution) = fixture(workspace.path());
        let out = tempdir().unwrap();
        if prose {
            write_assistant_transcript(&db, workspace.path(), &execution, &format!("Done.\n\n{PR}"));
        } else {
            std::fs::write(
                crate::structured_output::path_for(
                    out.path(),
                    &execution,
                    crate::structured_output::StructuredOutputKind::PrUrl,
                ),
                serde_json::json!({"pr_url": PR}).to_string(),
            )
            .unwrap();
        }
        let flags = normal_flags(out.path());
        let detector = StubPrDetector::ok(None);
        let handler = TestHarness::new(db.clone(), detector)
            .handler
            .with_feature_flags(flags.clone())
            .with_structured_output_dir(out.path().to_path_buf())
            .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
                &execution,
                &BranchNaming::BossExecPrefix,
                None,
            )));
        let outcome = handler.on_stop(&execution).await;
        assert!(db.get_execution(&execution).unwrap().status.is_live(), "{outcome:?}");
        assert!(handler.staged_pr_urls.candidates(&execution).is_empty());
        assert_eq!(db.task_pr_url(&item).unwrap(), None);
        let outcome = handler.recheck_for_pr(&execution).await;
        assert!(db.get_execution(&execution).unwrap().status.is_live(), "{outcome:?}");
        assert!(handler.staged_pr_urls.candidates(&execution).is_empty());

        // The master rollback also restores the old instructions and their
        // consumers for an already-running old worker.
        flags.set("worker_terminal_protocol", false).unwrap();
        declare_delivery(&db, &execution, &item);
        let outcome = handler.on_stop(&execution).await;
        assert!(
            matches!(outcome, StopOutcome::ReviewerEnqueued { ref pr_url } if pr_url == PR),
            "{outcome:?}"
        );
        assert_eq!(db.task_pr_url(&item).unwrap().as_deref(), Some(PR));
    }
}

#[tokio::test]
async fn live_reader_toggle_excludes_already_staged_legacy_reports_without_destroying_them() {
    use crate::pr_url_capture::StagedPrUrlOrigin;
    for origin in [StagedPrUrlOrigin::Artifact, StagedPrUrlOrigin::DriverProse] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, execution) = fixture(workspace.path());
        let flags = normal_flags(workspace.path());
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_feature_flags(flags.clone())
            .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
                &execution,
                &BranchNaming::BossExecPrefix,
                None,
            )));
        handler
            .staged_pr_urls
            .record_command_observation_with_origin(&execution, PR, true, origin);
        let run = db.get_execution(&execution).unwrap();
        flags.set("proposal_only_pr_reports", false).unwrap();
        assert_eq!(
            handler
                .verified_staged_pr_url(&execution, &run, "test")
                .await
                .as_deref(),
            Some(PR)
        );
        flags.set("proposal_only_pr_reports", true).unwrap();
        assert_eq!(handler.verified_staged_pr_url(&execution, &run, "test").await, None);
        flags.set("proposal_only_pr_reports", false).unwrap();
        assert_eq!(
            handler
                .verified_staged_pr_url(&execution, &run, "test")
                .await
                .as_deref(),
            Some(PR)
        );
    }
}

#[tokio::test]
async fn declared_delivery_requires_own_report_at_submission_stop_and_recheck() {
    for revision in [false, true] {
        for boundary in ["submit", "stop", "recheck"] {
            let workspace = tempdir().unwrap();
            let (_dir, db, _, item, execution) = if revision {
                revision_fixture(workspace.path(), PR, "old-head")
            } else {
                fixture(workspace.path())
            };
            let verifier =
                StubBranchVerifier::ok(&expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None));
            verifier.set_head_oid(Ok("published-head".into())).await;
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(Some(PR)))
                .handler
                .with_feature_flags(normal_flags(workspace.path()))
                .with_branch_verifier(verifier);
            // Even verified publication or a revision's existing binding is not
            // a substitute for this execution's explicit report.
            handler.staged_pr_urls.record_command_observation(&execution, PR, true);
            declare_delivery(&db, &execution, &item);
            let outcome = match boundary {
                "submit" => {
                    handler
                        .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
                        .await
                }
                "stop" => handler.on_stop(&execution).await,
                _ => handler.recheck_for_pr(&execution).await,
            };
            assert!(
                matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail } if detail.contains("pr-created")),
                "{revision}/{boundary}: {outcome:?}"
            );
            assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Failed);
        }
    }
}

#[tokio::test]
async fn applied_report_survives_restart_duplicate_submission_and_declared_delivery_retry() {
    for revision in [false, true] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, item, execution) = if revision {
            revision_fixture(workspace.path(), PR, "old-head")
        } else {
            fixture(workspace.path())
        };
        let original = report_pr(&db, &execution, &item);
        assert_eq!(report_pr(&db, &execution, &item).id, original.id);
        assert_eq!(original.state, ProposalState::Applied);
        declare_delivery(&db, &execution, &item);
        if revision {
            // Durable Stop-stamped publication evidence survives the restart
            // alongside the applied reports; in-memory staging does not.
            db.set_revision_stop_contributed_head(&execution, "published-head")
                .unwrap();
        }
        let flags = normal_flags(workspace.path());
        flags.set("proposal_only_pr_reports", false).unwrap();
        flags.set("proposal_only_pr_reports", true).unwrap();
        drop(flags);
        // Recreate both the database connection pool and completion handler:
        // only persisted proposals and flags survive, never staging evidence.
        let restored_db =
            Arc::new(boss_work_db::test_support::open_with_cached_schema(_dir.path().join("boss.db")).unwrap());
        let verifier = StubBranchVerifier::ok(&expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None));
        verifier.set_head_oid(Ok("published-head".into())).await;
        let detector = StubPrDetector::ok(None);
        let handler = TestHarness::new(restored_db.clone(), detector.clone())
            .handler
            .with_feature_flags(normal_flags(workspace.path()))
            .with_branch_verifier(verifier);
        let outcome = handler
            .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert!(
            matches!(outcome, StopOutcome::PrDetected { ref pr_url } if pr_url == PR),
            "{outcome:?}"
        );
        assert_eq!(
            restored_db.get_execution(&execution).unwrap().status,
            ExecutionStatus::Completed
        );
        assert_eq!(detector.call_count(), 0);
        assert!(matches!(
            handler
                .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
                .await,
            StopOutcome::AlreadyTerminal
        ));
    }
}

#[tokio::test]
async fn invalid_report_cannot_be_replaced_by_legacy_delivery_evidence() {
    for invalid in ["rejected", "malformed", "unassociated"] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, item, execution) = fixture(workspace.path());
        let report = report_pr(&db, &execution, &item);
        if invalid == "rejected" {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE worker_proposals SET state = 'rejected' WHERE id = ?1",
                    [&report.id],
                )
                .unwrap();
        } else if invalid == "malformed" {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE worker_proposals SET payload_json = '{}' WHERE id = ?1",
                    [&report.id],
                )
                .unwrap();
        }
        let head = if invalid == "unassociated" {
            "someone-elses-branch".to_owned()
        } else {
            expected_branch_name(&execution, &BranchNaming::BossExecPrefix, None)
        };
        let detector = StubPrDetector::ok(Some(PR));
        let handler = TestHarness::new(db.clone(), detector.clone())
            .handler
            .with_feature_flags(normal_flags(workspace.path()))
            .with_branch_verifier(StubBranchVerifier::ok(&head));
        declare_delivery(&db, &execution, &item);
        let outcome = handler
            .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert!(
            matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
            "{invalid}: {outcome:?}"
        );
        assert_eq!(detector.call_count(), 0);
        assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Failed);
    }
}

#[tokio::test]
async fn reader_flag_rollback_restores_declared_delivery_without_a_report() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, item, execution) = fixture(workspace.path());
    let flags = normal_flags(workspace.path());
    flags.set("proposal_only_pr_reports", false).unwrap();
    let out = tempdir().unwrap();
    std::fs::write(
        crate::structured_output::path_for(
            out.path(),
            &execution,
            crate::structured_output::StructuredOutputKind::PrUrl,
        ),
        serde_json::json!({"pr_url": PR}).to_string(),
    )
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let handler = TestHarness::new(db.clone(), detector.clone())
        .handler
        .with_feature_flags(flags)
        .with_structured_output_dir(out.path().to_path_buf())
        .with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
            &execution,
            &BranchNaming::BossExecPrefix,
            None,
        )));
    declare_delivery(&db, &execution, &item);
    let outcome = handler
        .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, StopOutcome::PrDetected { ref pr_url } if pr_url == PR),
        "{outcome:?}"
    );
    assert_eq!(detector.call_count(), 0);
}

#[tokio::test]
async fn no_change_and_blocked_declarations_do_not_require_pr_reports() {
    for outcome in [
        boss_protocol::RunDoneOutcome::NoChangesNeeded,
        boss_protocol::RunDoneOutcome::Blocked,
    ] {
        let workspace = tempdir().unwrap();
        let (_dir, db, _, _, execution) = fixture(workspace.path());
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_feature_flags(normal_flags(workspace.path()));
        let result = handler.finalize_declared_run_done(&execution, outcome).await;
        if outcome == boss_protocol::RunDoneOutcome::NoChangesNeeded {
            assert!(matches!(result, StopOutcome::AwaitingInput), "{result:?}");
            assert!(db.get_execution(&execution).unwrap().status.is_live());
        } else {
            assert!(
                matches!(result, StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail } if detail.contains("worker declared it could not complete")),
                "{result:?}"
            );
            assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Failed);
        }
    }
}

#[tokio::test]
async fn recheck_of_stamped_delivery_without_a_report_retires_a_merge_conflict_attempt() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, _, execution, attempt) = conflict_revision_fixture(workspace.path(), PR, "old-head");
    declare_delivery(&db, &execution, &db.get_execution(&execution).unwrap().work_item_id);
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_feature_flags(normal_flags(workspace.path()));
    let outcome = handler.recheck_for_pr(&execution).await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail } if detail.contains("pr-created")),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Failed);
    let row = db.get_conflict_resolution(&attempt).unwrap().unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.failure_reason.as_deref(), Some(CONFLICT_NO_PUSH_REASON));
    assert!(matches!(
        handler
            .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
            .await,
        StopOutcome::AlreadyTerminal
    ));
    assert_eq!(db.get_conflict_resolution(&attempt).unwrap().unwrap().status, "failed");
}

#[tokio::test]
async fn ci_remediation_retrigger_can_declare_delivered_against_the_bound_pr() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, item, execution, attempt) = ci_remediation_fixture(workspace.path());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET attempt_kind = 'retrigger' WHERE id = ?1",
            [&attempt],
        )
        .unwrap();
    declare_delivery(&db, &execution, &item);
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_feature_flags(normal_flags(workspace.path()));
    let outcome = handler
        .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, StopOutcome::PrDetected { ref pr_url } if pr_url == "https://github.com/spinyfin/mono/pull/88"),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Completed);
}

#[tokio::test]
async fn proposal_association_outage_keeps_delivery_pending_until_verification_recovers() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, item, execution) = fixture(workspace.path());
    report_pr(&db, &execution, &item);
    declare_delivery(&db, &execution, &item);
    let detector = StubPrDetector::ok(Some(PR));
    let handler = TestHarness::new(db.clone(), detector.clone())
        .handler
        .with_feature_flags(normal_flags(workspace.path()))
        .with_branch_verifier(StubBranchVerifier::err("GitHub unavailable"));
    let outcome = handler
        .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::DetectorFailed), "{outcome:?}");
    assert!(db.get_execution(&execution).unwrap().status.is_live());
    assert_eq!(detector.call_count(), 0);
    let handler = handler.with_branch_verifier(StubBranchVerifier::ok(&expected_branch_name(
        &execution,
        &BranchNaming::BossExecPrefix,
        None,
    )));
    let outcome = handler.recheck_for_pr(&execution).await;
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { ref pr_url } if pr_url == PR),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Completed);
}
