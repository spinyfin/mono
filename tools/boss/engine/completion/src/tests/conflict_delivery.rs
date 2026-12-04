use super::super::ConflictDeliveryDecision;
use super::*;
use boss_observation_contracts::OpenPrMergeability;
use boss_protocol::WorkItemPatch;
use boss_work_db::WorkDbTestCreators;
#[tokio::test]
async fn conflict_no_op_cannot_complete_after_attempt_retired_while_pr_still_conflicts() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, attempt) = conflict_revision_fixture(workspace.path(), pr, "head");
    db.mark_conflict_resolution_succeeded(&attempt, Some("head")).unwrap();
    declare_no_changes_needed(&db, &execution_id);
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(published_verifier(StubBranchVerifier::ok("my-feature"), Ok("head")))
        .with_merge_probe(Arc::new(HeadProbe {
            head: "head",
            mergeability: OpenPrMergeability::Conflict,
        }));
    let execution = db.get_execution(&execution_id).unwrap();
    let outcome = handler
        .finalize_no_op_completion(&execution, Some(ContributionEvidence::ProvenAbsent), None)
        .await;
    assert!(
        matches!(outcome, StopOutcome::ConflictDeliveryUnverified { ref detail } if detail.contains("CONFLICTING")),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn conflict_delivery_requires_github_mergeability_even_after_head_moves() {
    for declared in [true, false] {
        for mergeability in [
            OpenPrMergeability::Conflict,
            OpenPrMergeability::Unknown,
            OpenPrMergeability::Clean,
        ] {
            let workspace = tempdir().unwrap();
            let pr = "https://github.com/spinyfin/mono/pull/2070";
            let (_dir, db, _, _, revision, execution_id, _) =
                conflict_revision_fixture(workspace.path(), pr, "old-head");
            let verifier = StubBranchVerifier::ok("my-feature");
            verifier.set_head_oid(Ok("pushed-head".into())).await;
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
                .handler
                .with_branch_verifier(published_verifier(verifier, Ok("pushed-head")))
                .with_pr_state_checker(Arc::new(crate::work::FakePrStateChecker::always(
                    crate::work::PrOpenState::Open,
                )))
                .with_merge_probe(Arc::new(HeadProbe {
                    head: "pushed-head",
                    mergeability,
                }))
                .with_conflict_unknown_backoff(std::time::Duration::ZERO);
            let outcome = if declared {
                handler
                    .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
                    .await
            } else {
                handler
                    .finalize_pr_transition(&execution_id, pr.into(), WorkerPrCompletionTarget::InReview, "test")
                    .await
            };
            if mergeability == OpenPrMergeability::Clean {
                assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
                assert_eq!(
                    db.get_execution(&execution_id).unwrap().status,
                    ExecutionStatus::Completed
                );
                let WorkItem::Task(task) = db.get_work_item(&revision).unwrap() else {
                    panic!("revision missing")
                };
                assert_eq!(task.status, TaskStatus::InReview);
            } else if mergeability == OpenPrMergeability::Unknown {
                assert!(matches!(outcome, StopOutcome::DetectorFailed), "{outcome:?}");
                assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
            } else {
                assert!(
                    matches!(outcome, StopOutcome::ConflictDeliveryUnverified { .. }),
                    "{outcome:?}"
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

#[tokio::test]
async fn conflict_delivery_rechecks_unavailable_probes_before_failing() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let mut handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_merge_probe(Arc::new(NoopMergeProbe));
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let start = std::time::Instant::now();
    handler.now_fn = Arc::new(move || {
        start + std::time::Duration::from_secs(clock.fetch_add(60, std::sync::atomic::Ordering::Relaxed))
    });
    let execution = db.get_execution(&execution_id).unwrap();
    for _ in 0..3 {
        assert!(matches!(
            handler.conflict_delivery_decision(&execution, Some(pr)).await,
            ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed)
        ));
        assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    }
    assert!(matches!(
        handler.conflict_delivery_decision(&execution, Some(pr)).await,
        ConflictDeliveryDecision::Failed(StopOutcome::ConflictDeliveryUnverified { .. })
    ));
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn closed_revision_completion_never_records_merge_evidence() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_merge_probe(Arc::new(ClosedUnmergedProbe));
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(matches!(
        handler.conflict_delivery_decision(&execution, Some(pr)).await,
        ConflictDeliveryDecision::ClosedUnmerged
    ));
    handler
        .finalize_pr_transition(&execution_id, pr.into(), WorkerPrCompletionTarget::InReview, "test")
        .await;
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert!(db.get_merge_evidence(&execution.work_item_id).unwrap().is_none());
}

struct MergedProbe;

#[async_trait]
impl MergeProbe for MergedProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(url.to_owned())
            .state(PrLifecycleState::Merged)
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build())
    }
}

#[tokio::test]
async fn conflict_delivery_gate_treats_a_merged_pr_as_merged_not_a_delivery_failure() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_merge_probe(Arc::new(MergedProbe));
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(matches!(
        handler.conflict_delivery_decision(&execution, Some(pr)).await,
        ConflictDeliveryDecision::Merged
    ));
    assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn conflict_delivery_gate_reports_a_missing_bound_pr_url_specifically() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None)).handler;
    let execution = db.get_execution(&execution_id).unwrap();
    let outcome = handler.conflict_delivery_decision(&execution, None).await;
    assert!(
        matches!(
            outcome,
            ConflictDeliveryDecision::Failed(StopOutcome::ConflictDeliveryUnverified { ref detail })
                if detail.contains("no bound PR URL")
        ),
        "{outcome:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

struct ClosedUnmergedProbe;

#[async_trait]
impl MergeProbe for ClosedUnmergedProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Ok(PrLifecycleProbe::builder()
            .url(url.to_owned())
            .state(PrLifecycleState::ClosedUnmerged)
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build())
    }
}

