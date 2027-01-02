//! Ordinary review revisions complete once published on the PR when
//! `ordinary_revision_skip_mergeability_gate` is enabled; conflict repairs
//! still require GitHub mergeability verification, and turning the flag off
//! restores the mergeability gate for all revisions.
use super::super::ConflictDeliveryDecision;
use super::*;

fn flags_with_skip_gate(dir: &std::path::Path, enabled: bool) -> Arc<crate::feature_flags::FeatureFlagsStore> {
    // Keep TestHarness terminal-protocol seams off. A production-default store
    // would require an applied pr-created report before the mergeability gate
    // this helper is meant to isolate.
    let store = super::harness_feature_flags(dir.join("flags.toml"));
    store
        .set(
            boss_feature_flags::ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG,
            enabled,
        )
        .unwrap();
    Arc::new(store)
}

#[tokio::test]
async fn conflict_failure_names_diagnosed_files_or_explains_missing_diagnosis() {
    for diagnosed in [false, true] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, _product, _, _, execution, attempt) =
            conflict_revision_fixture(workspace.path(), pr, "old-head");
        if diagnosed {
            db.set_conflict_resolution_diagnosis(
                &attempt,
                r#"{"schema_version":1,"base_sha":"base","head_sha":"head","files":[{"path":"src/review.rs","shape":"content"},{"path":"src/other.rs","shape":"content"}],"error":null}"#,
            )
            .unwrap();
        }
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("pushed-head".into())).await;
        let handler = TestHarness::new(db, StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(conflict_delivery::published_verifier(verifier, Ok("pushed-head")))
            .with_merge_probe(conflict_delivery::published_probe(
                Arc::new(FixedMergeabilityProbe {
                    mergeability: OpenPrMergeability::Conflict,
                }),
                "pushed-head",
            ));
        let outcome = handler
            .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        let StopOutcome::ConflictDeliveryUnverified { detail } = outcome else {
            panic!("{outcome:?}")
        };
        assert!(!detail.contains("jj "), "must not contain jj instructions: {detail}");
        if diagnosed {
            assert!(detail.contains("Known conflicting files:"), "{detail}");
            assert!(detail.contains("src/review.rs"), "{detail}");
            assert!(detail.contains("src/other.rs"), "{detail}");
        } else {
            assert!(detail.contains("Conflicting files were not captured"), "{detail}");
        }
    }
}

#[tokio::test]
async fn ordinary_revision_completes_regardless_of_mergeability_at_every_boundary() {
    for boundary in ["declared", "stop", "no-op"] {
        for mergeability in [
            OpenPrMergeability::Conflict,
            OpenPrMergeability::Unknown,
            OpenPrMergeability::Clean,
        ] {
            let workspace = tempdir().unwrap();
            let pr = "https://github.com/spinyfin/mono/pull/2070";
            let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
            let verifier = StubBranchVerifier::ok("my-feature");
            verifier.set_head_oid(Ok("rebased-head".into())).await;
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
                .handler
                .with_branch_verifier(verifier)
                .with_merge_probe(conflict_delivery::published_probe(
                    Arc::new(FixedMergeabilityProbe { mergeability }),
                    "rebased-head",
                ))
                .with_conflict_unknown_backoff(std::time::Duration::ZERO);
            let outcome = match boundary {
                "declared" => {
                    handler
                        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
                        .await
                }
                "stop" => {
                    handler
                        .finalize_pr_transition(&execution_id, pr.into(), WorkerPrCompletionTarget::InReview, "test")
                        .await
                }
                _ => {
                    declare_no_changes_needed(&db, &execution_id);
                    handler
                        .finalize_no_op_completion(
                            &db.get_execution(&execution_id).unwrap(),
                            Some(ContributionEvidence::ProvenAbsent),
                            None,
                        )
                        .await
                }
            };
            let execution = db.get_execution(&execution_id).unwrap();
            assert_eq!(
                execution.status,
                ExecutionStatus::Completed,
                "{boundary} / {mergeability:?}: {outcome:?}"
            );
            if boundary != "no-op" {
                assert_eq!(
                    execution.pr_head_after.as_deref(),
                    Some("rebased-head"),
                    "{boundary} / {mergeability:?} must record pr_head_after"
                );
            }
        }
    }
}

