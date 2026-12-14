//! Reproduce the conflict-revision and queue-ejection sequence of mono#4093.

use super::*;
use crate::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess};
use crate::work::{CreateExecutionInput, GithubMergeIntentInsertInput, ReviewVerdictInput, WorkerPrCompletionTarget};
use std::sync::Mutex;

#[derive(Default)]
struct Queue {
    submitted: Mutex<Vec<String>>,
    disarmed: Mutex<usize>,
}

#[async_trait]
impl DirectMergeExecutor for Queue {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        panic!("a resumed merge must pin its repaired head")
    }

    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> Result<DirectMergeSuccess> {
        let head = head.expect("pinned head");
        self.submitted.lock().unwrap().push(head.into());
        Ok(DirectMergeSuccess { head_sha: head.into() })
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        *self.disarmed.lock().unwrap() += 1;
        Ok(())
    }
}

#[derive(Default)]
struct RepairReview {
    heads: Mutex<Vec<(String, String)>>,
}
#[async_trait]
impl boss_engine_merge_intent_review::RepairReview for RepairReview {
    async fn assess(
        &self,
        _: &str,
        approved: &str,
        repaired: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.heads.lock().unwrap().push((approved.into(), repaired.into()));
        Ok(boss_engine_merge_intent_review::Decision::Equivalent(
            "experiments.rs, cost_report/outcomes.rs, app/cost.rs: reconcile main's stage and the approved driver scope without changing behavior".into()
        ))
    }
}

