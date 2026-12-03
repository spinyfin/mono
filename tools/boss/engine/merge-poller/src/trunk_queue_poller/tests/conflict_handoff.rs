//! A queue eviction caused by a merge conflict is handed to the conflict lane
//! as it is observed, whatever GitHub says about the PR's mergeability.
//!
//! The lane is a recording double here, so these tests pin the hand-off: when
//! the lane is asked, how often, and what the intent and the attention item
//! say afterwards. The engine's own suite (`conflict_watch_tests`) drives the
//! real lane from the same call.

use boss_execution_contracts::{CubeClient, ExecutionPublisher};

use super::*;
use crate::host::{ConflictCleared, ConflictHandling, ConflictResponse, QueueConflictHandoff};
use crate::work::PrStateChecker;
use crate::{OpenPrStatus, PrLifecycleState, PrReviewState};

/// The comment Trunk posted on flunge#2082.
const VS_BASE_CONFLICT_COMMENT: &str =
    "❌ This pull request could not start testing because there was a merge conflict.";

/// Answers queue evictions from a scripted sequence (repeating the last reply
/// once exhausted) and remembers every call.
struct RecordingLane {
    answers: Mutex<std::collections::VecDeque<QueueConflictHandoff>>,
    fallback: QueueConflictHandoff,
    asked: Mutex<Vec<(PendingMergeCheck, PrLifecycleProbe, Option<u64>)>>,
}

impl RecordingLane {
    fn answering(answer: QueueConflictHandoff) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(std::collections::VecDeque::new()),
            fallback: answer,
            asked: Mutex::new(Vec::new()),
        })
    }

    fn answering_sequence(answers: impl IntoIterator<Item = QueueConflictHandoff>) -> Arc<Self> {
        let queue: std::collections::VecDeque<_> = answers.into_iter().collect();
        let fallback = queue.back().cloned().unwrap_or(QueueConflictHandoff::RevisionSpawned);
        Arc::new(Self {
            answers: Mutex::new(queue),
            fallback,
            asked: Mutex::new(Vec::new()),
        })
    }

    fn asked(&self) -> Vec<(PendingMergeCheck, PrLifecycleProbe, Option<u64>)> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl ConflictHandling for RecordingLane {
    async fn on_queue_conflict_eviction(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: &dyn PrStateChecker,
        candidate: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
        colliding_pr: Option<u64>,
    ) -> QueueConflictHandoff {
        self.asked
            .lock()
            .unwrap()
            .push((candidate.clone(), probe.clone(), colliding_pr));
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone())
    }

    async fn on_conflict_detected(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: ConflictResponse<'_>,
        _: &dyn PrStateChecker,
        _: &PendingMergeCheck,
        _: &PrLifecycleProbe,
    ) -> bool {
        false
    }

    async fn on_conflict_resolved(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: Option<&dyn CubeClient>,
        _: &PendingMergeCheck,
        _: ConflictCleared<'_>,
    ) -> bool {
        false
    }

    fn retire_moot_conflict_revisions(&self, _: &WorkDb, _: &PendingMergeCheck, _: &[String]) -> usize {
        0
    }
}

/// What GitHub says about the evicted PR when the poller reads it.
fn github_reads(pr_number: i64, status: OpenPrStatus) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr_url(pr_number))
        .state(PrLifecycleState::Open(status))
        .base_ref_oid("base-sha")
        .head_ref_oid("head-sha")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

/// Evidence for an eviction Trunk itself attributed to a merge conflict.
fn conflict_eviction(github: Option<PrLifecycleProbe>) -> Arc<StubEvictionEvidence> {
    Arc::new(StubEvictionEvidence {
        answers: StubEvictionEvidenceAnswers {
            bot_comment: Some(VS_BASE_CONFLICT_COMMENT.to_owned()),
            pr_snapshot: Mutex::new(github),
            ..StubEvictionEvidenceAnswers::default()
        },
        ..StubEvictionEvidence::default()
    })
}

/// One PR that was testing in the queue and then left it `failed`, swept as
/// many times as a test asks.
struct EvictedPr {
    api: StubTrunkApi,
    publisher: RecordingPublisher,
    probe: TrunkQueueProbe,
    started: Instant,
    passes: u64,
}