#[tokio::test]
async fn ordinary_revision_requires_mergeability_when_flag_is_off() {
    for boundary in ["declared", "stop", "no-op"] {
        for mergeability in [
            OpenPrMergeability::Conflict,
            OpenPrMergeability::Unknown,
            OpenPrMergeability::Clean,
        ] {
            let workspace = tempdir().unwrap();
            let pr = "https://github.com/spinyfin/mono/pull/2070";
            let (_dir, db, _, revision, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
            let verifier = StubBranchVerifier::ok("my-feature");
            verifier.set_head_oid(Ok("rebased-head".into())).await;
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
                .handler
                .with_feature_flags(flags_with_skip_gate(workspace.path(), false))
                .with_branch_verifier(verifier)
                .with_merge_probe(Arc::new(FixedMergeabilityProbe { mergeability }))
                .with_conflict_unknown_backoff(std::time::Duration::ZERO);
            let outcome = match boundary {
                "declared" => {
                    handler
                        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
                        .await
                }
                "stop" => {
                    handler
                        .finalize_pr_transition(&execution_id, pr.into(), WorkerPrCompletionTarget::InReview, "test")
                        .await
                }
                _ => {
                    declare_no_changes_needed(&db, &execution_id);
                    handler
                        .finalize_no_op_completion(
                            &db.get_execution(&execution_id).unwrap(),
                            Some(ContributionEvidence::ProvenAbsent),
                            None,
                        )
                        .await
                }
            };
            if mergeability == OpenPrMergeability::Clean {
                assert_eq!(
                    db.get_execution(&execution_id).unwrap().status,
                    ExecutionStatus::Completed,
                    "{boundary}: {outcome:?}"
                );
            } else {
                assert!(
                    matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
                    "{boundary}: {outcome:?}"
                );
                assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
                let WorkItem::Task(task) = db.get_work_item(&revision).unwrap() else {
                    panic!("revision missing")
                };
                assert_eq!(task.status, TaskStatus::Blocked);
            }
        }
    }
}

struct SettlingProbe(std::sync::atomic::AtomicUsize);

#[async_trait]
impl MergeProbe for SettlingProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let mergeability = if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            OpenPrMergeability::Unknown
        } else {
            OpenPrMergeability::Clean
        };
        let mut probe = FixedMergeabilityProbe { mergeability }.probe(url).await?;
        probe.head_ref_oid = Some("pushed-head".to_owned());
        Ok(probe)
    }
}

#[tokio::test]
async fn ordinary_revision_does_not_retry_unknown_when_flag_is_on_and_rechecks_when_off() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let probe = Arc::new(SettlingProbe(AtomicUsize::new(0)));
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_merge_probe(probe.clone())
        .with_conflict_unknown_backoff(std::time::Duration::ZERO);
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(probe.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().pr_head_after.as_deref(),
        Some("pushed-head")
    );

    // Flag off restores the retry loop.
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let probe = Arc::new(SettlingProbe(AtomicUsize::new(0)));
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_feature_flags(flags_with_skip_gate(workspace.path(), false))
        .with_merge_probe(probe.clone())
        .with_conflict_unknown_backoff(std::time::Duration::ZERO);
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(probe.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ordinary_revision_delivers_with_recorded_head_when_probe_fails() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("pushed-head".into())).await;
    verifier.set_fresh_head_oid(Ok("pushed-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone())
        .with_merge_probe(Arc::new(NoopMergeProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert_eq!(execution.pr_head_after.as_deref(), Some("pushed-head"));

    // Flag off restores the failure.
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db, StubPrDetector::ok(None))
        .handler
        .with_feature_flags(flags_with_skip_gate(workspace.path(), false))
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(NoopMergeProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail } if detail.contains("probe failed")),
        "{outcome:?}"
    );
}

