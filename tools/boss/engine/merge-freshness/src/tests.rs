use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use boss_work_db::test_support::{create_test_chore_manual, create_test_product_named, open_with_cached_schema};
use boss_work_db::{CiRemediationInsertInput, MergeFreshnessResult, MergeFreshnessUpdate, PendingMergeCheck, WorkDb};
use tokio::sync::Notify;

use super::*;

const PR: &str = "https://github.com/spinyfin/mono/pull/1";
const ELEVEN_HOURS: i64 = 11 * 3600;

/// The PR as GitHub would show it, and everything the gate asked of the engine.
#[derive(bon::Builder)]
#[builder(on(String, into))]
#[derive(Default)]
struct FakeEngine {
    head: Mutex<String>,
    /// How old each head's base is, and how far behind it is.
    base: Mutex<(i64, i64)>,
    outcome: Mutex<Option<UpdateOutcome>>,
    updates: Mutex<Vec<String>>,
    reconciles: Mutex<usize>,
    not_ready: AtomicBool,
    lookup_fails: AtomicBool,
    disabled: AtomicBool,
    checks_pending: AtomicBool,
    updates_repair_heads: AtomicBool,
    /// Times the gate asked for the whole PR.
    full_reads: AtomicUsize,
    /// When set, the rebase waits here until released.
    stall: Mutex<Option<Arc<Notify>>>,
}

impl FakeEngine {
    fn set_head(&self, head: &str) {
        *self.head.lock().unwrap() = head.to_owned();
    }
}

#[async_trait]
impl QueueHost for FakeEngine {
    async fn is_queueable(&self, _candidate: &PendingMergeCheck, head: &PrHead) -> bool {
        self.full_reads.fetch_add(1, Ordering::SeqCst);
        !self.not_ready.load(Ordering::SeqCst) && head.head_sha == *self.head.lock().unwrap()
    }

    async fn head_awaiting_checks(&self, _candidate: &PendingMergeCheck) -> Option<String> {
        self.checks_pending
            .load(Ordering::SeqCst)
            .then(|| self.head.lock().unwrap().clone())
    }

    async fn update(&self, _candidate: &PendingMergeCheck, head_sha: &str) -> UpdateOutcome {
        self.updates.lock().unwrap().push(head_sha.to_owned());
        let stall = self.stall.lock().unwrap().clone();
        if let Some(stall) = stall {
            stall.notified().await;
        }
        let outcome = self.outcome.lock().unwrap().clone().unwrap_or(UpdateOutcome::Pushed {
            new_head_sha: Some("new-head".into()),
        });
        if matches!(outcome, UpdateOutcome::Pushed { .. }) {
            self.set_head("new-head");
        }
        outcome
    }

    async fn card_changed(&self, _candidate: &PendingMergeCheck) {}

    async fn reconcile(&self, _pr_url: &str) {
        *self.reconciles.lock().unwrap() += 1;
    }
}

#[async_trait]
impl BaseAgeLookup for FakeEngine {
    async fn head(&self, _pr_url: &str) -> Result<PrHead> {
        Ok(PrHead {
            head_sha: self.head.lock().unwrap().clone(),
            base_branch: "main".into(),
        })
    }

    async fn base_age(&self, _pr_url: &str, _base_branch: &str, head_sha: &str) -> Result<BaseAge> {
        if self.lookup_fails.load(Ordering::SeqCst) {
            return Err(anyhow!("GitHub is unavailable"));
        }
        let (age_secs, behind_by) = *self.base.lock().unwrap();
        Ok(BaseAge {
            base_sha: format!("base-of-{head_sha}"),
            base_committed_at: boss_engine_utils::epoch_time::now_epoch_secs() - age_secs,
            behind_by,
        })
    }
}

impl FreshnessPolicy for FakeEngine {
    fn enabled(&self) -> bool {
        !self.disabled.load(Ordering::SeqCst)
    }

    fn max_base_age_secs(&self) -> i64 {
        6 * 3600
    }

    fn keeps_accepted_repair_heads(&self) -> bool {
        !self.updates_repair_heads.load(Ordering::SeqCst)
    }
}

struct Fixture {
    db: Arc<WorkDb>,
    engine: Arc<FakeEngine>,
    gate: FreshnessGate,
    product_id: String,
    candidate: PendingMergeCheck,
}