impl EvictedPr {
    fn new(pr_number: u64, evidence: Arc<StubEvictionEvidence>, lane: Arc<RecordingLane>) -> Self {
        let api = StubTrunkApi::with_queue(vec![
            Ok(queue_of(
                TrunkQueueState::Running,
                vec![entry_of(pr_number, TrunkPrState::Testing)],
            )),
            Ok(queue_of(TrunkQueueState::Running, Vec::new())),
        ]);
        api.set_entry(
            pr_number,
            Ok(entry_of_with_state_changed_at(
                pr_number,
                TrunkPrState::Failed,
                "2026-11-26T09:12:00.000Z",
            )),
        );
        Self {
            api,
            publisher: RecordingPublisher::default(),
            probe: probe_with(evidence).with_conflict_lane(lane),
            started: Instant::now(),
            passes: 0,
        }
    }

    /// The pass that sees the PR testing, then the one that finds it evicted.
    async fn sweep_through_the_eviction(&mut self, db: &WorkDb) -> TrunkSweepOutcome {
        self.sweep(db).await;
        self.sweep(db).await
    }

    async fn sweep(&mut self, db: &WorkDb) -> TrunkSweepOutcome {
        let ctx = TrunkSweepContext {
            contract_fetcher: &crate::queue_ci_contract::tests::FakeFetcher(None),
            work_db: db,
            publisher: &self.publisher,
            api: &self.api,
        };
        let at = self.started + Duration::from_secs(31 * self.passes);
        self.passes += 1;
        self.probe.run_pass(&ctx, at).await
    }
}

fn intent_state(db: &WorkDb, task_id: &str) -> Option<String> {
    db.get_active_trunk_merge_intent(task_id)
        .unwrap()
        .expect("the intent stays active for the resubmit")
        .last_trunk_state
}

fn attention_bodies(db: &WorkDb, task_id: &str) -> Vec<String> {
    db.list_attention_items_for_work_item(task_id)
        .unwrap()
        .into_iter()
        .map(|item| item.body_markdown)
        .collect()
}

/// flunge#2082: the queue check failed with a merge conflict while GitHub
/// reported the PR `MERGEABLE` with CI green. Nothing on GitHub will ever
/// flag that PR as conflicting, so the eviction itself has to start the fix —
/// once, however many sweeps see the same evicted entry afterwards.
#[tokio::test]
async fn a_queue_conflict_on_a_pr_github_calls_mergeable_starts_one_conflict_remediation() {
    let (_tmp, db) = crate::test_support::open_db();
    let (product_id, task_id) = seed_intent(&db, "queue-conflict-mergeable", 2082);
    set_github_mergeable_state(&db, &task_id, "mergeable");
    let github = github_reads(2082, OpenPrStatus::clean());
    let evidence = conflict_eviction(Some(github.clone()));
    let lane = RecordingLane::answering(QueueConflictHandoff::RevisionSpawned);
    let mut pr = EvictedPr::new(2082, Arc::clone(&evidence), Arc::clone(&lane));

    let outcome = pr.sweep_through_the_eviction(&db).await;

    assert_eq!(outcome.merge_side_evictions, 1);
    assert_eq!(outcome.evictions_detected, 0, "a conflict is not a CI failure");
    assert_eq!(ci_ledger_state(&db, &task_id), (0, 0), "and spends no CI attempt");
    let asked = lane.asked();
    assert_eq!(asked.len(), 1, "the conflict lane is asked for the fix");
    let (candidate, probe, colliding_pr) = &asked[0];
    assert_eq!(candidate.work_item_id, task_id);
    assert_eq!(candidate.product_id, product_id);
    assert_eq!(candidate.pr_url, pr_url(2082));
    assert_eq!(*colliding_pr, None);
    assert_eq!(
        probe, &github,
        "with the PR as GitHub reads it, so the attempt records its head and base",
    );
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
        "the conflict lane owns the slot until its revision lands and the PR is resubmitted",
    );
    assert_eq!(
        attention_kinds(&db, &task_id),
        vec![TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND.to_owned()],
    );
    assert!(
        attention_bodies(&db, &task_id)[0].contains("Boss created a merge-conflict revision"),
        "the item reports the remediation that is under way",
    );

    for _ in 0..3 {
        let later = pr.sweep(&db).await;
        assert_eq!(later.merge_side_evictions, 0);
    }
    assert_eq!(
        lane.asked().len(),
        1,
        "later sweeps of the same eviction ask for nothing more"
    );
    assert_eq!(attention_kinds(&db, &task_id).len(), 1);
}