struct HangingProbe;

#[async_trait]
impl MergeProbe for HangingProbe {
    async fn probe(&self, _url: &str) -> anyhow::Result<PrLifecycleProbe> {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_revision_delivers_with_recorded_head_when_mergeability_times_out() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("pushed-head".into())).await;
    verifier.set_fresh_head_oid(Ok("pushed-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone())
        .with_merge_probe(Arc::new(HangingProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert_eq!(execution.pr_head_after.as_deref(), Some("pushed-head"));

    // Flag off restores the timeout failure.
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_feature_flags(flags_with_skip_gate(workspace.path(), false))
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(HangingProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail } if detail.contains("timed out")),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn ordinary_revision_stop_ci_cleared_completes_without_head_movement() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("old-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(conflict_delivery::published_probe(
            Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Conflict,
            }),
            "old-head",
        ));
    let outcome = handler
        .finalize_pr_transition(
            &execution_id,
            pr.into(),
            WorkerPrCompletionTarget::InReview,
            "stop_ci_cleared",
        )
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert_eq!(execution.pr_head_after.as_deref(), Some("old-head"));
}

#[tokio::test]
async fn ordinary_revision_stop_with_nothing_published_still_fails() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("old-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(conflict_delivery::published_probe(
            Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Conflict,
            }),
            "old-head",
        ));
    let outcome = handler
        .finalize_pr_transition(&execution_id, pr.into(), WorkerPrCompletionTarget::InReview, "test")
        .await;
    assert_eq!(outcome, StopOutcome::AwaitingInput);
    assert_ne!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );

    let execution = db.get_execution(&execution_id).unwrap();
    let missing_pr = handler.conflict_delivery_decision(&execution, None).await;
    assert!(
        matches!(
            missing_pr,
            ConflictDeliveryDecision::Failed(StopOutcome::RunDoneDeclaredWithoutDelivery { .. })
        ),
        "{missing_pr:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn ordinary_revision_declared_delivery_with_nothing_published_still_fails() {
    for unpublished in ["conflict", "unknown", "error"] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("old-head".into())).await;
        verifier.set_fresh_head_oid(Ok("old-head".into())).await;
        let merge_probe: Arc<dyn MergeProbe> = match unpublished {
            "conflict" => conflict_delivery::published_probe(
                Arc::new(FixedMergeabilityProbe {
                    mergeability: OpenPrMergeability::Conflict,
                }),
                "old-head",
            ),
            "unknown" => conflict_delivery::published_probe(
                Arc::new(FixedMergeabilityProbe {
                    mergeability: OpenPrMergeability::Unknown,
                }),
                "old-head",
            ),
            _ => Arc::new(NoopMergeProbe),
        };
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(merge_probe);
        let outcome = handler
            .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert!(
            matches!(
                outcome,
                StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail }
                    if detail.contains("without proving publication") && detail.contains("old-head")
            ),
            "{unpublished}: {outcome:?}"
        );
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Failed,
            "{unpublished}"
        );
    }
}

#[tokio::test]
async fn ordinary_revision_declared_delivery_allows_metadata_without_head_move() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    db.mark_execution_metadata_fix_confirmed(&execution_id).unwrap();
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("old-head".into())).await;
    verifier.set_fresh_head_oid(Ok("old-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(conflict_delivery::published_probe(
            Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Conflict,
            }),
            "old-head",
        ));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
}

struct QueuedUnmovedProbe;

#[async_trait]
impl MergeProbe for QueuedUnmovedProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let mut probe = FixedMergeabilityProbe {
            mergeability: OpenPrMergeability::Conflict,
        }
        .probe(url)
        .await?;
        probe.head_ref_oid = Some("old-head".to_owned());
        probe.in_merge_queue = true;
        Ok(probe)
    }
}