fn reviewed(db: &WorkDb, id: &str, head: &str) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&execution.id],
    )
    .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &conn,
        &execution.id,
        id,
        &ReviewVerdictInput {
            head_sha: Some(head.to_owned()),
            gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            findings_count: 0,
            revision_warranted: false,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn one_request_survives_revision_handoff_and_repeated_conflict_ejections_until_merge() {
    run_repair_sequence(4093, false, false).await;
}

#[tokio::test]
async fn experiment_focus_and_following_ci_repair_keep_the_original_request() {
    run_repair_sequence(4125, true, true).await;
}

async fn run_repair_sequence(number: i64, ci_fix: bool, ai_review: bool) {
    let db = WorkDb::open(":memory:".into()).unwrap();
    let pr_url = format!("https://github.com/foo/bar/pull/{number}");
    let pr = pr_url.as_str();
    let (product_id, id) = make_chore_in_review(&db, "Keep merge requested", pr);
    let candidate = PendingMergeCheck {
        work_item_id: id.clone(),
        product_id,
        pr_url: pr.into(),
    };
    let queue = Arc::new(Queue::default());
    let review = Arc::new(RepairReview::default());
    let host = core_host()
        .with_merge_executor(queue.clone())
        .with_merge_review(review.clone());
    let publisher = RecordingPublisher::default();
    let probe = StubProbe::new();
    let request = db.record_merge_intent(&id, pr, Some("original")).unwrap();
    db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&id)
            .pr_url(pr)
            .head_sha("original")
            .build(),
        "{}",
    )
    .unwrap();
    let epoch_base = boss_engine_utils::epoch_time::now_epoch_secs() - 600;
    // Give timeline events a deterministic ordering without sleeps.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![request.id, (epoch_base + 100).to_string()],
        )
        .unwrap();

    let heads = ["original", "fixed-once", "fixed-twice", "fixed-three", "fixed-four"];
    for (round, pair) in heads.windows(2).enumerate() {
        let round = round as i64;
        let [before, after] = *pair else { unreachable!() };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE github_merge_intents SET created_at = ?2 WHERE work_item_id = ?1",
                rusqlite::params![id, (epoch_base + 100).to_string()],
            )
            .unwrap();
        let mut queued = if ci_fix && round == 0 {
            probe_with_queue_fields(false, None, None, None, true, None)
        } else {
            probe_with_queue_fields(true, Some("AWAITING_CHECKS"), Some(1), None, true, None)
        };
        queued.head_ref_oid = Some(before.into());
        probe.set_probe(pr, queued);
        run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;

        if !ci_fix || round > 0 {
            boss_engine_merge_poller::test_support::observe_merge_queue_departure(
                &db,
                &publisher,
                &candidate,
                MergeQueueDequeueEvent {
                    reason: "merge_conflict".into(),
                    pr_head_oid: Some(before.into()),
                    created_at: Some(
                        chrono::DateTime::from_timestamp(epoch_base + 120 + round * 60, 0)
                            .unwrap()
                            .to_rfc3339(),
                    ),
                    before_commit_oid: None,
                    queue_base_oid: None,
                },
            )
            .await;
            assert!(db.get_active_github_merge_intent(&id, pr).unwrap().is_none());
            assert_eq!(db.active_merge_intent(&id, pr).unwrap().unwrap().id, request.id);

            // An old successful repair is not permission to undo a new ejection.
            // Even a stale clean observation must wait for this round's repair.
            if ai_review {
                reviewed(&db, &id, before);
            }
            probe.set_with_base_head(pr, PrLifecycleState::Open(OpenPrStatus::clean()), "base", before);
            run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
            assert_eq!(queue.submitted.lock().unwrap().len(), round as usize);
        }
        db.start_merge_conflict_resolution(&id, pr, "main").unwrap();
        let attempt = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&candidate.product_id)
                    .work_item_id(&id)
                    .pr_url(pr)
                    .pr_number(number)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger(format!("base-{round}"))
                    .head_sha_before(before)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision = db
            .create_revision(
                boss_protocol::CreateRevisionInput::builder()
                    .parent_task_id(&id)
                    .description("Resolve the merge conflicts")
                    .created_via(format!("merge-conflict:{}", attempt.id))
                    .build(),
                &crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open),
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        assert_eq!(db.active_merge_intent(&id, pr).unwrap().unwrap().id, request.id);
        if ci_fix && round == 0 {
            assert!(db.merge_disarm_pending(&id, pr).unwrap());
            crate::merge_when_ready::disarm_stopped_merge(&db, &publisher, &candidate, queue.as_ref()).await;
            assert_eq!(*queue.disarmed.lock().unwrap(), 1);
            assert_eq!(db.active_merge_intent(&id, pr).unwrap().unwrap().id, request.id);
        }
        // Retire before publication: production completion must copy the receipt back.
        db.mark_conflict_resolution_succeeded(&attempt.id, None).unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let produced = if ci_fix && round == 1 {
            "focus-reconciliation"
        } else {
            after
        };
        db.record_worker_pr_completion(
            &execution.id,
            pr,
            Some(produced),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap()
        .expect("publication recorded");
        let receipt: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT head_sha_after FROM conflict_resolutions WHERE id = ?1",
                [&attempt.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(receipt, produced);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&revision.id])
            .unwrap();
        if ci_fix && round == 1 {
            let ci = db
                .insert_ci_remediation(
                    crate::work::CiRemediationInsertInput::builder()
                        .product_id(&candidate.product_id)
                        .work_item_id(&id)
                        .pr_url(pr)
                        .pr_number(number)
                        .head_branch("feature")
                        .head_sha_at_trigger("focus-reconciliation")
                        .attempt_kind("fix")
                        .consumes_budget(1)
                        .failed_checks("[]")
                        .failure_kind("head_ci")
                        .build(),
                )
                .unwrap()
                .unwrap();
            db.mark_chore_blocked_ci_failure(&id, pr, Some(&ci.id)).unwrap();
            assert_eq!(db.active_merge_intent(&id, pr).unwrap().unwrap().id, request.id);
            probe.set_with_base_head(
                pr,
                PrLifecycleState::Open(OpenPrStatus {
                    mergeability: boss_observation_contracts::OpenPrMergeability::Clean,
                    ci: boss_observation_contracts::OpenPrCiStatus::InFlight,
                }),
                "new-base",
                "focus-reconciliation",
            );
            run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
            assert_eq!(
                queue.submitted.lock().unwrap().len(),
                round as usize,
                "an intermediate conflict push must wait for its CI repair"
            );
            db.mark_ci_remediation_succeeded(&ci.id, Some(after)).unwrap();
            db.clear_chore_blocked_ci_failure(&id, pr).unwrap();
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET finished_at = ?2 WHERE id = ?1",
                rusqlite::params![attempt.id, (epoch_base + 150 + round * 60).to_string()],
            )
            .unwrap();
        db.clear_chore_blocked_merge_conflict(&id, pr).unwrap();
        db.clear_merge_conflict_signal_only(&id).unwrap();
        if ai_review {
            reviewed(&db, &id, after);
        }
        probe.set_with_base_head(pr, PrLifecycleState::Open(OpenPrStatus::clean()), "new-base", after);
        // The completion/review event reconciles just this PR. It must submit
        // and publish Merging in this call, before any later queue observation.
        let bus = boss_event_bus::EventBus::new();
        let mut requests = bus.subscribe(boss_event_bus::TopicFilter::kind(
            boss_event_bus::EventKind::PrReconcileRequested,
        ));
        bus.publish(boss_event_bus::Event::PrReconcileRequested { pr_url: pr.to_owned() });
        let mut closed = false;
        let metrics = boss_metrics::Registry::new();
        boss_engine_merge_poller::init(&metrics);
        boss_engine_merge_poller::handle_pr_reconcile_request(
            requests.recv().await,
            &mut closed,
            boss_engine_merge_poller::PrReconcileServices::builder()
                .work_db(&db)
                .probe(probe.as_ref())
                .publisher(&publisher)
                .host(&host)
                .build(),
            &metrics,
        )
        .await;
        assert!(!closed);
        let card = db.get_work_item(&id).unwrap();
        let (boss_protocol::WorkItem::Task(card) | boss_protocol::WorkItem::Chore(card)) = card else {
            panic!("expected repaired card");
        };
        assert_eq!(card.merge_queue_state.as_deref(), Some("queued"));
        assert!(card.merge_blocking_state.is_none(), "{card:?}");
        assert!(
            publisher
                .runtime_reasons()
                .await
                .iter()
                .any(|reason| reason == "merge_intent_remerged")
        );
        let held = db.active_merge_intent(&id, pr).unwrap().unwrap();
        assert_eq!(held.id, request.id);
        assert_eq!(held.requested_at, (epoch_base + 100).to_string());
        assert_eq!(held.approved_head_sha.as_deref(), Some("original"));
        assert_eq!(held.automatic_merges, 1);
        assert_eq!(
            db.get_active_github_merge_intent(&id, pr).unwrap().unwrap().head_sha,
            after
        );
        run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
        assert_eq!(queue.submitted.lock().unwrap().len(), (round + 1) as usize);
    }
    assert_eq!(*queue.submitted.lock().unwrap(), heads[1..]);
    assert_eq!(
        *review.heads.lock().unwrap(),
        heads[1..]
            .iter()
            .map(|head| ("original".to_owned(), (*head).to_owned()))
            .collect::<Vec<_>>(),
        "each round judges the PR against the original approval, never an accumulating series of fixes"
    );
    probe.set(pr, PrLifecycleState::Merged);
    let outcome = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
    assert_eq!(outcome.merged, 1);
    assert!(db.active_merge_intent(&id, pr).unwrap().is_none());
    let status: String = db
        .connect()
        .unwrap()
        .query_row("SELECT status FROM merge_intents WHERE id = ?1", [&request.id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, "merged");
}