fn no_open_failure_attention(db: &WorkDb, work_item_id: &str) {
    let items = db.list_attention_items_for_work_item(work_item_id).unwrap();
    assert!(
        items.iter().all(|i| i.status != "open"),
        "closed-unmerged conflict delivery must not file a failure attention item, got {items:?}"
    );
}

#[tokio::test]
async fn conflict_declared_delivery_treats_a_closed_unmerged_pr_as_moot() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, revision, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(StubBranchVerifier::ok("my-feature"))
        .with_pr_state_checker(Arc::new(crate::work::FakePrStateChecker::always(
            crate::work::PrOpenState::ClosedUnmerged,
        )));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert!(db.get_merge_evidence(&revision).unwrap().is_none());
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    let WorkItem::Task(task) = db.get_work_item(&revision).unwrap() else {
        panic!("revision missing")
    };
    assert_eq!(task.status, TaskStatus::Done);
    no_open_failure_attention(&db, &revision);
}

#[tokio::test]
async fn conflict_declared_delivery_treats_a_lifecycle_close_between_probes_as_moot() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, revision, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(StubBranchVerifier::ok("my-feature"))
        .with_pr_state_checker(Arc::new(crate::work::FakePrStateChecker::always(
            crate::work::PrOpenState::Open,
        )))
        .with_merge_probe(Arc::new(ClosedUnmergedProbe));
    let outcome = handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert!(db.get_merge_evidence(&revision).unwrap().is_none());
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    let WorkItem::Task(task) = db.get_work_item(&revision).unwrap() else {
        panic!("revision missing")
    };
    assert_eq!(task.status, TaskStatus::Done);
    no_open_failure_attention(&db, &revision);
}

#[tokio::test]
async fn blocked_revision_with_a_finished_execution_does_not_suppress_conflict_handling() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, revision, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "head");
    assert!(
        db.has_live_conflict_revision_for_pr(pr).unwrap(),
        "a running revision must still suppress a competitor"
    );
    {
        let conn = db.connect().unwrap();
        conn.execute("UPDATE tasks SET status = 'blocked' WHERE id = ?1", [&revision])
            .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution_id],
        )
        .unwrap();
    }
    assert!(!db.has_live_conflict_revision_for_pr(pr).unwrap());
}

#[tokio::test]
async fn revision_no_op_records_only_confirmed_merges_for_already_done_root() {
    for state in ["merged", "closed", "open"] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, _, root, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "head");
        db.update_work_item(
            &root,
            WorkItemPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
        declare_no_changes_needed(&db, &execution_id);
        let probe: Arc<dyn MergeProbe> = match state {
            "merged" => Arc::new(MergedProbe),
            "closed" => Arc::new(ClosedUnmergedProbe),
            _ => published_probe(
                Arc::new(FixedMergeabilityProbe {
                    mergeability: OpenPrMergeability::Clean,
                }),
                "head",
            ),
        };
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(published_verifier(StubBranchVerifier::ok("my-feature"), Ok("head")))
            .with_merge_probe(probe);
        let execution = db.get_execution(&execution_id).unwrap();
        let outcome = handler
            .finalize_no_op_completion(&execution, Some(ContributionEvidence::ProvenAbsent), None)
            .await;
        assert_ne!(outcome, StopOutcome::DbError);
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Completed
        );
        let evidence = db.get_merge_evidence(&root).unwrap();
        assert_eq!(evidence.is_some(), state == "merged");
        if let Some(evidence) = evidence {
            assert_eq!(evidence.root_task_id, root);
            assert_eq!(evidence.canonical_pr_url, pr);
        }
    }
}

