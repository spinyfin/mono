//! Conflicts found while a merge is requested, driven through whole poller
//! passes: the conflict-revision and queue-ejection sequence of mono#4093, the
//! rejection of mono#5055, and the rule that every conflict classification the
//! engine produces is the engine's to resolve.

use super::*;
use boss_engine_runtime::merge_conflict_handoff::{
    ConflictReport, ConflictReportOutcome, ConflictSource, report_conflict,
};
use boss_engine_runtime::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess, MergeFailure, MergeFailureKind};
use boss_engine_runtime::work::{
    CreateExecutionInput, GithubMergeIntentInsertInput, ReviewVerdictInput, WorkerPrCompletionTarget,
};
use boss_work_db::WorkDbTestCreators;
use std::sync::Mutex;

#[derive(Default)]
struct Queue {
    submitted: Mutex<Vec<String>>,
    disarmed: Mutex<usize>,
    /// Refuse the next merge with this.
    refusal: Mutex<Option<MergeFailure>>,
}

#[async_trait]
impl DirectMergeExecutor for Queue {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        panic!("a resumed merge must pin its repaired head")
    }

    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> Result<DirectMergeSuccess> {
        let head = head.expect("pinned head");
        if let Some(refusal) = self.refusal.lock().unwrap().take() {
            return Err(refusal.into());
        }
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
    async fn assess_for_ready(
        &self,
        _: &str,
        approved: &str,
        repaired: &str,
        _: &boss_engine_merge_intent_review::RepairReviewContext,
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
            gate_outcome: boss_engine_runtime::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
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
    let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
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
        let (attempt_id, revision_id) = if !ci_fix || round > 0 {
            // GitHub still reads the rejected head clean. The engine started
            // the fix from the queue's verdict alone.
            let attempt = db
                .active_conflict_resolution_for_work_item(&id)
                .unwrap()
                .unwrap_or_else(|| panic!("round {round}: the queue's conflict verdict starts a resolution"));
            let revision = attempt.revision_task_id.clone().expect("a revision resolves it");
            (attempt.id, revision)
        } else {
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
                    &boss_engine_runtime::work::FakePrStateChecker::always(
                        boss_engine_runtime::work::PrOpenState::Open,
                    ),
                )
                .unwrap();
            db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
                .unwrap();
            (attempt.id, revision.id)
        };
        assert_eq!(db.active_merge_intent(&id, pr).unwrap().unwrap().id, request.id);
        if ci_fix && round == 0 {
            assert!(db.merge_disarm_pending(&id, pr).unwrap());
            boss_engine_runtime::merge_when_ready::disarm_stopped_merge(&db, &publisher, &candidate, queue.as_ref())
                .await;
            assert_eq!(*queue.disarmed.lock().unwrap(), 1);
            assert_eq!(db.active_merge_intent(&id, pr).unwrap().unwrap().id, request.id);
        }
        // Retire before publication: production completion must copy the receipt back.
        db.mark_conflict_resolution_succeeded(&attempt_id, None).unwrap();
        // On the timeline the fix finishes before the next ejection.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET finished_at = ?2 WHERE id = ?1",
                rusqlite::params![attempt_id, (epoch_base + 150 + round * 60).to_string()],
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision_id)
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
                [&attempt_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(receipt, produced);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&revision_id])
            .unwrap();
        if ci_fix && round == 1 {
            let ci = db
                .insert_ci_remediation(
                    boss_engine_runtime::work::CiRemediationInsertInput::builder()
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
                rusqlite::params![attempt_id, (epoch_base + 150 + round * 60).to_string()],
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
        // The rounds are too far apart to count as repeated attempts.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE conflict_resolutions SET created_at = ?1",
                [(epoch_base - boss_work_db::CHURN_GUARD_WINDOW_SECS).to_string()],
            )
            .unwrap();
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
    let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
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
        card.merge_queue_state.as_deref(),
        Some("merge_requested"),
        "active intent stays in Merging after the conflict gate clears"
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
    assert_eq!(card.review_section, None);
    assert_eq!(
        card.merge_popover_status.as_ref().unwrap().summary,
        "Merge: AI review has not started"
    );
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

const REJECTED: &str = "rejected-head";
const RESOLVED: &str = "resolved-head";
const CONFLICTING: boss_observation_contracts::OpenPrMergeability =
    boss_observation_contracts::OpenPrMergeability::Conflict;
const MERGEABLE: boss_observation_contracts::OpenPrMergeability = boss_observation_contracts::OpenPrMergeability::Clean;

/// A PR in review whose merge the owner requested once, at [`REJECTED`], and
/// GitHub's queue accepted.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct RequestedMerge {
    db: WorkDb,
    pr: String,
    candidate: PendingMergeCheck,
    request_id: String,
    queue: Arc<Queue>,
    host: CoreSweepHost,
    publisher: RecordingPublisher,
    probe: Arc<StubProbe>,
}