#[tokio::test]
async fn conflict_cleared_automatically_and_head_advances_leaves_resolving_conflicts_when_review_stale() {
    let db = WorkDb::open(":memory:".into()).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4261";
    let (product_id, id) = make_chore_in_review(&db, "PR 4261", pr);
    let queue = Arc::new(Queue::default());
    let review = Arc::new(RepairReview::default());
    let host = core_host().with_merge_executor(queue.clone()).with_merge_review(review);
    let publisher = RecordingPublisher::default();
    let probe = StubProbe::new();

    // Merge requested at d05ef9b; older head fe5836f has a clean AI review.
    let request = db.record_merge_intent(&id, pr, Some("d05ef9b000000")).unwrap();
    let epoch_base = boss_engine_utils::epoch_time::now_epoch_secs() - 600;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![request.id, (epoch_base + 100).to_string()],
        )
        .unwrap();
    reviewed(&db, &id, "fe5836f000000");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET last_reviewed_sha = 'fe5836f000000' WHERE id = ?1",
            [&id],
        )
        .unwrap();

    // 1. Conflict detected while merge request stands -> card enters resolving_conflicts.
    db.start_merge_conflict_resolution(&id, pr, "main").unwrap();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus {
            mergeability: boss_observation_contracts::OpenPrMergeability::Conflict,
            ci: boss_observation_contracts::OpenPrCiStatus::Clean,
        }),
        "base-1",
        "fe5836f000000",
    );
    let out1 = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
    assert_eq!(out1.conflict_flagged, 1);
    let conflicting_card = db
        .get_work_tree(&product_id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == id)
        .unwrap();
    assert_eq!(
        conflicting_card.merge_queue_state.as_deref(),
        Some("resolving_conflicts")
    );

    // 2. Conflict clears automatically and head advances to 0873dc471; AI review
    //    is stale (review pool full -> admission deferred).
    db.create_attention_item(boss_protocol::CreateAttentionItemInput {
        work_item_id: Some(id.clone()),
        kind: "pr_review_admission_deferred".to_owned(),
        title: "Review deferred".to_owned(),
        body_markdown: "Waiting for review pool slot.".to_owned(),
        execution_id: None,
        status: None,
        resolved_at: None,
    })
    .unwrap();
    probe.set_probe(
        pr,
        PrLifecycleProbe::builder()
            .url(pr)
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .base_ref_oid("base-2")
            .head_ref_oid("0873dc4710000")
            .head_ref_name("feature-branch")
            .base_ref_name("main")
            .github_merge_queue_available(true)
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build(),
    );
    let out2 = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
    assert_eq!(out2.conflict_cleared, 1);
    assert!(
        queue.submitted.lock().unwrap().is_empty(),
        "stale AI review must still gate re-arming"
    );

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == id).expect("chore card");
    assert_eq!(
        card.merge_queue_state, None,
        "merge phase must not remain resolving_conflicts after conflict cleared"
    );
    assert_eq!(
        card.merge_queue_detail.as_deref(),
        Some(r#"{"source":"github","queue_url":"https://github.com/spinyfin/mono/queue/main"}"#),
        "conflict-resolution detail must be cleared while preserving pending GitHub queue_url for the active merge intent",
    );
    assert_eq!(card.merge_blocking_state, None);
    assert_eq!(card.pr_mergeable_state.as_deref(), Some("mergeable"));
    assert_eq!(card.ci_required_state.as_deref(), Some("success"));
    assert_eq!(card.ai_review_state.as_deref(), Some("not_reviewed"));
    assert_eq!(card.last_reviewed_sha.as_deref(), Some("fe5836f000000"));
    assert_eq!(card.review_section, Some(boss_protocol::ReviewSection::Pending));
    assert!(card.merge_intent.as_ref().is_some_and(|i| i.is_active()));

    let runtime = db.get_task_runtime(&id).unwrap();
    assert_eq!(
        runtime.dispatch_wait_reason.as_deref(),
        Some(boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_REVIEW_RESERVATION)
    );
    assert_eq!(
        runtime.dispatch_wait_label.as_deref(),
        Some("waiting for a review reservation")
    );
}