impl Fixture {
    /// A PR in review whose checks passed on a base of `age_secs`, with `main`
    /// three commits ahead, and a person's standing request to merge it.
    fn new(age_secs: i64) -> Self {
        let db = Arc::new(open_with_cached_schema(PathBuf::from(":memory:")).unwrap());
        let product_id = create_test_product_named(&db, "mono").id;
        let work_item_id = create_test_chore_manual(&db, product_id.clone(), "merge me").id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'old-head' WHERE id = ?1",
                [work_item_id.as_str(), PR],
            )
            .unwrap();
        db.record_waiting_merge_intent(&work_item_id, PR, "old-head").unwrap();
        let engine = Arc::new(FakeEngine::default());
        engine.set_head("old-head");
        *engine.base.lock().unwrap() = (age_secs, 3);
        let gate = FreshnessGate::builder()
            .work_db(db.clone())
            .host(engine.clone())
            .lookup(engine.clone())
            .policy(engine.clone())
            .build();
        let candidate = PendingMergeCheck {
            work_item_id,
            product_id: product_id.clone(),
            pr_url: PR.into(),
        };
        Self {
            db,
            engine,
            gate,
            product_id,
            candidate,
        }
    }

    async fn hold(&self, head: &str) -> bool {
        self.gate.hold_before_submit(&self.candidate, head).await
    }

    fn intent(&self) -> MergeIntent {
        self.db
            .active_merge_intent(&self.candidate.work_item_id, PR)
            .unwrap()
            .expect("a standing request")
    }

    fn record(&self) -> Option<MergeFreshnessUpdate> {
        self.db.merge_freshness_update(&self.intent().id).unwrap()
    }

    fn card(&self) -> String {
        self.intent().detail.unwrap_or_default()
    }

    /// Wait for the spawned rebase to begin.
    async fn updates_started(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.engine.updates.lock().unwrap().len() < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the update starts");
        assert_eq!(self.engine.updates.lock().unwrap().len(), count);
    }

    /// Wait for the update of an earlier, superseded request to report back.
    async fn update_finished(&self, intent_id: &str) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let record = self.db.merge_freshness_update(intent_id).unwrap();
                if record.is_some_and(|record| record.result != MergeFreshnessResult::Updating) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the update finishes");
    }

    /// Wait for the spawned rebase to report back.
    async fn finished(&self) -> MergeFreshnessUpdate {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(record) = self.record()
                    && record.result != MergeFreshnessResult::Updating
                    && *self.engine.reconciles.lock().unwrap() > 0
                {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the update finishes")
    }
}