#[tokio::test]
async fn merged_branch_pr_with_stale_task_binding_releases_execution() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, root, execution_id) = fixture(workspace.path());
    let old_pr = "https://github.com/foo/bar/pull/41";
    db.update_work_item(
        &root,
        WorkItemPatch {
            pr_url: Some(old_pr.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let TestHarness { handler, cube, .. } = TestHarness::new(
        db.clone(),
        StubPrDetector::ok_status(PrStatus::Merged {
            url: "https://github.com/foo/bar/pull/42".into(),
        }),
    );
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::PrDetected { .. }),
        "a merged PR that is not the bound PR must not look like a merge of the bound PR: {outcome:?}"
    );
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    let item = db.get_work_item(&root).unwrap();
    let WorkItem::Chore(task) = item else {
        panic!("expected chore")
    };
    assert_eq!(task.pr_url.as_deref(), Some(old_pr));
    assert_ne!(task.status, TaskStatus::Done);
    assert!(db.get_merge_evidence(&root).unwrap().is_none());
    assert!(
        db.list_attention_items_for_work_item(&root)
            .unwrap()
            .iter()
            .any(|item| item.kind == boss_engine_storage_values::attention_kinds::ATTENTION_KIND_PR_BINDING_REPAIR),
        "a merged own-branch PR that is not the bound PR must file attention"
    );
    assert!(!cube.release_calls.lock().await.is_empty());
}

