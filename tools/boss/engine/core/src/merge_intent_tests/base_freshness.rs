//! A standing request whose base is old, followed through the real waiting and
//! repair continuation paths. Only the rebase and the base lookup are faked.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

use boss_engine_merge_freshness::{
    BaseAge, BaseAgeLookup, FreshnessGate, FreshnessPolicy, PrHead, QueueHost, UpdateOutcome,
};
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};

use super::*;
use crate::merge_freshness_wiring::with_gate;
use crate::merge_when_ready::resume_waiting_merge;
use crate::work::{CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE, ConflictResolutionInsertInput, MergeFreshnessResult};

/// Stands in for the engine's mechanical rebase, which records what it pushed
/// as a `ci_merge_rebase` attempt.
struct Rebase {
    db: WorkDb,
    updated: Mutex<Vec<String>>,
    checks_pending: AtomicBool,
    /// When set, the rebase waits here until released.
    stall: Mutex<Option<Arc<Notify>>>,
}

impl Rebase {
    fn new(db: WorkDb) -> Arc<Self> {
        Arc::new(Self {
            db,
            updated: Mutex::default(),
            checks_pending: AtomicBool::new(false),
            stall: Mutex::default(),
        })
    }
}

#[async_trait]
impl QueueHost for Rebase {
    async fn is_queueable(&self, _: &PendingMergeCheck, head: &PrHead) -> bool {
        head.head_sha == APPROVED
    }

    async fn head_awaiting_checks(&self, _: &PendingMergeCheck) -> Option<String> {
        self.checks_pending.load(Ordering::SeqCst).then(|| APPROVED.to_owned())
    }

    async fn update(&self, candidate: &PendingMergeCheck, head_sha: &str) -> UpdateOutcome {
        self.updated.lock().unwrap().push(head_sha.to_owned());
        let stall = self.stall.lock().unwrap().clone();
        if let Some(stall) = stall {
            stall.notified().await;
        }
        let attempt = self
            .db
            .insert_conflict_resolution_with_source(
                ConflictResolutionInsertInput {
                    product_id: candidate.product_id.clone(),
                    work_item_id: candidate.work_item_id.clone(),
                    pr_url: candidate.pr_url.clone(),
                    pr_number: 1,
                    head_branch: "feature".into(),
                    base_branch: "main".into(),
                    base_sha_at_trigger: None,
                    head_sha_before: Some(head_sha.to_owned()),
                },
                CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
            )
            .unwrap()
            .expect("a new attempt");
        self.db
            .mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
            .unwrap();
        UpdateOutcome::Pushed {
            new_head_sha: Some(FIXED.into()),
        }
    }

    async fn card_changed(&self, _: &PendingMergeCheck) {}

    async fn reconcile(&self, _: &str) {}
}

struct ElevenHoursOld;

#[async_trait]
impl BaseAgeLookup for ElevenHoursOld {
    async fn head(&self, _: &str) -> anyhow::Result<PrHead> {
        Ok(PrHead {
            head_sha: APPROVED.into(),
            base_branch: "main".into(),
        })
    }

    async fn base_age(&self, _: &str, _: &str, _: &str) -> anyhow::Result<BaseAge> {
        Ok(BaseAge {
            base_sha: "base".into(),
            base_committed_at: boss_engine_utils::epoch_time::now_epoch_secs() - 11 * 3600,
            behind_by: 3,
        })
    }
}

struct SixHours;

impl FreshnessPolicy for SixHours {
    fn enabled(&self) -> bool {
        true
    }

    fn max_base_age_secs(&self) -> i64 {
        6 * 3600
    }

    fn keeps_accepted_repair_heads(&self) -> bool {
        true
    }
}

/// A clicked, waiting request whose old base has just been rebased from
/// [`APPROVED`] to [`FIXED`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Updated {
    _dir: tempfile::TempDir,
    f: Fixture,
    github: Arc<FakeGitHub>,
    executor: Arc<dyn DirectMergeExecutor>,
    rebase: Arc<Rebase>,
    intent_id: String,
}