impl RequestedMerge {
    fn new() -> Self {
        // The poller remembers, per PR and database path, which observation it
        // applied last, so fixtures in one process need PRs of their own.
        static NEXT_PR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(5055);
        let number = NEXT_PR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let pr = format!("https://github.com/requested/merge/pull/{number}");
        let (product_id, id) = make_chore_in_review(&db, "Merge requested", &pr);
        let request_id = db.record_merge_intent(&id, &pr, Some(REJECTED)).unwrap().id;
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&id)
                .pr_url(&pr)
                .head_sha(REJECTED)
                .build(),
            "{}",
        )
        .unwrap();
        let queue = Arc::new(Queue::default());
        let this = Self::builder()
            .candidate(PendingMergeCheck {
                work_item_id: id,
                product_id,
                pr_url: pr.clone(),
            })
            .host(
                core_host()
                    .with_merge_executor(queue.clone())
                    .with_merge_review(Arc::new(RepairReview::default())),
            )
            .publisher(RecordingPublisher::default())
            .probe(StubProbe::new())
            .db(db)
            .pr(pr)
            .request_id(request_id)
            .queue(queue)
            .build();
        this.let_pass(600);
        this
    }

    fn id(&self) -> &str {
        &self.candidate.work_item_id
    }

    /// Let `secs` pass, by moving every time recorded so far back.
    fn let_pass(&self, secs: i64) {
        let conn = self.db.connect().unwrap();
        for (table, column) in [
            ("merge_intents", "created_at"),
            ("merge_intents", "last_dequeue_at"),
            ("tasks", "github_dequeue_at"),
            ("github_merge_intents", "created_at"),
            ("merge_conflict_owed_fixes", "observed_at"),
            ("conflict_resolutions", "created_at"),
            ("conflict_resolutions", "finished_at"),
        ] {
            conn.execute(
                &format!("UPDATE {table} SET {column} = CAST({column} AS INTEGER) - ?1 WHERE {column} IS NOT NULL"),
                [secs],
            )
            .unwrap();
        }
    }

    /// GitHub's queue removes the PR, `reason` as GitHub spells it.
    async fn queue_removes(&self, reason: &str) {
        self.queue_removes_head(reason, REJECTED).await;
    }

    async fn queue_removes_head(&self, reason: &str, head: &str) {
        boss_engine_merge_poller::test_support::observe_merge_queue_departure(
            &self.db,
            &self.publisher,
            &self.candidate,
            MergeQueueDequeueEvent {
                reason: reason.into(),
                pr_head_oid: Some(head.into()),
                created_at: Some(
                    chrono::DateTime::from_timestamp(boss_engine_utils::epoch_time::now_epoch_secs(), 0)
                        .unwrap()
                        .to_rfc3339(),
                ),
                before_commit_oid: None,
                queue_base_oid: None,
            },
        )
        .await;
    }

    async fn pass(&self, mergeability: boss_observation_contracts::OpenPrMergeability, head: &str) {
        let status = OpenPrStatus {
            mergeability,
            ci: boss_observation_contracts::OpenPrCiStatus::Clean,
        };
        self.probe
            .set_with_base_head(&self.pr, PrLifecycleState::Open(status), "base", head);
        run_one_pass(
            &self.db,
            self.probe.as_ref(),
            &self.publisher,
            None,
            None,
            Some(&self.host),
        )
        .await;
    }

    fn blocking(&self) -> Option<boss_protocol::MergeBlockingState> {
        match self.db.get_work_item(self.id()).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task.merge_blocking_state.map(|state| *state),
            other => panic!("expected a chore, got {other:?}"),
        }
    }

    /// The revision of the one resolution in flight, if there is one.
    fn resolving_revision(&self) -> Option<String> {
        self.db
            .active_conflict_resolution_for_work_item(self.id())
            .unwrap()
            .map(|attempt| attempt.revision_task_id.expect("a revision resolves it"))
    }

    fn submitted(&self) -> Vec<String> {
        self.queue.submitted.lock().unwrap().clone()
    }

    /// The owner's one request stands, and it is the only one ever recorded.
    fn assert_request_stands(&self, case: &str) {
        let active = self.db.active_merge_intent(self.id(), &self.pr).unwrap();
        assert_eq!(active.map(|i| i.id).as_ref(), Some(&self.request_id), "{case}");
        let requests: i64 = self
            .db
            .connect()
            .unwrap()
            .query_row("SELECT count(*) FROM merge_intents", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            requests, 1,
            "{case}: the owner is never asked to request the merge again"
        );
    }

    /// The card says that Boss is resolving the conflict and asks nobody for
    /// anything, and the request stands.
    fn assert_boss_resolves(&self, case: &str) {
        self.assert_request_stands(case);
        let blocking = self
            .blocking()
            .unwrap_or_else(|| panic!("{case}: the card explains the wait"));
        assert_eq!(
            (blocking.kind.as_str(), blocking.next_actor.as_deref()),
            (
                boss_protocol::MERGE_BLOCKING_KIND_RESOLVING_CONFLICT,
                Some(boss_protocol::NEXT_ACTOR_BOSS)
            ),
            "{case}: {blocking:?}"
        );
    }

    /// Nothing has started for the conflict on `head` yet, and GitHub keeps
    /// reading the PR as mergeable. The engine resolves it all the same.
    async fn assert_engine_starts_resolution(&self, head: &str, case: &str) {
        self.assert_boss_resolves(case);
        let submitted = self.submitted();
        self.let_pass(900);
        self.pass(MERGEABLE, head).await;
        assert!(self.resolving_revision().is_some(), "{case}: no resolution started");
        self.assert_boss_resolves(case);
        assert_eq!(self.submitted(), submitted, "{case}: merged again without a resolution");
    }

    /// The resolution's worker pushes `head` and finishes.
    fn resolution_pushes(&self, head: &str) {
        let revision = self.resolving_revision().expect("a resolution is running");
        let execution = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        self.db
            .record_worker_pr_completion(
                &execution.id,
                &self.pr,
                Some(head),
                None,
                WorkerPrCompletionTarget::InReview,
                None,
            )
            .unwrap()
            .expect("publication recorded");
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                [&revision],
            )
            .unwrap();
    }
}