/// A conflict revision that stops without pushing while GitHub calls the PR
/// mergeable retires its attempt here, before the merge poller looks. The
/// poller then has no attempt left to retire and never reaches its own queue
/// hand-back, so the slot the conflict lane was holding must be released on
/// this path — otherwise the PR stays out of the merge queue for good. This
/// is the ordinary ending for a conflict the queue reported: GitHub reads
/// that head as mergeable throughout.
#[tokio::test]
async fn a_conflict_revision_retired_on_stop_releases_the_queue_slot_for_resubmission() {
    use crate::work::{
        TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TrunkMergeIntentInsertInput,
    };

    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2082";
    let (_dir, db, _, parent, _, execution_id, attempt) = conflict_revision_fixture(workspace.path(), pr, "head");
    db.insert_trunk_merge_intent(
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(parent.as_str())
            .pr_url(pr)
            .pr_number(2082)
            .repo("spinyfin/mono")
            .target_branch("main")
            .initial_trunk_state(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .build(),
    )
    .unwrap()
    .expect("the parent has no other queue intent");
    let verifier = StubBranchVerifier::ok("boss/exec_parent");
    verifier.set_head_oid(Ok("head".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(published_verifier(verifier, Ok("head")))
        .with_merge_probe(Arc::new(HeadProbe {
            head: "head",
            mergeability: OpenPrMergeability::Clean,
        }));

    let outcome = handler.on_stop(&execution_id).await;

    assert!(
        matches!(outcome, StopOutcome::SignalAlreadyCleared { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        db.get_conflict_resolution(&attempt).unwrap().unwrap().status,
        "succeeded"
    );
    assert_eq!(
        db.get_active_trunk_merge_intent(&parent)
            .unwrap()
            .expect("the intent stays active so the poller resubmits it")
            .last_trunk_state
            .as_deref(),
        Some(TRUNK_INTENT_AWAITING_RESUBMIT),
    );
}

/// `finalize_pr_transition` returns `ReviewerEnqueued` for a conflict or
/// CI revision when `enable_revision_triggered_reviews` is on. Retirement
/// must still succeed the attempt, unblock the parent, and (for a conflict)
/// hand the queue slot back — the same ledger work as `PrDetected`.
#[tokio::test]
async fn signal_cleared_retires_when_finalize_enqueues_a_reviewer() {
    use crate::work::{
        TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TrunkMergeIntentInsertInput,
    };

    for path in ["conflict", "ci"] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2094";
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (_dir, db, parent, execution_id, attempt, conflict) = if path == "conflict" {
            let (dir, db, _, parent, _, execution_id, attempt) = conflict_revision_fixture(workspace.path(), pr, head);
            db.insert_trunk_merge_intent(
                TrunkMergeIntentInsertInput::builder()
                    .work_item_id(parent.as_str())
                    .pr_url(pr)
                    .pr_number(2094)
                    .repo("spinyfin/mono")
                    .target_branch("main")
                    .initial_trunk_state(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                    .build(),
            )
            .unwrap()
            .expect("the parent has no other queue intent");
            (dir, db, parent, execution_id, attempt, true)
        } else {
            let (dir, db, _, parent, _, execution_id, attempt) = ci_revision_fixture(
                workspace.path(),
                pr,
                head,
                r#"[{"name":"build","conclusion":"FAILURE","target_url":"","provider":"other","provider_job_id":null}]"#,
            );
            (dir, db, parent, execution_id, attempt, false)
        };
        let verifier = StubBranchVerifier::ok("boss/exec_parent");
        verifier.set_head_oid(Ok(head.into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(published_verifier(verifier, Ok(head)))
            .with_merge_probe(Arc::new(HeadProbe {
                head,
                mergeability: OpenPrMergeability::Clean,
            }))
            .with_enable_revision_triggered_reviews(true);

        let outcome = handler.on_stop(&execution_id).await;

        assert!(
            matches!(outcome, StopOutcome::ReviewerEnqueued { ref pr_url } if pr_url == pr),
            "{path}: expected ReviewerEnqueued; got {outcome:?}",
        );
        if conflict {
            assert_eq!(
                db.get_conflict_resolution(&attempt).unwrap().unwrap().status,
                "succeeded",
                "{path}: attempt must be retired as succeeded",
            );
            assert_eq!(
                db.get_active_trunk_merge_intent(&parent)
                    .unwrap()
                    .expect("the intent stays active so the poller resubmits it")
                    .last_trunk_state
                    .as_deref(),
                Some(TRUNK_INTENT_AWAITING_RESUBMIT),
                "{path}: queue intent must be handed back for resubmission",
            );
        } else {
            assert_eq!(
                db.get_ci_remediation(&attempt).unwrap().unwrap().status,
                "succeeded",
                "{path}: attempt must be retired as succeeded",
            );
        }
        match db.get_work_item(&parent).unwrap() {
            WorkItem::Chore(task) | WorkItem::Task(task) => {
                assert_ne!(
                    task.status,
                    TaskStatus::Blocked,
                    "{path}: parent chore must leave blocked",
                );
                assert!(
                    task.blocked_reason.is_none(),
                    "{path}: parent blocked_reason must clear; got {:?}",
                    task.blocked_reason,
                );
            }
            other => panic!("{path}: expected parent chore, got {other:?}"),
        }
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Completed,
            "{path}: execution must be finalised",
        );
    }
}

/// `finalize_pr_transition` returns `AlreadyTerminal` when the execution
/// is already complete. The cleared conflict attempt still has to retire,
/// or the parent stays blocked with the queue slot held.
#[tokio::test]
async fn signal_cleared_retires_when_finalize_finds_the_execution_already_terminal() {
    use crate::work::{
        TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TrunkMergeIntentInsertInput,
    };

    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2095";
    let head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let (_dir, db, _, parent, _, execution_id, attempt) = conflict_revision_fixture(workspace.path(), pr, head);
    db.insert_trunk_merge_intent(
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(parent.as_str())
            .pr_url(pr)
            .pr_number(2095)
            .repo("spinyfin/mono")
            .target_branch("main")
            .initial_trunk_state(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .build(),
    )
    .unwrap()
    .expect("the parent has no other queue intent");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![execution_id],
        )
        .unwrap();
    }
    let verifier = StubBranchVerifier::ok("boss/exec_parent");
    verifier.set_head_oid(Ok(head.into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(published_verifier(verifier, Ok(head)))
        .with_merge_probe(Arc::new(HeadProbe {
            head,
            mergeability: OpenPrMergeability::Clean,
        }))
        .with_enable_revision_triggered_reviews(true);
    let execution = db.get_execution(&execution_id).unwrap();

    let BlockingSignalOutcome::Handled(outcome) = handler
        .try_retire_cleared_blocking_signal(&execution_id, &execution, pr)
        .await
    else {
        panic!("expected Handled");
    };

    assert!(
        matches!(outcome, StopOutcome::AlreadyTerminal),
        "expected AlreadyTerminal; got {outcome:?}",
    );
    assert_eq!(
        db.get_conflict_resolution(&attempt).unwrap().unwrap().status,
        "succeeded",
    );
    match db.get_work_item(&parent).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => {
            assert_ne!(task.status, TaskStatus::Blocked);
            assert!(task.blocked_reason.is_none());
        }
        other => panic!("expected parent chore, got {other:?}"),
    }
    assert_eq!(
        db.get_active_trunk_merge_intent(&parent)
            .unwrap()
            .expect("the intent stays active so the poller resubmits it")
            .last_trunk_state
            .as_deref(),
        Some(TRUNK_INTENT_AWAITING_RESUBMIT),
    );
}

struct ShaMergeabilityProbe {
    mergeability: OpenPrMergeability,
    head_ref_oid: String,
    base_ref_oid: String,
}

#[async_trait]
impl MergeProbe for ShaMergeabilityProbe {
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
            .head_ref_oid(self.head_ref_oid.clone())
            .base_ref_oid(self.base_ref_oid.clone())
            .labels(Vec::new())
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build())
    }
}

fn mark_attempt_queue_eviction(db: &WorkDb, attempt_id: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE conflict_resolutions SET event_source = ?2 WHERE id = ?1",
        rusqlite::params![attempt_id, crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION],
    )
    .unwrap();
}

/// For a `trunk_queue_eviction` attempt, GitHub already reported MERGEABLE
/// before the worker started. Stopping without moving the PR head must NOT
/// retire the attempt or release the queue slot to `awaiting_resubmit`.
#[tokio::test]
async fn queue_eviction_conflict_bare_stop_without_head_move_does_not_retire_or_requeue() {
    use crate::work::{TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TrunkMergeIntentInsertInput};

    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2091";
    let (_dir, db, _, parent, _, execution_id, attempt) =
        conflict_revision_fixture(workspace.path(), pr, "head-before");
    mark_attempt_queue_eviction(&db, &attempt);
    db.insert_trunk_merge_intent(
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(parent.as_str())
            .pr_url(pr)
            .pr_number(2091)
            .repo("spinyfin/mono")
            .target_branch("main")
            .initial_trunk_state(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .build(),
    )
    .unwrap()
    .expect("parent has no other queue intent");
    let verifier = StubBranchVerifier::ok("boss/exec_parent");
    verifier.set_head_oid(Ok("head-before".into())).await;
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(ShaMergeabilityProbe {
            mergeability: OpenPrMergeability::Clean,
            head_ref_oid: "head-before".into(),
            base_ref_oid: "base_sha_1".into(),
        }));

    let outcome = handler.on_stop(&execution_id).await;

    assert!(
        !matches!(outcome, StopOutcome::SignalAlreadyCleared { .. }),
        "an unmoved head on a queue-evicted conflict must not retire on MERGEABLE alone: {outcome:?}",
    );
    assert_eq!(db.get_conflict_resolution(&attempt).unwrap().unwrap().status, "pending",);
    assert_eq!(
        db.get_active_trunk_merge_intent(&parent)
            .unwrap()
            .unwrap()
            .last_trunk_state
            .as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
}

/// For a `trunk_queue_eviction` attempt, `conflict_delivery_decision` requires
/// the PR head to have moved from `head_sha_before` on delivery: an unchanged
/// head fails the gate even when GitHub reports MERGEABLE, and a moved head
/// passes.
#[tokio::test]
async fn queue_eviction_conflict_delivery_gate_requires_head_movement() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2092";
    let (_dir, db, _, _, _, execution_id, attempt) = conflict_revision_fixture(workspace.path(), pr, "head-before");
    mark_attempt_queue_eviction(&db, &attempt);
    let execution = db.get_execution(&execution_id).unwrap();

    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("head-rebased".into())).await;
    let handler_moved = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(published_verifier(verifier, Ok("head-rebased")))
        .with_merge_probe(Arc::new(ShaMergeabilityProbe {
            mergeability: OpenPrMergeability::Clean,
            head_ref_oid: "head-rebased".into(),
            base_ref_oid: "base_sha_2".into(),
        }));
    assert!(matches!(
        handler_moved.conflict_delivery_decision(&execution, Some(pr)).await,
        ConflictDeliveryDecision::Proceed {
            verified_head: Some(ref head),
        } if head == "head-rebased"
    ));

    let verifier = StubBranchVerifier::ok("my-feature");
    verifier.set_head_oid(Ok("head-before".into())).await;
    let handler_unmoved = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(published_verifier(verifier, Ok("head-before")))
        .with_merge_probe(Arc::new(ShaMergeabilityProbe {
            mergeability: OpenPrMergeability::Clean,
            head_ref_oid: "head-before".into(),
            base_ref_oid: "base_sha_1".into(),
        }));
    let outcome = handler_unmoved.conflict_delivery_decision(&execution, Some(pr)).await;
    assert!(
        matches!(
            outcome,
            ConflictDeliveryDecision::Failed(StopOutcome::ConflictDeliveryUnverified { ref detail })
                if detail.contains("head-before")
        ),
        "unmoved head on queue-evicted delivery must fail: {outcome:?}",
    );
}

/// On an explicit `no-changes-needed` for a `trunk_queue_eviction` attempt,
/// an unchanged head is rejected if the base branch has advanced (the branch
/// cannot already contain the latest base), and allowed if the base has not
/// moved (colliding sibling is still queued).
#[tokio::test]
async fn queue_eviction_conflict_no_op_rejects_advanced_base_and_allows_unchanged_base() {
    for (base_now, expect_pass) in [("base_sha_2", false), ("base_sha_1", true)] {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2093";
        let (_dir, db, _, _, _, execution_id, attempt) = conflict_revision_fixture(workspace.path(), pr, "head-before");
        mark_attempt_queue_eviction(&db, &attempt);
        declare_no_changes_needed(&db, &execution_id);
        let verifier = StubBranchVerifier::ok("my-feature");
        verifier.set_head_oid(Ok("head-before".into())).await;
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(published_verifier(verifier, Ok("head-before")))
            .with_merge_probe(Arc::new(ShaMergeabilityProbe {
                mergeability: OpenPrMergeability::Clean,
                head_ref_oid: "head-before".into(),
                base_ref_oid: base_now.into(),
            }));
        let execution = db.get_execution(&execution_id).unwrap();
        let outcome = handler
            .finalize_no_op_completion(&execution, Some(ContributionEvidence::ProvenAbsent), None)
            .await;
        if expect_pass {
            assert_eq!(
                db.get_execution(&execution_id).unwrap().status,
                ExecutionStatus::Completed,
                "unchanged base should allow no-op: {outcome:?}",
            );
        } else {
            assert!(
                matches!(outcome, StopOutcome::ConflictDeliveryUnverified { ref detail } if detail.contains("base branch has since advanced")),
                "advanced base must reject no-op: {outcome:?}",
            );
            assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
        }
    }
}

#[tokio::test]
async fn conflict_revision_declared_blocked_stops_attempt_immediately_on_repeat() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4146";
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let (_dir, db, product_id, parent_chore_id, revision_1, execution_1, attempt_1) =
        conflict_revision_fixture(workspace.path(), pr, head);
    db.set_conflict_resolution_revision_task_id(&attempt_1, &revision_1)
        .unwrap();

    // Exercise the rollback path: without decision routing, the existing
    // repeated-blocker recovery must still preserve and stop these attempts.
    db.set_metadata("declared_incomplete_decisions", "false").unwrap();

    let TestHarness { handler, publisher, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));

    // Attempt 1 declares `blocked`: first occurrence records the blocker and
    // leaves `attempt_1` pending so `conflict_watch` can spawn one retry that
    // resumes `preserved/<exec_1>`.
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: "Pre-push test gate failed on unchanged main at tools/boss/app-macos/Tests/AttentionTests.swift:1278"
            .into(),
        question: None,
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_1,
        work_item_id: &revision_1,
        kind: boss_protocol::ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: "blocked-1",
    })
    .unwrap()
    .unwrap();
    let outcome_1 = handler
        .finalize_declared_run_done(&execution_1, boss_protocol::RunDoneOutcome::Blocked)
        .await;
    assert!(matches!(outcome_1, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }));
    assert_eq!(handler.on_stop(&execution_1).await, StopOutcome::AlreadyTerminal);
    assert_eq!(
        db.get_conflict_resolution(&attempt_1).unwrap().unwrap().status,
        "pending"
    );

    // Supersede Attempt 1 (as `conflict_watch` does) and run Attempt 2 on the
    // same base + head with the same declared blocker.
    db.abandon_conflict_resolution_for_supersede(&attempt_1, "superseded_stale_head")
        .unwrap();
    db.close_moot_revision_task(
        &revision_1,
        crate::work::ArchiveProvenance::new(
            crate::work::ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
            "superseded by a fresh merge-conflict detection cycle",
        ),
    )
    .unwrap();
    let attempt_2 = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: parent_chore_id.clone(),
            pr_url: pr.into(),
            pr_number: 4146,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base_sha_1".into()),
            head_sha_before: Some(head.into()),
        })
        .unwrap()
        .unwrap()
        .id;
    let checker = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open);
    let revision_2 = db
        .create_revision(
            crate::work::CreateRevisionInput::builder()
                .parent_task_id(parent_chore_id.clone())
                .description("Resolve merge conflict against main")
                .created_via(format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{attempt_2}"))
                .build(),
            &checker,
        )
        .unwrap()
        .id;
    db.set_conflict_resolution_revision_task_id(&attempt_2, &revision_2)
        .unwrap();
    let execution_2 = db.list_executions(Some(&revision_2)).unwrap()[0].id.clone();
    db.start_execution_run(
        &execution_2,
        "worker-2",
        "mono",
        "lease-2",
        "ws-2",
        workspace.path().to_str().unwrap(),
    )
    .unwrap();
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_2,
        work_item_id: &revision_2,
        kind: boss_protocol::ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: "blocked-2",
    })
    .unwrap()
    .unwrap();

    let outcome_2 = handler
        .finalize_declared_run_done(&execution_2, boss_protocol::RunDoneOutcome::Blocked)
        .await;
    assert!(matches!(outcome_2, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }));
    assert_eq!(handler.on_stop(&execution_2).await, StopOutcome::AlreadyTerminal);

    let stopped = db.get_conflict_resolution(&attempt_2).unwrap().unwrap();
    assert_eq!(stopped.status, "failed");
    assert_eq!(
        stopped.failure_reason.as_deref(),
        Some(crate::work::REPEATED_DECLARED_BLOCKER_REASON)
    );
    let typed = publisher.typed_events.lock().await.clone();
    assert!(typed.iter().any(|(pid, ev)| {
        pid == &product_id
            && matches!(
                ev,
                FrontendEvent::ConflictResolutionFailed { attempt_id, failure_reason, .. }
                    if attempt_id == &attempt_2
                        && failure_reason == crate::work::REPEATED_DECLARED_BLOCKER_REASON
            )
    }));
}