/// A remediation already on the PR is the lane's answer to give; the hand-off
/// still completes so the PR is resubmitted when that remediation lands.
#[tokio::test]
async fn a_remediation_already_in_flight_still_takes_over_the_queue_slot() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-in-flight", 2083);
    let evidence = conflict_eviction(Some(github_reads(2083, OpenPrStatus::clean())));
    let lane = RecordingLane::answering(QueueConflictHandoff::AlreadyInFlight);
    let mut pr = EvictedPr::new(2083, evidence, Arc::clone(&lane));

    let outcome = pr.sweep_through_the_eviction(&db).await;

    assert_eq!(outcome.merge_side_evictions, 1);
    assert_eq!(lane.asked().len(), 1);
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
    assert!(attention_bodies(&db, &task_id)[0].contains("already in progress"));
}

/// When the lane starts nothing, the owner is told so and told why — the item
/// must not promise a fix nobody is making.
#[tokio::test]
async fn a_remediation_that_could_not_start_is_reported_with_its_reason() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-not-started", 2084);
    let evidence = conflict_eviction(Some(github_reads(2084, OpenPrStatus::clean())));
    let lane = RecordingLane::answering(QueueConflictHandoff::NotStarted {
        reason: "automatic PR maintenance is turned off for this PR".to_owned(),
    });
    let mut pr = EvictedPr::new(2084, evidence, Arc::clone(&lane));

    pr.sweep_through_the_eviction(&db).await;

    let bodies = attention_bodies(&db, &task_id);
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0]
            .contains("Boss did not start an automatic rebase: automatic PR maintenance is turned off for this PR"),
        "got: {}",
        bodies[0],
    );
    assert!(!bodies[0].contains("resubmitted to the queue automatically"));
}

/// GitHub agreeing that the head conflicts is the case the regular conflict
/// sweep already owns, mechanical rebase included. Asking the lane here as
/// well would start a second remediation alongside it.
#[tokio::test]
async fn a_pr_github_also_calls_conflicting_is_left_to_the_conflict_sweep() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-github-agrees", 2085);
    let evidence = conflict_eviction(Some(github_reads(2085, OpenPrStatus::conflict_only())));
    let lane = RecordingLane::answering(QueueConflictHandoff::RevisionSpawned);
    let mut pr = EvictedPr::new(2085, evidence, Arc::clone(&lane));

    let outcome = pr.sweep_through_the_eviction(&db).await;

    assert_eq!(outcome.merge_side_evictions, 1);
    assert!(lane.asked().is_empty());
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
    assert!(attention_bodies(&db, &task_id)[0].contains("picks it up on its next sweep"));
}

/// The PR has to be read from GitHub before an attempt can be opened for it.
/// A failed read must not conclude the eviction: every later sweep tries
/// again, and the remediation starts as soon as the read succeeds.
#[tokio::test]
async fn an_eviction_whose_pr_cannot_be_read_is_retried_until_it_can() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-unreadable", 2086);
    let evidence = conflict_eviction(None);
    let lane = RecordingLane::answering(QueueConflictHandoff::RevisionSpawned);
    let mut pr = EvictedPr::new(2086, Arc::clone(&evidence), Arc::clone(&lane));

    let outcome = pr.sweep_through_the_eviction(&db).await;
    let again = pr.sweep(&db).await;

    assert_eq!(outcome.merge_side_evictions + again.merge_side_evictions, 0);
    assert!(lane.asked().is_empty());
    assert_eq!(
        *evidence.calls.pr_snapshot_calls.lock().unwrap(),
        2,
        "each sweep reads the PR again rather than treating the eviction as dealt with",
    );
    assert_ne!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
        "nothing has taken the slot over yet",
    );
    assert!(attention_kinds(&db, &task_id).is_empty());
    let (queue_state, _) = stored_queue_state(&db, &task_id);
    assert_eq!(queue_state, None, "the card has left the Merging lane all the same");

    *evidence.answers.pr_snapshot.lock().unwrap() = Some(github_reads(2086, OpenPrStatus::clean()));
    let recovered = pr.sweep(&db).await;

    assert_eq!(recovered.merge_side_evictions, 1);
    assert_eq!(lane.asked().len(), 1);
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
}