#[tokio::test]
async fn ordinary_revision_declared_delivery_allows_queued_pr_without_head_move() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("old-head".into())).await;
    verifier.set_fresh_head_oid(Ok("old-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(QueuedUnmovedProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
}

#[tokio::test]
async fn ordinary_revision_uses_remote_head_when_github_head_reads_fail() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Err("github oid unavailable".into())).await;
    verifier
        .set_fresh_head_oid(Err("github fresh oid unavailable".into()))
        .await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_enable_revision_triggered_reviews(true)
        .with_branch_verifier(conflict_delivery::published_verifier(verifier, Ok("pushed-head")))
        .with_merge_probe(Arc::new(NoopMergeProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert_eq!(execution.pr_head_after.as_deref(), Some("pushed-head"));
}

#[tokio::test]
async fn ordinary_revision_fails_review_hold_when_every_head_read_fails() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Err("github oid unavailable".into())).await;
    verifier
        .set_fresh_head_oid(Err("github fresh oid unavailable".into()))
        .await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_enable_revision_triggered_reviews(true)
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(NoopMergeProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(
        matches!(
            outcome,
            StopOutcome::RunDoneDeclaredWithoutDelivery { ref detail }
                if detail.contains("head commit") && detail.contains("could not be read")
        ),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

struct LifecycleStateProbe(PrLifecycleState);

#[async_trait]
impl MergeProbe for LifecycleStateProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(url.to_owned())
            .state(self.0.clone())
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build())
    }
}

#[tokio::test]
async fn ordinary_revision_preserves_merged_and_closed_pr_outcomes() {
    for (state, expect_merged) in [
        (PrLifecycleState::Merged, true),
        (PrLifecycleState::ClosedUnmerged, false),
    ] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_merge_probe(Arc::new(LifecycleStateProbe(state)));
        let execution = db.get_execution(&execution_id).unwrap();
        let decision = handler.conflict_delivery_decision(&execution, Some(pr)).await;
        if expect_merged {
            assert!(matches!(decision, ConflictDeliveryDecision::Merged), "{decision:?}");
        } else {
            assert!(
                matches!(decision, ConflictDeliveryDecision::ClosedUnmerged),
                "{decision:?}"
            );
        }
    }
}

#[tokio::test]
async fn repaired_publication_requests_reconciliation_at_both_completion_boundaries() {
    for declared in [false, true] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/4415";
        let (_dir, db, _, _, execution) = revision_fixture(workspace.path(), pr, "old-head");
        let verifier = StubBranchVerifier::ok("feature");
        verifier.set_head_oid(Ok("repaired-head".into())).await;
        let harness = TestHarness::new(db, StubPrDetector::ok(None));
        let publisher = harness.publisher.clone();
        let handler = harness
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Clean,
            }));
        let outcome = if declared {
            handler
                .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
                .await
        } else {
            handler
                .finalize_pr_transition(&execution, pr.into(), WorkerPrCompletionTarget::InReview, "test")
                .await
        };
        assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
        // Declared delivery finishes admission in its post-effects task. A
        // bounded yield observes that task, without waiting for a poll tick.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !publisher.pr_reconcile_requests.lock().await.is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completion must wake reconciliation without a poll tick");
        assert_eq!(*publisher.pr_reconcile_requests.lock().await, vec![pr.to_owned()]);
    }
}