/// A probe that reports a fixed mergeability for one specific head.
struct HeadProbe {
    head: &'static str,
    mergeability: OpenPrMergeability,
}

#[async_trait]
impl MergeProbe for HeadProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let mut probe = FixedMergeabilityProbe {
            mergeability: self.mergeability,
        }
        .probe(url)
        .await?;
        probe.head_ref_oid = Some(self.head.to_owned());
        Ok(probe)
    }
}

#[tokio::test]
async fn conflict_delivery_gate_does_not_fail_on_a_conflicting_read_of_a_stale_head() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let verifier = StubBranchVerifier::ok("my-feature");
    let verifier = published_verifier(verifier, Ok("pushed-head"));
    let execution = db.get_execution(&execution_id).unwrap();

    // The read still describes the pre-push head: unsettled, execution stays live.
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier.clone())
        .with_merge_probe(Arc::new(HeadProbe {
            head: "old-head",
            mergeability: OpenPrMergeability::Conflict,
        }))
        .with_conflict_unknown_backoff(std::time::Duration::ZERO);
    let decision = handler.conflict_delivery_decision(&execution, Some(pr)).await;
    assert!(
        matches!(
            decision,
            ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed)
        ),
        "{decision:?}"
    );
    assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);

    // A CONFLICTING answer for the pushed head is definitive and fails the run.
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(HeadProbe {
            head: "pushed-head",
            mergeability: OpenPrMergeability::Conflict,
        }))
        .with_conflict_unknown_backoff(std::time::Duration::ZERO);
    let decision = handler.conflict_delivery_decision(&execution, Some(pr)).await;
    assert!(
        matches!(
            decision,
            ConflictDeliveryDecision::Failed(StopOutcome::ConflictDeliveryUnverified { .. })
        ),
        "{decision:?}"
    );
    assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