#[tokio::test]
async fn automatic_origin_intent_never_continues_through_repair_waiting_or_requeue() {
    use crate::work::{AcceptAutoMergeInput, RecordAutoMergeDecisionInput};

    let db = WorkDb::open(":memory:".into()).unwrap();
    let pr = "https://github.com/foo/bar/pull/4201";
    let head1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let head2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let (product_id, id) = make_chore_in_review(&db, "Automatic origin stays single-head", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, pr_head_observation_generation = 1 WHERE id = ?1",
            rusqlite::params![id, head1],
        )
        .unwrap();
    reviewed(&db, &id, head1);
    let gen1 = db.pr_head_observation_generation(&id).unwrap();

    let decision = db
        .record_auto_merge_decision(
            RecordAutoMergeDecisionInput::builder()
                .work_item_id(&id)
                .pr_url(pr)
                .head_sha(head1)
                .policy_version("2026-12-11-v1")
                .policy_digest("sha256:test")
                .policy_bytes("{}")
                .criterion_results_json("[]")
                .verdict(crate::work::AUTO_MERGE_VERDICT_PROPOSE)
                .mode("enforce")
                .evidence_generation(gen1)
                .build(),
        )
        .unwrap();
    let controls = db.auto_merge_controls_for_pr(pr).unwrap();
    let accepted = db
        .accept_auto_merge_decision(
            AcceptAutoMergeInput::builder()
                .decision_id(&decision.id)
                .expected_head_sha(head1)
                .expected_policy_digest("sha256:test")
                .expected_evidence_generation(gen1)
                .expected_veto_generation(controls.veto_generation)
                .expected_hold_generation(controls.hold_generation)
                .expected_control_epoch(controls.control_epoch)
                .build(),
        )
        .unwrap()
        .unwrap();

    // If an automatic-origin intent somehow reaches waiting-for-checks, the
    // waiting continuation must end/invalidate it and never call `execute`.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET reason = 'waiting_for_checks' WHERE id = ?1",
            [&accepted.intent.id],
        )
        .unwrap();
    let queue = Arc::new(Queue::default());
    let review = Arc::new(RepairReview::default());
    let host = core_host()
        .with_merge_executor(queue.clone())
        .with_merge_review(review.clone());
    let publisher = RecordingPublisher::default();
    let probe = StubProbe::new();
    probe.set_with_base_head(pr, PrLifecycleState::Open(OpenPrStatus::clean()), "base-1", head1);
    let _ = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;

    assert!(
        queue.submitted.lock().unwrap().is_empty(),
        "automatic intent must never be submitted via human waiting/requeue path"
    );
    assert!(
        review.heads.lock().unwrap().is_empty(),
        "automatic intent must never enter repair-review continuation"
    );
    assert!(
        db.active_merge_intent(&id, pr).unwrap().is_none(),
        "automatic waiting intent should be invalidated/ended"
    );

    // Second scenario: an automatic-origin intent without an active submission
    // observed on a new head must be invalidated rather than entering conflict/remerge continuation.
    let gen2 = db.pr_head_observation_generation(&id).unwrap();
    let decision2 = db
        .record_auto_merge_decision(
            RecordAutoMergeDecisionInput::builder()
                .work_item_id(&id)
                .pr_url(pr)
                .head_sha(head1)
                .policy_version("2026-12-11-v1")
                .policy_digest("sha256:test-2")
                .policy_bytes("{}")
                .criterion_results_json("[]")
                .verdict(crate::work::AUTO_MERGE_VERDICT_PROPOSE)
                .mode("enforce")
                .evidence_generation(gen2)
                .build(),
        )
        .unwrap();
    let controls2 = db.auto_merge_controls_for_pr(pr).unwrap();
    let _accepted2 = db
        .accept_auto_merge_decision(
            AcceptAutoMergeInput::builder()
                .decision_id(&decision2.id)
                .expected_head_sha(head1)
                .expected_policy_digest("sha256:test-2")
                .expected_evidence_generation(gen2)
                .expected_veto_generation(controls2.veto_generation)
                .expected_hold_generation(controls2.hold_generation)
                .expected_control_epoch(controls2.control_epoch)
                .build(),
        )
        .unwrap()
        .unwrap();
    reviewed(&db, &id, head2);
    probe.set_with_base_head(pr, PrLifecycleState::Open(OpenPrStatus::clean()), "base-2", head2);
    let _ = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;
    assert!(queue.submitted.lock().unwrap().is_empty());
    assert!(review.heads.lock().unwrap().is_empty());
    assert!(db.active_merge_intent(&id, pr).unwrap().is_none());
    let _ = product_id;
}