#[tokio::test]
async fn trivial_review_fix_completion_advances_held_intent_and_wakes_reconciliation() {
    for declared in [false, true] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/4415";
        let (_dir, db, _, revision, execution) = revision_fixture(workspace.path(), pr, "old-head");
        for unused in db.list_executions(Some(&revision)).unwrap() {
            if unused.id != execution && !unused.status.is_terminal() {
                db.mark_execution_redundant(&unused.id).unwrap();
            }
        }
        let root = db.review_cycle_root_id(&revision);
        db.record_merge_intent(&root, pr, Some("old-head")).unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET created_via = 'pr_review:findings' WHERE id = ?1",
            [&revision],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', review_cycle = 1, last_reviewed_sha = 'old-head' WHERE id = ?1",
            [&root],
        )
        .unwrap();
        conn.execute("UPDATE merge_intents SET reason = 'waiting_for_review_fix', created_at = '1',
            detail = 'The unchanged review-fix push does not resolve the findings; an authored fix or a clean review is required.' WHERE work_item_id = ?1", [&root]).unwrap();
        drop(conn);
        db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution,
            work_item_id: &revision,
            kind: ProposalKind::PrCreated,
            payload_json: &serde_json::json!({"pr_url": pr}).to_string(),
            idempotency_key: "published-fix",
        })
        .unwrap()
        .unwrap();
        // The owner responds to the unchanged-push hold by publishing an authored fix.
        let verifier = StubBranchVerifier::ok("feature");
        verifier.set_head_oid(Ok("fixed-head".into())).await;
        verifier.set_fresh_head_oid(Ok("fixed-head".into())).await;
        verifier.set_diff_line_count(Ok(5)).await;
        let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            workspace.path().join("flags.toml"),
        ));
        flags.load().unwrap();
        let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let publisher = harness.publisher.clone();
        let handler = harness
            .handler
            .with_feature_flags(flags)
            .with_branch_verifier(verifier)
            .with_enable_revision_triggered_reviews(true)
            .with_min_review_changed_lines(20)
            .with_merge_probe(Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Clean,
            }));
        let outcome = if declared {
            handler
                .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
                .await
        } else {
            // Under recovery-only enforcement an undeclared stop is deferred to
            // the backstop; this case exercises finalize_pr_transition for a declared run.
            crate::test_support::declare_delivered(&db, &execution);
            handler
                .finalize_pr_transition(&execution, pr.into(), WorkerPrCompletionTarget::InReview, "test")
                .await
        };
        assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while publisher.pr_reconcile_requests.lock().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completion must request reconciliation without a sweep");
        assert_eq!(
            db.review_skip_reason(&root, "fixed-head").unwrap().as_deref(),
            Some("trivial_diff"),
            "verdicts={:?}",
            db.review_verdicts_for_work_item(&root).unwrap()
        );
        let intent = db.active_merge_intent(&root, pr).unwrap().unwrap();
        assert_eq!(
            intent.approved_head_sha.as_deref(),
            Some("fixed-head"),
            "declared={declared}: {intent:?}"
        );
        assert_eq!(intent.reason, None);
        assert_eq!(*publisher.pr_reconcile_requests.lock().await, [pr.to_owned()]);
    }
}

struct FlipEligibleProbe {
    eligible: Arc<std::sync::atomic::AtomicBool>,
    flip: bool,
    head: &'static str,
}

#[async_trait]
impl MergeProbe for FlipEligibleProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        if self.flip {
            self.eligible.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        let mut probe = FixedMergeabilityProbe {
            mergeability: OpenPrMergeability::Clean,
        }
        .probe(url)
        .await?;
        probe.head_ref_oid = Some(self.head.to_owned());
        Ok(probe)
    }
}

fn recovery_flags_with_skip_gate(
    dir: &std::path::Path,
    skip_gate: bool,
) -> Arc<crate::feature_flags::FeatureFlagsStore> {
    let store = crate::feature_flags::FeatureFlagsStore::new(dir.join("flags.toml"));
    store.load().unwrap();
    store.set("pr_inference_recovery_only", true).unwrap();
    store
        .set(
            boss_feature_flags::ORDINARY_REVISION_SKIP_MERGEABILITY_GATE_FLAG,
            skip_gate,
        )
        .unwrap();
    Arc::new(store)
}