struct MissingHeadProbe;
#[async_trait]
impl MergeProbe for MissingHeadProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        let mut probe = FixedMergeabilityProbe {
            mergeability: OpenPrMergeability::Conflict,
        }
        .probe(url)
        .await?;
        probe.head_ref_oid = None;
        Ok(probe)
    }
}

struct StaleThenError(std::sync::atomic::AtomicBool);
#[async_trait]
impl MergeProbe for StaleThenError {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        if self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("probe unavailable");
        }
        HeadProbe {
            head: "old-head",
            mergeability: OpenPrMergeability::Conflict,
        }
        .probe(url)
        .await
    }
}

#[tokio::test]
async fn conflict_delivery_rechecks_missing_head_failed_lookup_and_stale_then_error() {
    for case in 0..4 {
        let workspace = tempdir().unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/2070";
        let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
        let verifier = StubBranchVerifier::ok("my-feature");
        // The PR-record head is stale even while git reports the published head.
        verifier.set_head_oid(Ok("old-head".into())).await;
        verifier.set_fresh_head_oid(Ok("old-head".into())).await;
        let verifier = published_verifier(
            verifier,
            if case == 1 {
                Err("git unavailable")
            } else {
                Ok("pushed-head")
            },
        );
        let probe: Arc<dyn MergeProbe> = match case {
            0 => Arc::new(MissingHeadProbe),
            2 => Arc::new(StaleThenError(std::sync::atomic::AtomicBool::new(false))),
            _ => Arc::new(HeadProbe {
                head: "old-head",
                mergeability: OpenPrMergeability::Conflict,
            }),
        };
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_branch_verifier(verifier)
            .with_merge_probe(probe)
            .with_conflict_unknown_backoff(std::time::Duration::ZERO);
        let execution = db.get_execution(&execution_id).unwrap();
        assert!(
            matches!(
                handler.conflict_delivery_decision(&execution, Some(pr)).await,
                ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed)
            ),
            "case {case}"
        );
        assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
    }
}