/// mono#5055: the owner asked once, the queue rejected the PR for a conflict,
/// and the card asked them to request the merge again.
#[tokio::test]
async fn a_conflict_rejection_is_resolved_and_merged_under_the_first_request() {
    for github_reads in [MERGEABLE, CONFLICTING] {
        let case = format!("GitHub reads {github_reads:?}");
        let f = RequestedMerge::new();

        f.queue_removes("merge_conflict").await;
        // The same observation that records the rejection shows the fix.
        f.assert_boss_resolves(&case);
        let reasons = f.publisher.lifecycle_reasons().await;
        assert!(
            reasons.iter().any(|r| r == "merge_conflict_resolution_requested"),
            "{case}: {reasons:?}"
        );

        // The rejected head is never merged again as it is.
        f.pass(github_reads, REJECTED).await;
        f.assert_boss_resolves(&case);
        f.let_pass(900);
        f.pass(github_reads, REJECTED).await;
        f.assert_boss_resolves(&case);
        assert_eq!(f.submitted(), Vec::<String>::new(), "{case}");

        f.resolution_pushes(RESOLVED);
        for _ in 0..3 {
            f.pass(MERGEABLE, RESOLVED).await;
        }
        assert_eq!(f.submitted(), [RESOLVED], "{case}: the resolved head is merged once");
        f.assert_request_stands(&case);
        assert_eq!(f.blocking(), None, "{case}");

        f.probe.set(&f.pr, PrLifecycleState::Merged);
        let outcome = run_one_pass(&f.db, f.probe.as_ref(), &f.publisher, None, None, Some(&f.host)).await;
        assert_eq!(outcome.merged, 1, "{case}");
    }
}

/// `main` can move again while a merge waits. Each resolution that worked is
/// followed by the next one, however many there are within the hour: only
/// attempts that did not work count towards giving up.
#[tokio::test]
async fn a_requested_merge_is_resolved_as_often_as_main_moves() {
    let f = RequestedMerge::new();
    let mut head = REJECTED.to_owned();
    let mut merged = Vec::new();
    for round in 0..=boss_work_db::CHURN_GUARD_THRESHOLD {
        let case = format!("conflict {round}");
        f.let_pass(60);
        f.queue_removes_head("merge_conflict", &head).await;
        f.assert_engine_starts_resolution(&head, &case).await;
        head = format!("resolved-head-{round}");
        f.resolution_pushes(&head);
        for _ in 0..3 {
            f.pass(MERGEABLE, &head).await;
        }
        merged.push(head.clone());
        assert_eq!(f.submitted(), merged, "{case}: the resolved head is merged once");
        f.assert_request_stands(&case);
    }
}