#[tokio::test]
async fn ordinary_revision_recovery_rechecks_authority_before_recording_head() {
    for (lose_authority, expect_recorded) in [(true, false), (false, true)] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
        let eligible_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let eligible = {
            let eligible_flag = eligible_flag.clone();
            move || eligible_flag.load(std::sync::atomic::Ordering::SeqCst)
        };
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("rebased-head".into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_feature_flags(recovery_flags_with_skip_gate(workspace.path(), true))
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(FlipEligibleProbe {
                eligible: eligible_flag,
                flip: lose_authority,
                head: "rebased-head",
            }));
        let execution = db.get_execution(&execution_id).unwrap();
        let decision = handler
            .conflict_delivery_decision_after_contribution(
                &execution,
                Some(pr),
                super::super::conflict_delivery_gate::ConflictDeliveryMode {
                    is_no_op: false,
                    contribution: None,
                    source: crate::recovery::RecoverySource::UndeclaredBackstop,
                    eligible: Some(&eligible),
                    at_stop: true,
                    recheck_authority: true,
                },
            )
            .await;
        if expect_recorded {
            assert!(
                matches!(
                    decision,
                    ConflictDeliveryDecision::Proceed {
                        verified_head: Some(ref head)
                    } if head == "rebased-head"
                ),
                "lose_authority={lose_authority}: {decision:?}"
            );
            assert_eq!(
                db.get_execution(&execution_id).unwrap().pr_head_after.as_deref(),
                Some("rebased-head")
            );
        } else {
            assert!(
                matches!(
                    decision,
                    ConflictDeliveryDecision::Unsettled(StopOutcome::AwaitingRunDoneDeclaration { .. })
                ),
                "lose_authority={lose_authority}: {decision:?}"
            );
            assert_eq!(
                db.get_execution(&execution_id).unwrap().pr_head_after,
                None,
                "must not record pr_head_after after authority is lost during probe"
            );
        }
    }
}

#[tokio::test]
async fn ordinary_revision_declared_delivery_records_head_without_authority_recheck() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("rebased-head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_feature_flags(recovery_flags_with_skip_gate(workspace.path(), true))
        .with_branch_verifier(verifier)
        .with_merge_probe(conflict_delivery::published_probe(
            Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Clean,
            }),
            "rebased-head",
        ));
    let execution = db.get_execution(&execution_id).unwrap();
    // No run_done declaration stamped: completion_authority would defer if called.
    let decision = handler.conflict_delivery_decision(&execution, Some(pr)).await;
    assert!(
        matches!(
            decision,
            ConflictDeliveryDecision::Proceed {
                verified_head: Some(ref head)
            } if head == "rebased-head"
        ),
        "{decision:?}"
    );
    assert_eq!(
        db.get_execution(&execution_id).unwrap().pr_head_after.as_deref(),
        Some("rebased-head")
    );
}

#[tokio::test]
async fn conflict_revision_and_flag_off_recheck_authority_before_recording_head() {
    for (is_conflict, skip_gate) in [(true, true), (false, false)] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, execution_id) = if is_conflict {
            let (dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
            (dir, db, execution_id)
        } else {
            let (dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
            (dir, db, execution_id)
        };
        let eligible_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let eligible = {
            let eligible_flag = eligible_flag.clone();
            move || eligible_flag.load(std::sync::atomic::Ordering::SeqCst)
        };
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("rebased-head".into())).await;
        let verifier: Arc<dyn BranchVerifier> = if is_conflict {
            conflict_delivery::published_verifier(verifier, Ok("rebased-head"))
        } else {
            verifier
        };
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_feature_flags(recovery_flags_with_skip_gate(workspace.path(), skip_gate))
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(FlipEligibleProbe {
                eligible: eligible_flag,
                flip: true,
                head: "rebased-head",
            }))
            .with_conflict_unknown_backoff(std::time::Duration::ZERO);
        let execution = db.get_execution(&execution_id).unwrap();
        let decision = handler
            .conflict_delivery_decision_after_contribution(
                &execution,
                Some(pr),
                super::super::conflict_delivery_gate::ConflictDeliveryMode {
                    is_no_op: false,
                    contribution: None,
                    source: crate::recovery::RecoverySource::UndeclaredBackstop,
                    eligible: Some(&eligible),
                    at_stop: true,
                    recheck_authority: true,
                },
            )
            .await;
        assert!(
            matches!(
                decision,
                ConflictDeliveryDecision::Unsettled(StopOutcome::AwaitingRunDoneDeclaration { .. })
            ),
            "is_conflict={is_conflict} skip_gate={skip_gate}: {decision:?}"
        );
        assert_eq!(
            db.get_execution(&execution_id).unwrap().pr_head_after,
            None,
            "is_conflict={is_conflict} skip_gate={skip_gate}: must not record pr_head_after"
        );
    }
}

