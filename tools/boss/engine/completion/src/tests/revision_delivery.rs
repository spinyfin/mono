//! Ordinary review revisions obey the same mergeability gate as conflict repairs.
use super::*;

#[tokio::test]
async fn conflict_failure_names_diagnosed_files_or_explains_missing_diagnosis() {
    for diagnosed in [false, true] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, product, revision, execution) = revision_fixture(workspace.path(), pr, "old-head");
        if diagnosed {
            let root = db.get_revision_chain_root_task_id(&revision).unwrap();
            let attempt = db
                .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
                    product_id: product,
                    work_item_id: root,
                    pr_url: pr.into(),
                    pr_number: 2070,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: None,
                    head_sha_before: None,
                })
                .unwrap()
                .unwrap();
            db.set_conflict_resolution_diagnosis(&attempt.id,
                r#"{"schema_version":1,"base_sha":"base","head_sha":"head","files":[{"path":"src/review.rs","shape":"content"},{"path":"src/other.rs","shape":"content"}],"error":null}"#).unwrap();
        }
        let handler = TestHarness::new(db, StubPrDetector::ok(None))
            .handler
            .with_merge_probe(Arc::new(FixedMergeabilityProbe {
                mergeability: OpenPrMergeability::Conflict,
            }));
        let outcome = handler
            .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        let StopOutcome::RunDoneDeclaredWithoutDelivery { detail } = outcome else {
            panic!("{outcome:?}")
        };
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
async fn ordinary_revision_requires_mergeability_at_every_completion_boundary() {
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
            // A pure rebase changes the published SHA without adding a commit.
            verifier.set_head_oid(Ok("rebased-head".into())).await;
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
                .handler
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
        FixedMergeabilityProbe { mergeability }.probe(url).await
    }
}

#[tokio::test]
async fn ordinary_revision_rechecks_unknown_before_accepting_delivery() {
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
    assert_eq!(probe.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ordinary_revision_cannot_deliver_when_probe_fails() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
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
async fn ordinary_revision_cannot_deliver_when_mergeability_times_out() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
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

        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(StubBranchVerifier::ok("my-feature"))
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

        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(StubBranchVerifier::ok("my-feature"))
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