/// A transient failure inside the conflict lane (DB error, transient gh probe
/// failure during revision creation) must NOT write the
/// `SUPERSEDED_BY_CONFLICT` sentinel — doing so would permanently drop the
/// eviction with no revision. Instead the eviction is forgotten so the next
/// sweep retries until the lane succeeds.
#[tokio::test]
async fn a_transient_lane_failure_is_retried_until_remediation_starts() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-transient-lane", 2087);
    let evidence = conflict_eviction(Some(github_reads(2087, OpenPrStatus::clean())));
    let lane = RecordingLane::answering_sequence([
        QueueConflictHandoff::RetryableFailure {
            reason: "the rebase task could not be created".to_owned(),
        },
        QueueConflictHandoff::RevisionSpawned,
    ]);
    let mut pr = EvictedPr::new(2087, Arc::clone(&evidence), Arc::clone(&lane));

    let first = pr.sweep_through_the_eviction(&db).await;

    assert_eq!(first.merge_side_evictions, 0);
    assert_eq!(first.evictions_detected, 0);
    assert_eq!(ci_ledger_state(&db, &task_id), (0, 0));
    assert_eq!(lane.asked().len(), 1);
    assert_ne!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
        "a retryable failure must not write the dedup sentinel",
    );
    assert!(attention_kinds(&db, &task_id).is_empty());

    let second = pr.sweep(&db).await;

    assert_eq!(second.merge_side_evictions, 1);
    assert_eq!(second.evictions_detected, 0);
    assert_eq!(ci_ledger_state(&db, &task_id), (0, 0));
    assert_eq!(lane.asked().len(), 2);
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
    assert!(attention_bodies(&db, &task_id)[0].contains("Boss created a merge-conflict revision"));

    for _ in 0..2 {
        let later = pr.sweep(&db).await;
        assert_eq!(later.merge_side_evictions, 0);
    }
    assert_eq!(lane.asked().len(), 2, "dedups once the hand-off succeeded");
}

/// A fault that outlasts several sweeps keeps the eviction owed: no sentinel,
/// no attention item, no CI spend — until the lane recovers, and then exactly
/// one hand-off completes.
#[tokio::test]
async fn repeated_transient_lane_failures_leave_the_eviction_owed_until_recovery() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-transient-repeated", 2097);
    let evidence = conflict_eviction(Some(github_reads(2097, OpenPrStatus::clean())));
    let retryable = || QueueConflictHandoff::RetryableFailure {
        reason: "the rebase task could not be created".to_owned(),
    };
    let lane = RecordingLane::answering_sequence([
        retryable(),
        retryable(),
        retryable(),
        retryable(),
        QueueConflictHandoff::RevisionSpawned,
    ]);
    let mut pr = EvictedPr::new(2097, Arc::clone(&evidence), Arc::clone(&lane));

    pr.sweep_through_the_eviction(&db).await;
    for _ in 0..3 {
        let outcome = pr.sweep(&db).await;
        assert_eq!(outcome.merge_side_evictions, 0);
    }
    assert_eq!(lane.asked().len(), 4, "every sweep asks the lane again");
    assert_ne!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
        "no sentinel while the failures are retryable",
    );
    assert!(attention_kinds(&db, &task_id).is_empty());
    assert_eq!(ci_ledger_state(&db, &task_id), (0, 0), "no CI remediation");

    let recovered = pr.sweep(&db).await;
    assert_eq!(recovered.merge_side_evictions, 1);
    assert_eq!(recovered.evictions_detected, 0);
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
    assert_eq!(attention_kinds(&db, &task_id).len(), 1);
    assert_eq!(ci_ledger_state(&db, &task_id), (0, 0));

    for _ in 0..2 {
        assert_eq!(pr.sweep(&db).await.merge_side_evictions, 0);
    }
    assert_eq!(lane.asked().len(), 5, "no further asks after the hand-off");
}