#[tokio::test]
async fn a_fresh_base_is_queued_at_once() {
    let f = Fixture::new(3600);
    assert_eq!(f.gate.defers(&f.candidate.work_item_id, PR).await, None);
    assert!(!f.hold("old-head").await);
    assert!(f.record().is_none());
    assert!(f.engine.updates.lock().unwrap().is_empty());
    // A fresh base costs the two cheap reads only.
    assert_eq!(f.engine.full_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_old_base_with_an_unmoved_main_is_queued_at_once() {
    let f = Fixture::new(ELEVEN_HOURS);
    f.engine.base.lock().unwrap().1 = 0;
    assert!(!f.hold("old-head").await);
    assert!(f.engine.updates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_old_base_is_updated_and_then_queued() {
    let f = Fixture::new(ELEVEN_HOURS);
    let stall = Arc::new(Notify::new());
    *f.engine.stall.lock().unwrap() = Some(stall.clone());
    assert_eq!(
        f.gate.defers(&f.candidate.work_item_id, PR).await.as_deref(),
        Some("old-head")
    );
    assert!(f.record().is_none(), "asking on a click writes nothing");

    assert!(f.hold("old-head").await);
    assert_eq!(
        f.card(),
        "Updating to the latest main before queueing (base was 11 hours old)"
    );
    assert!(f.hold("old-head").await, "held while the rebase runs");

    stall.notify_one();
    let record = f.finished().await;
    assert_eq!(record.result, MergeFreshnessResult::Updated);
    assert_eq!(record.old_base_sha, "base-of-old-head");
    assert_eq!(record.new_head_sha.as_deref(), Some("new-head"));
    assert_eq!(record.new_base_sha.as_deref(), Some("base-of-new-head"));
    assert_eq!(
        f.card(),
        "Updated to the latest main before queueing (base was 11 hours old); waiting for checks"
    );
    assert!(f.hold("old-head").await, "a probe older than the push is not submitted");
    assert!(!f.hold("new-head").await, "the updated head goes to the queue");
    assert_eq!(f.engine.updates.lock().unwrap().len(), 1);
}

/// Record `head` as a merge-queue repair that was accepted and requeued.
fn accept_queue_repair(fixture: &Fixture, head: &str) {
    let attempt = fixture
        .db
        .insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&fixture.product_id)
                .work_item_id(&fixture.candidate.work_item_id)
                .pr_url(PR)
                .pr_number(1)
                .head_branch("fix")
                .head_sha_at_trigger("failed-head")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("merge_queue_rebounce")
                .build(),
        )
        .unwrap()
        .unwrap();
    fixture
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET status = 'abandoned', failure_reason = 'verified_requeue', \
             head_sha_after = ?2 WHERE id = ?1",
            [attempt.id.as_str(), head],
        )
        .unwrap();
}

#[tokio::test]
async fn an_accepted_queue_repair_is_queued_however_old_its_base() {
    let fixture = Fixture::new(ELEVEN_HOURS);
    accept_queue_repair(&fixture, "old-head");

    assert!(!fixture.hold("old-head").await);
    assert!(fixture.record().is_none(), "no update and so no further CI round");
}

#[tokio::test]
async fn a_head_pushed_after_the_accepted_repair_is_still_updated() {
    let fixture = Fixture::new(ELEVEN_HOURS);
    accept_queue_repair(&fixture, "some-earlier-head");

    assert!(fixture.hold("old-head").await);
}

#[tokio::test]
async fn the_switch_off_updates_an_accepted_repair_head_too() {
    let fixture = Fixture::new(ELEVEN_HOURS);
    accept_queue_repair(&fixture, "old-head");
    fixture.engine.updates_repair_heads.store(true, Ordering::SeqCst);

    assert!(fixture.hold("old-head").await);
}

#[tokio::test]
async fn main_moving_again_does_not_update_twice() {
    let f = Fixture::new(ELEVEN_HOURS);
    assert!(f.hold("old-head").await);
    f.finished().await;
    *f.engine.base.lock().unwrap() = (ELEVEN_HOURS * 4, 40);
    assert!(!f.hold("new-head").await);
    assert!(!f.hold("head-after-a-ci-fix").await);
    assert_eq!(f.engine.updates.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_new_request_may_update_again() {
    let f = Fixture::new(ELEVEN_HOURS);
    assert!(f.hold("old-head").await);
    f.finished().await;
    f.db.record_waiting_merge_intent(&f.candidate.work_item_id, PR, "new-head")
        .unwrap();
    assert!(f.hold("new-head").await);
    f.finished().await;
    assert_eq!(f.engine.updates.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_request_made_during_an_update_waits_for_it() {
    let f = Fixture::new(ELEVEN_HOURS);
    let stall = Arc::new(Notify::new());
    *f.engine.stall.lock().unwrap() = Some(stall.clone());
    assert!(f.hold("old-head").await);
    let first = f.intent().id;
    f.db.record_waiting_merge_intent(&f.candidate.work_item_id, PR, "old-head")
        .unwrap();
    assert!(f.hold("old-head").await);
    assert_eq!(f.card(), "Updating to the latest base before queueing");
    assert_eq!(
        f.gate.defers(&f.candidate.work_item_id, PR).await.as_deref(),
        Some("old-head")
    );
    f.updates_started(1).await;
    assert_ne!(f.intent().id, first);
    stall.notify_one();
    f.update_finished(&first).await;
    // The new head is the engine's own work, so the newer request carries on
    // to it instead of pausing as changed from outside.
    let request = f.intent();
    assert_eq!(request.approved_head_sha.as_deref(), Some("old-head"));
    assert!(f.db.merge_intent_repaired_head(&request, "new-head").unwrap());
    assert!(!f.db.merge_intent_repaired_head(&request, "someone-elses-head").unwrap());
}

#[tokio::test]
async fn a_click_with_pending_checks_waits_whatever_the_age_of_its_base() {
    let f = Fixture::new(3600);
    f.engine.checks_pending.store(true, Ordering::SeqCst);
    assert_eq!(
        f.gate.defers(&f.candidate.work_item_id, PR).await.as_deref(),
        Some("old-head")
    );
}

#[tokio::test]
async fn a_signoff_halt_is_recorded_with_the_pushed_head() {
    let f = Fixture::new(ELEVEN_HOURS);
    *f.engine.outcome.lock().unwrap() = Some(UpdateOutcome::HaltedForSignoff {
        new_head_sha: Some("new-head".into()),
    });
    assert!(f.hold("old-head").await);
    let record = f.finished().await;
    assert_eq!(record.result, MergeFreshnessResult::HaltedForSignoff);
    assert_eq!(record.new_head_sha.as_deref(), Some("new-head"));
    assert!(record.new_base_sha.is_some());
}

#[tokio::test]
async fn a_conflict_leaves_the_request_to_the_repair_path() {
    let f = Fixture::new(ELEVEN_HOURS);
    *f.engine.outcome.lock().unwrap() = Some(UpdateOutcome::Conflicted);
    assert!(f.hold("old-head").await);
    assert_eq!(f.finished().await.result, MergeFreshnessResult::Conflict);
    // Still standing, and no longer merely waiting for checks: the automatic
    // repair continuation owns it, so it is not paused for the changed head.
    assert_eq!(f.intent().status, "active");
    assert_eq!(f.intent().reason, None);
    assert!(!f.hold("resolved-head").await);
}

#[tokio::test]
async fn a_rebase_that_cannot_run_queues_the_head_as_it_is() {
    let f = Fixture::new(ELEVEN_HOURS);
    *f.engine.outcome.lock().unwrap() = Some(UpdateOutcome::NotUpdated("no workspace".into()));
    assert!(f.hold("old-head").await);
    assert_eq!(f.finished().await.result, MergeFreshnessResult::Failed);
    assert!(!f.hold("old-head").await);
    assert_eq!(f.engine.updates.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_restart_during_an_update_does_not_strand_the_request() {
    let f = Fixture::new(ELEVEN_HOURS);
    *f.engine.stall.lock().unwrap() = Some(Arc::new(Notify::new()));
    assert!(f.hold("old-head").await);
    assert_eq!(f.db.reconcile_stale_merge_freshness_updates().unwrap(), 1);
    assert_eq!(f.record().unwrap().result, MergeFreshnessResult::Interrupted);
    assert!(!f.hold("old-head").await);
}

#[tokio::test]
async fn switched_off_it_changes_nothing() {
    let f = Fixture::new(ELEVEN_HOURS);
    f.engine.disabled.store(true, Ordering::SeqCst);
    assert_eq!(f.gate.defers(&f.candidate.work_item_id, PR).await, None);
    assert!(!f.hold("old-head").await);
    assert!(f.record().is_none());
}

#[tokio::test]
async fn an_urgent_item_skips_the_update() {
    let f = Fixture::new(ELEVEN_HOURS);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET priority = 'critical' WHERE id = ?1",
            [f.candidate.work_item_id.as_str()],
        )
        .unwrap();
    assert!(!f.hold("old-head").await);
    assert!(f.record().is_none());
}

#[tokio::test]
async fn a_product_on_another_merge_queue_is_left_alone() {
    let f = Fixture::new(ELEVEN_HOURS);
    f.db.set_product_merge_mechanism(&f.product_id, Some("trunk_queue"))
        .unwrap();
    assert!(!f.hold("old-head").await);
    assert!(f.record().is_none());
}

#[tokio::test]
async fn a_head_that_is_not_ready_or_cannot_be_dated_is_left_alone() {
    let f = Fixture::new(ELEVEN_HOURS);
    f.engine.not_ready.store(true, Ordering::SeqCst);
    assert!(!f.hold("old-head").await);
    f.engine.not_ready.store(false, Ordering::SeqCst);
    f.engine.lookup_fails.store(true, Ordering::SeqCst);
    assert!(!f.hold("old-head").await);
    assert!(f.record().is_none());
}

#[tokio::test]
async fn a_merge_the_engine_started_is_not_held() {
    let f = Fixture::new(ELEVEN_HOURS);
    f.db.connect()
        .unwrap()
        .execute("UPDATE merge_intents SET origin = 'automatic'", [])
        .unwrap();
    assert!(!f.hold("old-head").await);
    assert!(f.record().is_none());
}