#[tokio::test]
async fn absorbing_findings_revision_is_refused_on_no_contribution_stop_while_pr_still_conflicts() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/3401";
    let (_dir, db, product, revision, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let root = db.get_revision_chain_root_task_id(&revision).unwrap();
    let attempt = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product,
            work_item_id: root,
            pr_url: pr.into(),
            pr_number: 3401,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("old-head".into()),
        })
        .unwrap()
        .unwrap();
    db.set_conflict_resolution_revision_task_id(&attempt.id, &revision)
        .unwrap();

    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_merge_probe(Arc::new(FixedMergeabilityProbe {
            mergeability: OpenPrMergeability::Conflict,
        }))
        .with_conflict_unknown_backoff(std::time::Duration::ZERO);
    let execution = db.get_execution(&execution_id).unwrap();
    let refusal = handler
        .conflict_revision_stop_refusal(&execution_id, &execution, pr, None)
        .await;
    let Some((probe_text, fingerprint)) = refusal else {
        panic!("absorbing findings revision must get the GitHub-authoritative conflict refusal probe");
    };
    assert!(fingerprint.starts_with("conflict_unresolved:"), "{fingerprint}");
    assert!(probe_text.contains("CONFLICTING"), "{probe_text}");
}

#[tokio::test]
async fn absorbing_findings_revision_rejected_when_pushed_head_still_conflicts_and_queue_eviction_advances() {
    struct ConfigurableProbe {
        mergeability: OpenPrMergeability,
        head: &'static str,
        base: &'static str,
    }

    #[async_trait]
    impl MergeProbe for ConfigurableProbe {
        async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
            let status = match self.mergeability {
                OpenPrMergeability::Clean => boss_observation_contracts::OpenPrStatus::clean(),
                OpenPrMergeability::Conflict => boss_observation_contracts::OpenPrStatus::conflict_only(),
                OpenPrMergeability::Unknown => boss_observation_contracts::OpenPrStatus {
                    mergeability: OpenPrMergeability::Unknown,
                    ..boss_observation_contracts::OpenPrStatus::clean()
                },
            };
            Ok(PrLifecycleProbe::builder()
                .url(url.to_owned())
                .state(PrLifecycleState::Open(status))
                .head_ref_oid(self.head.to_owned())
                .base_ref_oid(self.base.to_owned())
                .labels(Vec::new())
                .review(boss_observation_contracts::PrReviewState::Unknown)
                .build())
        }
    }

    // Part 1: Absorbing findings revision declares Delivered while GitHub still reports
    // CONFLICTING — rejected with full rebase instructions.
    {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/3404";
        let (_dir, db, product, revision, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
        let root = db.get_revision_chain_root_task_id(&revision).unwrap();
        let attempt = db
            .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
                product_id: product,
                work_item_id: root,
                pr_url: pr.into(),
                pr_number: 3404,
                head_branch: "my-feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-1".into()),
                head_sha_before: Some("old-head".into()),
            })
            .unwrap()
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &revision)
            .unwrap();

        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("pushed-still-conflicting".into())).await;
        *verifier.remote_head_result.lock().await = Ok("pushed-still-conflicting".into());
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(ConfigurableProbe {
                mergeability: OpenPrMergeability::Conflict,
                head: "pushed-still-conflicting",
                base: "base-2",
            }))
            .with_conflict_unknown_backoff(std::time::Duration::ZERO);
        let outcome = handler
            .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        let StopOutcome::RunDoneDeclaredWithoutDelivery { detail } = outcome else {
            panic!("expected conflict rejection, got {outcome:?}");
        };
        assert!(detail.contains("CONFLICTING"), "{detail}");
        assert!(detail.contains("workspace local-rebase"), "{detail}");
        assert!(detail.contains("pr update"), "{detail}");
        assert!(detail.contains("MERGEABLE"), "{detail}");
        assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    }

    // Part 2: Absorbing findings revision linked to a trunk_queue_eviction attempt whose base
    // advanced without moving the PR head — rejected even though GitHub reports MERGEABLE.
    {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/3405";
        let (_dir, db, product, revision, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
        let root = db.get_revision_chain_root_task_id(&revision).unwrap();
        let attempt = db
            .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
                product_id: product,
                work_item_id: root.clone(),
                pr_url: pr.into(),
                pr_number: 3405,
                head_branch: "my-feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-1".into()),
                head_sha_before: Some("old-head".into()),
            })
            .unwrap()
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET event_source = ?2 WHERE id = ?1",
                rusqlite::params![attempt.id, crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION],
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &revision)
            .unwrap();
        // Simulate a clean mergeability sweep running `retire_stale_pending_conflict_attempts`
        // while the absorbing revision is still in_review with a restarted queued writer:
        // the attempt must survive so the completion gate below still enforces head movement.
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_executions (id, work_item_id, repo_remote_url, kind, status, created_at)
                 SELECT 'exec_prior_completed', work_item_id, repo_remote_url, 'revision_implementation', 'completed',
                        '2026-12-03T00:00:00Z'
                 FROM work_executions WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();
        assert_eq!(
            db.retire_stale_pending_conflict_attempts(&root, true).unwrap(),
            0,
            "clean sweep must not abandon queue-eviction attempt linked to restarted in_review absorbing revision"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();

        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("old-head".into())).await;
        *verifier.remote_head_result.lock().await = Ok("old-head".into());
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(ConfigurableProbe {
                mergeability: OpenPrMergeability::Clean,
                head: "old-head",
                base: "base-2",
            }))
            .with_conflict_unknown_backoff(std::time::Duration::ZERO);
        let outcome = handler
            .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        let StopOutcome::RunDoneDeclaredWithoutDelivery { detail } = outcome else {
            panic!("expected queue-eviction unmoved-head rejection, got {outcome:?}");
        };
        assert!(detail.contains("evicted this PR at head old-head"), "{detail}");
        assert!(detail.contains("workspace local-rebase"), "{detail}");
        assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    }

    // Part 3: Once the absorbing revision pushes a moved head that GitHub reports Clean,
    // delivery succeeds.
    {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/3406";
        let (_dir, db, product, revision, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
        let root = db.get_revision_chain_root_task_id(&revision).unwrap();
        let attempt = db
            .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
                product_id: product,
                work_item_id: root,
                pr_url: pr.into(),
                pr_number: 3406,
                head_branch: "my-feature".into(),
                base_branch: "main".into(),
                base_sha_at_trigger: Some("base-1".into()),
                head_sha_before: Some("old-head".into()),
            })
            .unwrap()
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET event_source = ?2 WHERE id = ?1",
                rusqlite::params![attempt.id, crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION],
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &revision)
            .unwrap();

        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("new-rebased-head".into())).await;
        *verifier.remote_head_result.lock().await = Ok("new-rebased-head".into());
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(Arc::new(ConfigurableProbe {
                mergeability: OpenPrMergeability::Clean,
                head: "new-rebased-head",
                base: "base-2",
            }))
            .with_conflict_unknown_backoff(std::time::Duration::ZERO);
        let outcome = handler
            .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Completed,
            "expected Completed after moving head to clean commit, got {outcome:?}"
        );
    }
}