/// The rule in `docs/merge-intent.md`, "Conflicts are the engine's job": every
/// classification that means "this PR conflicts" starts the engine's own
/// resolution and never hands the merge back.
///
/// The cases come from the production declarations, which do not compile until
/// a new classification says whether it is a conflict. One that does and is
/// not routed fails here.
#[tokio::test]
async fn every_conflict_classification_is_resolved_by_the_engine() {
    // What GitHub's queue says when it removes a PR. Failed checks have their
    // own lane; every other reason that keeps the request is a conflict.
    for reason in boss_work_db::MERGE_QUEUE_ENGINE_FIXABLE_REASONS {
        let f = RequestedMerge::new();
        f.queue_removes(reason).await;
        f.assert_request_stands(reason);
        if *reason != "failed_checks" {
            f.assert_engine_starts_resolution(REJECTED, reason).await;
        }
    }

    // What GitHub says when it refuses the merge the engine asks for.
    for failure in MergeFailure::one_of_each() {
        let case = format!("{failure:?}");
        let f = RequestedMerge::new();
        f.queue_removes("merge_conflict").await;
        f.assert_engine_starts_resolution(REJECTED, &case).await;
        f.resolution_pushes(RESOLVED);
        f.let_pass(60);
        let is_conflict = failure.kind() == MergeFailureKind::MergeConflict;
        *f.queue.refusal.lock().unwrap() = Some(failure);
        for _ in 0..3 {
            if f.queue.refusal.lock().unwrap().is_some() {
                f.pass(MERGEABLE, RESOLVED).await;
            }
        }
        assert!(
            f.queue.refusal.lock().unwrap().is_none(),
            "{case}: the merge was not tried"
        );
        let owed = f.db.owed_merge_conflict_fix(f.id()).unwrap();
        assert_eq!(owed.is_some(), is_conflict, "{case}");
        if is_conflict {
            f.assert_engine_starts_resolution(RESOLVED, &case).await;
        }
    }

    // Every place in the engine that can find a conflict on its own.
    for source in ConflictSource::ALL {
        let case = source.to_string();
        let f = RequestedMerge::new();
        f.db.retire_github_merge_intent(f.id(), &f.pr, "dequeued").unwrap();
        let report = ConflictReport {
            source: *source,
            work_item_id: f.id(),
            pr_url: &f.pr,
            base_branch: Some("main"),
            head_sha: Some(REJECTED),
        };
        let outcome = report_conflict(&f.db, &report).unwrap();
        assert!(matches!(outcome, ConflictReportOutcome::Owed { .. }), "{case}");
        f.assert_engine_starts_resolution(REJECTED, &case).await;
    }
}

/// The one way back to the owner: the engine cannot resolve the conflict. The
/// card then says why, and the request still stands.
#[tokio::test]
async fn a_conflict_the_engine_may_not_resolve_comes_back_with_the_reason() {
    for github_reads in [MERGEABLE, CONFLICTING] {
        let case = format!("GitHub reads {github_reads:?}");
        let f = RequestedMerge::new();
        f.db.connect()
            .unwrap()
            .execute("UPDATE products SET auto_pr_maintenance_enabled = 0", [])
            .unwrap();
        f.queue_removes("merge_conflict").await;
        f.let_pass(900);
        f.pass(github_reads, REJECTED).await;

        f.assert_request_stands(&case);
        assert_eq!(f.resolving_revision(), None, "{case}");
        assert_eq!(f.submitted(), Vec::<String>::new(), "{case}");
        let blocking = f.blocking().expect("the card says why");
        assert_eq!(
            blocking.next_actor.as_deref(),
            Some(boss_protocol::NEXT_ACTOR_HUMAN),
            "{case}"
        );
        for said in ["automatic PR maintenance is turned off", "Turn it on before you retry"] {
            assert!(blocking.status_line.contains(said), "{case}: {blocking:?}");
        }
    }
}

/// With `merge_conflict_engine_owned` off a rejection records no owed fix, and
/// the card goes back to naming the rejection.
#[tokio::test]
async fn the_kill_switch_restores_the_old_rejection() {
    let f = RequestedMerge::new();
    f.db.set_merge_conflict_engine_owned(false).unwrap();
    f.queue_removes("merge_conflict").await;
    assert!(f.db.owed_merge_conflict_fix(f.id()).unwrap().is_none());
    assert_eq!(
        f.blocking().expect("rejected").kind,
        boss_protocol::MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT
    );
    f.let_pass(900);
    f.pass(MERGEABLE, REJECTED).await;
    assert_eq!(f.resolving_revision(), None);
}