#[tokio::test]
async fn armed_automatic_merge_intent_survives_poller_sweep_without_revocation() {
    use crate::work::{AcceptAutoMergeInput, RecordAutoMergeDecisionInput};

    let db = WorkDb::open(":memory:".into()).unwrap();
    let pr = "https://github.com/org/repo/pull/888";
    let head1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let (product_id, id) = make_chore_in_review(&db, "Armed automatic survives sweep", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, pr_head_observation_generation = 1 WHERE id = ?1",
            rusqlite::params![&id, head1],
        )
        .unwrap();
    let gen1 = db.pr_head_observation_generation(&id).unwrap();
    let decision = db
        .record_auto_merge_decision(
            RecordAutoMergeDecisionInput::builder()
                .work_item_id(&id)
                .pr_url(pr)
                .head_sha(head1)
                .policy_version("2026-12-11-v1")
                .policy_digest("sha256:armed-sweep")
                .policy_bytes("{}")
                .criterion_results_json("[]")
                .verdict(crate::work::AUTO_MERGE_VERDICT_PROPOSE)
                .mode("enforce")
                .evidence_generation(gen1)
                .build(),
        )
        .unwrap();
    let controls = db.auto_merge_controls_for_pr(pr).unwrap();
    let accepted = db
        .accept_auto_merge_decision(
            AcceptAutoMergeInput::builder()
                .decision_id(&decision.id)
                .expected_head_sha(head1)
                .expected_policy_digest("sha256:armed-sweep")
                .expected_evidence_generation(gen1)
                .expected_veto_generation(controls.veto_generation)
                .expected_hold_generation(controls.hold_generation)
                .expected_control_epoch(controls.control_epoch)
                .build(),
        )
        .unwrap()
        .unwrap();
    assert!(
        db.record_github_auto_merge_armed(
            &decision.id,
            &accepted.intent.id,
            &id,
            pr,
            head1,
            "enqueuePullRequest:MQE_1@aaaaaaa",
            "{}",
            false,
        )
        .unwrap()
    );

    let queue = Arc::new(Queue::default());
    let review = Arc::new(RepairReview::default());
    let host = core_host()
        .with_merge_executor(queue.clone())
        .with_merge_review(review.clone());
    let publisher = RecordingPublisher::default();
    let probe = StubProbe::new();
    probe.set_with_base_head(pr, PrLifecycleState::Open(OpenPrStatus::clean()), "base-1", head1);
    let _ = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&host)).await;

    assert_eq!(
        db.active_merge_intent(&id, pr).unwrap().map(|i| i.id),
        Some(accepted.intent.id),
        "armed automatic intent must stay active across normal poller sweeps"
    );
    assert_eq!(
        db.current_auto_merge(pr).unwrap().unwrap().status,
        crate::work::AUTO_MERGE_STATUS_ARMED
    );
    assert!(!db.merge_disarm_pending(&id, pr).unwrap());
    let _ = product_id;
}