struct PendingProbe;
#[async_trait]
impl MergeProbe for PendingProbe {
    async fn probe(&self, _url: &str) -> anyhow::Result<PrLifecycleProbe> {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn conflict_delivery_timeout_retains_execution_for_recheck() {
    let workspace = tempdir().unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/2070";
    let (_dir, db, _, _, _, execution_id, _) = conflict_revision_fixture(workspace.path(), pr, "old-head");
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_merge_probe(Arc::new(PendingProbe));
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(matches!(
        handler.conflict_delivery_decision(&execution, Some(pr)).await,
        ConflictDeliveryDecision::Unsettled(StopOutcome::DetectorFailed)
    ));
    assert_ne!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Failed);
}

// Keep the git transport fixture independent of all GitHub PR-record reads.
pub(super) fn published_verifier(inner: Arc<StubBranchVerifier>, head: Result<&str, &str>) -> Arc<dyn BranchVerifier> {
    Arc::new(PublishedVerifier {
        inner,
        head: head.map(str::to_owned).map_err(str::to_owned),
    })
}

struct PublishedVerifier {
    inner: Arc<StubBranchVerifier>,
    head: Result<String, String>,
}

#[async_trait]
impl BranchVerifier for PublishedVerifier {
    async fn fetch_remote_head(&self, _remote: &str, _branch: &str) -> Result<String> {
        self.head.clone().map_err(|error| anyhow::anyhow!(error))
    }
    async fn fetch_pr_head_ref(&self, repo: &str, pr: u64) -> Result<String> {
        self.inner.fetch_pr_head_ref(repo, pr).await
    }
    async fn fetch_pr_head_oid(&self, repo: &str, pr: u64) -> Result<String> {
        self.inner.fetch_pr_head_oid(repo, pr).await
    }
    async fn fetch_pr_head_oid_fresh(&self, repo: &str, pr: u64) -> Result<String> {
        self.inner.fetch_pr_head_oid_fresh(repo, pr).await
    }
    async fn fetch_diff_line_count(&self, repo: &str, base: &str, head: &str) -> Result<u64> {
        self.inner.fetch_diff_line_count(repo, base, head).await
    }
    async fn fetch_pr_base_ref(&self, repo: &str, pr: u64) -> Result<String> {
        self.inner.fetch_pr_base_ref(repo, pr).await
    }
    async fn fetch_diff_signature(&self, repo: &str, base: &str, head: &str) -> Result<String> {
        self.inner.fetch_diff_signature(repo, base, head).await
    }
    async fn fetch_pr_title_and_body(&self, repo: &str, pr: u64) -> Result<(String, String)> {
        self.inner.fetch_pr_title_and_body(repo, pr).await
    }
}

pub(super) fn published_probe(inner: Arc<dyn MergeProbe>, head: &str) -> Arc<dyn MergeProbe> {
    Arc::new(PublishedProbe {
        inner,
        head: head.to_owned(),
    })
}

struct PublishedProbe {
    inner: Arc<dyn MergeProbe>,
    head: String,
}

#[async_trait]
impl MergeProbe for PublishedProbe {
    async fn probe(&self, url: &str) -> Result<PrLifecycleProbe> {
        let mut probe = self.inner.probe(url).await?;
        probe.head_ref_oid = Some(self.head.clone());
        Ok(probe)
    }
}