fn probe_at(head: &str, ci: OpenPrCiStatus) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(PR)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci,
        }))
        .head_ref_oid(head)
        .labels(vec![])
        .review(PrReviewState::Unknown)
        .raw_merge_state_status("CLEAN")
        .build()
}

async fn updated() -> Updated {
    // On disk so the gate can hold its own handle to the same database.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let open = || boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
    let f = fixture_in(open(), APPROVED);
    let id = f.candidate.work_item_id.clone();
    f.db.record_merge_observation(
        &id,
        MergeLedgerEvent::Requested,
        "merge_when_ready",
        ("human", "app_button", "handle_merge_when_ready"),
    )
    .unwrap();
    f.db.record_waiting_merge_intent(&id, PR, APPROVED).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    let intent_id = f.standing().unwrap().id;
    let github = Arc::new(FakeGitHub::default());
    let rebase = Rebase::new(open());
    let gate = FreshnessGate::builder()
        .work_db(Arc::new(open()))
        .host(rebase.clone())
        .lookup(Arc::new(ElevenHoursOld))
        .policy(Arc::new(SixHours))
        .build();
    let executor = with_gate(github.clone(), gate);
    let green = probe_at(APPROVED, OpenPrCiStatus::Clean);
    resume_waiting_merge(&f.db, &NoopExecutionPublisher, &f.candidate, &green, executor.as_ref()).await;
    assert!(github.merges().is_empty(), "the old base is not submitted");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while f.db.merge_freshness_update(&intent_id).unwrap().unwrap().result == MergeFreshnessResult::Updating {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the update finishes");
    Updated {
        _dir: dir,
        f,
        github,
        executor,
        rebase,
        intent_id,
    }
}

impl Updated {
    /// One poller pass that sees the rebased head.
    async fn poll(&self, ci: OpenPrCiStatus, stored_ci: &'static str) {
        self.f.observe(FIXED, stored_ci);
        let probe = probe_at(FIXED, ci);
        resume_waiting_merge(
            &self.f.db,
            &NoopExecutionPublisher,
            &self.f.candidate,
            &probe,
            self.executor.as_ref(),
        )
        .await;
    }
}

#[tokio::test]
async fn an_updated_request_is_merged_on_the_new_head_without_a_second_click() {
    let u = updated().await;
    assert!(
        u.f.on_card()
            .unwrap()
            .detail
            .unwrap()
            .starts_with("Updated to the latest main")
    );

    u.poll(OpenPrCiStatus::InFlight, "in_progress").await;
    assert!(u.github.merges().is_empty(), "checks have not passed on the new head");

    u.f.observe(FIXED, "success");
    u.f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    settle_after_clean_probe(
        &u.f.db,
        &NoopExecutionPublisher,
        &u.f.candidate,
        u.executor.as_ref(),
        &EquivalentReview,
    )
    .await;

    // The base is still reported old, as when `main` has moved again.
    assert_eq!(u.github.merges(), [FIXED]);
    assert_eq!(*u.rebase.updated.lock().unwrap(), [APPROVED]);
    assert_eq!(u.f.standing().unwrap().id, u.intent_id);
}

#[tokio::test]
async fn a_check_that_fails_after_the_update_keeps_the_request_for_repair() {
    let u = updated().await;

    u.poll(OpenPrCiStatus::Failing { failures: vec![] }, "failure").await;

    let standing = u.f.standing().expect("the request waits for the fix");
    assert_eq!(standing.id, u.intent_id);
    assert_eq!(standing.status, MERGE_INTENT_ACTIVE);
    assert!(u.github.merges().is_empty());
}

/// A review-ready work item and the gated executor its merge goes through.
fn gated(dir: &tempfile::TempDir) -> (Fixture, Arc<FakeGitHub>, Arc<Rebase>, Arc<dyn DirectMergeExecutor>) {
    let path = dir.path().join("state.db");
    let open = || boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
    let f = fixture_in(open(), APPROVED);
    let github = Arc::new(FakeGitHub::default());
    let rebase = Rebase::new(open());
    let gate = FreshnessGate::builder()
        .work_db(Arc::new(open()))
        .host(rebase.clone())
        .lookup(Arc::new(ElevenHoursOld))
        .policy(Arc::new(SixHours))
        .build();
    let executor = with_gate(github.clone(), gate);
    (f, github, rebase, executor)
}

/// What a Merge click leaves behind when the gate defers it.
fn click(f: &Fixture) -> String {
    let id = &f.candidate.work_item_id;
    f.db.record_merge_observation(
        id,
        MergeLedgerEvent::Requested,
        "merge_when_ready",
        ("human", "app_button", "handle_merge_when_ready"),
    )
    .unwrap();
    f.db.record_waiting_merge_intent(id, PR, APPROVED).unwrap();
    f.standing().unwrap().id
}

async fn wait_for_update(f: &Fixture, intent_id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let record = f.db.merge_freshness_update(intent_id).unwrap();
            if record.is_some_and(|record| record.result != MergeFreshnessResult::Updating) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the update finishes");
}

async fn pass(f: &Fixture, executor: &dyn DirectMergeExecutor, head: &str, ci: OpenPrCiStatus) {
    let probe = probe_at(head, ci);
    resume_waiting_merge(&f.db, &NoopExecutionPublisher, &f.candidate, &probe, executor).await;
}

#[tokio::test]
async fn a_click_with_pending_checks_on_an_old_base_updates_once_they_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (f, github, rebase, executor) = gated(&dir);
    rebase.checks_pending.store(true, Ordering::SeqCst);
    f.observe(APPROVED, "in_progress");

    // The click must not arm auto-merge, which would queue the old head.
    let deferred = executor.defers_for_base_update(&f.candidate.work_item_id, PR).await;
    assert_eq!(deferred.as_deref(), Some(APPROVED));
    let intent_id = click(&f);
    pass(&f, executor.as_ref(), APPROVED, OpenPrCiStatus::InFlight).await;
    assert!(github.merges().is_empty());
    assert!(rebase.updated.lock().unwrap().is_empty());

    rebase.checks_pending.store(false, Ordering::SeqCst);
    f.observe(APPROVED, "success");
    pass(&f, executor.as_ref(), APPROVED, OpenPrCiStatus::Clean).await;
    wait_for_update(&f, &intent_id).await;

    assert!(github.merges().is_empty(), "the old base is not submitted");
    assert_eq!(*rebase.updated.lock().unwrap(), [APPROVED]);
}

#[tokio::test]
async fn a_second_click_during_an_update_merges_the_updated_head() {
    let dir = tempfile::tempdir().unwrap();
    let (f, github, rebase, executor) = gated(&dir);
    let stall = Arc::new(Notify::new());
    *rebase.stall.lock().unwrap() = Some(stall.clone());
    let first = click(&f);
    pass(&f, executor.as_ref(), APPROVED, OpenPrCiStatus::Clean).await;

    let second = click(&f);
    assert_ne!(first, second);
    // Later than anything the rebase recorded, so only the update record ties
    // the new head to the engine.
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) + 60 WHERE id = ?1",
            [&second],
        )
        .unwrap();
    pass(&f, executor.as_ref(), APPROVED, OpenPrCiStatus::Clean).await;
    stall.notify_one();
    wait_for_update(&f, &first).await;

    f.observe(FIXED, "success");
    f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    pass(&f, executor.as_ref(), FIXED, OpenPrCiStatus::Clean).await;
    settle_after_clean_probe(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        executor.as_ref(),
        &EquivalentReview,
    )
    .await;

    assert_eq!(github.merges(), [FIXED]);
    assert_eq!(f.standing().unwrap().id, second);
}