/// A sibling-in-queue eviction ("conflicted with #N") on a PR GitHub reports
/// MERGEABLE with green CI must go to the conflict lane with the colliding PR
/// number preserved, spend no CI budget, and dedup across subsequent sweeps.
#[tokio::test]
async fn a_sibling_in_queue_conflict_hands_the_colliding_pr_to_the_conflict_lane() {
    let (_tmp, db) = crate::test_support::open_db();
    let (_, task_id) = seed_intent(&db, "queue-conflict-sibling", 2088);
    set_github_mergeable_state(&db, &task_id, "mergeable");
    let github = github_reads(2088, OpenPrStatus::clean());
    let evidence = Arc::new(StubEvictionEvidence {
        answers: StubEvictionEvidenceAnswers {
            bot_comment: Some(
                "❌ This pull request could not start testing because it conflicted with #2080. \
                 To resolve, wait for #2080 to merge, or rebase or stack on top of #2080 and resubmit."
                    .to_owned(),
            ),
            pr_snapshot: Mutex::new(Some(github.clone())),
            ..StubEvictionEvidenceAnswers::default()
        },
        ..StubEvictionEvidence::default()
    });
    let lane = RecordingLane::answering(QueueConflictHandoff::RevisionSpawned);
    let mut pr = EvictedPr::new(2088, Arc::clone(&evidence), Arc::clone(&lane));

    let outcome = pr.sweep_through_the_eviction(&db).await;

    assert_eq!(outcome.merge_side_evictions, 1);
    assert_eq!(outcome.evictions_detected, 0, "a sibling conflict is not a CI failure");
    assert_eq!(ci_ledger_state(&db, &task_id), (0, 0), "no CI ledger use");
    let asked = lane.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].2, Some(2080), "colliding PR number is preserved");
    assert_eq!(
        intent_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
    );
    assert!(attention_bodies(&db, &task_id)[0].contains("Boss created a merge-conflict revision"));

    for _ in 0..3 {
        let later = pr.sweep(&db).await;
        assert_eq!(later.merge_side_evictions, 0);
    }
    assert_eq!(lane.asked().len(), 1, "dedups across sweeps");
}

/// C7: When a Trunk conflict eviction occurs on a PR with an accepted standing
/// merge request, handing it to remediation (RevisionSpawned or AlreadyInFlight)
/// projects the card into `resolving_conflicts` with a neutral status label
/// instead of snapping it back to Review. When remediation cannot start
/// (`NotStarted`), the card still snaps back to Review as before.
#[tokio::test]
async fn conflict_eviction_with_standing_request_projects_resolving_state() {
    for (pr_number, handoff, expect_resolving) in [
        (2089, QueueConflictHandoff::RevisionSpawned, true),
        (2090, QueueConflictHandoff::AlreadyInFlight, true),
        (
            2091,
            QueueConflictHandoff::NotStarted {
                reason: "automatic maintenance is off".to_owned(),
            },
            false,
        ),
    ] {
        let (_tmp, db) = crate::test_support::open_db();
        let (_, task_id) = seed_intent(&db, &format!("eviction-proj-{pr_number}"), pr_number);
        db.record_merge_intent(&task_id, &pr_url(pr_number), None).unwrap();
        set_github_mergeable_state(&db, &task_id, "mergeable");
        let github = github_reads(pr_number, OpenPrStatus::clean());
        let evidence = conflict_eviction(Some(github));
        let lane = RecordingLane::answering(handoff);
        let mut pr = EvictedPr::new(pr_number as u64, evidence, lane);

        let outcome = pr.sweep_through_the_eviction(&db).await;
        assert_eq!(outcome.merge_side_evictions, 1);

        let (queue_state, queue_detail) = stored_queue_state(&db, &task_id);
        if expect_resolving {
            assert_eq!(
                queue_state.as_deref(),
                Some("resolving_conflicts"),
                "PR #{pr_number} must stay in resolving_conflicts instead of snapping back to Review",
            );
            let detail = queue_detail.unwrap_or_default();
            assert!(
                detail.contains("Resolving conflicts with"),
                "PR #{pr_number} must have neutral resolving status label, got {detail}",
            );
        } else {
            assert_eq!(
                queue_state, None,
                "PR #{pr_number} with NotStarted must snap back to Review",
            );
        }
    }
}
