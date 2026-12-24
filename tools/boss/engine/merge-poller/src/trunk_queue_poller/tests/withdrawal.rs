//! A merge request that ends while its PR is submitted to Trunk is cancelled
//! there, whenever it ends relative to the pass and whatever became of the
//! card.

use boss_protocol::{CREATED_VIA_PR_REVIEW_PREFIX, CreateRevisionInput};
use boss_work_db::WorkDbTestCreators;

use super::*;
use crate::trunk_merge::{TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_WITHDRAW};
use crate::work::{FakePrStateChecker, PrOpenState};
use crate::{OpenPrStatus, PrReviewState};

const PR_NUMBER: i64 = 978;

/// A submitted card with a standing merge request behind the submission.
pub(super) fn seed_request(db: &WorkDb, name: &str) -> String {
    let (_, task_id) = seed_intent(db, name, PR_NUMBER);
    db.record_merge_intent(&task_id, &pr_url(PR_NUMBER), Some("head-1"))
        .unwrap();
    task_id
}

/// End the request the way a person does: by asking for another change.
fn revise(db: &WorkDb, task_id: &str) {
    db.create_revision(
        CreateRevisionInput::builder()
            .parent_task_id(task_id)
            .description("Change it")
            .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}finding-1"))
            .build(),
        &FakePrStateChecker::always(PrOpenState::Open),
    )
    .unwrap();
}

fn set_status(db: &WorkDb, task_id: &str, status: &str) {
    db.update_work_item(
        task_id,
        WorkItemPatch {
            status: Some(status.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
}

fn soft_delete(db: &WorkDb, task_id: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET deleted_at = '1' WHERE id = ?1",
            rusqlite::params![task_id],
        )
        .unwrap();
}

pub(super) fn intent_row(db: &WorkDb, task_id: &str) -> (String, Option<String>) {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT status, last_trunk_state FROM trunk_merge_intents WHERE work_item_id = ?1",
            rusqlite::params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

pub(super) fn queue_with_entry() -> StubTrunkApi {
    StubTrunkApi::with_queue(vec![Ok(queue_of(
        TrunkQueueState::Running,
        vec![entry_of(PR_NUMBER as u64, TrunkPrState::Pending)],
    ))])
}

pub(super) fn github_reads(state: PrLifecycleState) -> Arc<StubEvictionEvidence> {
    let snapshot = PrLifecycleProbe::builder()
        .url(pr_url(PR_NUMBER))
        .state(state)
        .base_ref_oid("base-sha")
        .head_ref_oid("head-sha")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    Arc::new(StubEvictionEvidence {
        answers: StubEvictionEvidenceAnswers {
            pr_snapshot: Mutex::new(Some(snapshot)),
            ..StubEvictionEvidenceAnswers::default()
        },
        ..StubEvictionEvidence::default()
    })
}

pub(super) async fn pass(
    probe: &mut TrunkQueueProbe,
    db: &WorkDb,
    api: &StubTrunkApi,
    at: Instant,
) -> TrunkSweepOutcome {
    probe
        .run_pass(
            &TrunkSweepContext {
                contract_fetcher: &crate::queue_ci_contract::tests::FakeFetcher(None),
                work_db: db,
                publisher: &RecordingPublisher::default(),
                api,
            },
            at,
        )
        .await
}

pub(super) fn later(now: Instant) -> Instant {
    now + BACKOFF_CAP
}

#[tokio::test]
async fn a_request_ended_while_get_queue_is_suspended_is_cancelled_on_the_next_pass() {
    let (_tmp, db) = crate::test_support::open_db();
    let db = Arc::new(db);
    let task_id = seed_request(&db, "mid-get-queue");
    let api = queue_with_entry();
    let (edit_db, edit_task) = (Arc::clone(&db), task_id.clone());
    *api.during_get_queue.lock().unwrap() = Some(Box::new(move || revise(&edit_db, &edit_task)));
    let mut probe = probe();
    let now = Instant::now();

    pass(&mut probe, &db, &api, now).await;
    assert_eq!(intent_row(&db, &task_id).1.as_deref(), Some(TRUNK_INTENT_WITHDRAW));
    assert_eq!(stored_queue_state(&db, &task_id).0, None);

    pass(&mut probe, &db, &api, later(now)).await;
    assert_eq!(api.cancel_call_count(), 1);
    assert_eq!(intent_row(&db, &task_id).0, "cancelled");
}

#[tokio::test]
async fn an_ended_request_is_not_resubmitted_from_a_stale_snapshot() {
    let (_tmp, db) = crate::test_support::open_db();
    let db = Arc::new(db);
    let task_id = seed_request(&db, "stale-resubmit");
    let intent = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_AWAITING_RESUBMIT)
        .unwrap();
    let api = StubTrunkApi::default();
    let (edit_db, edit_task) = (Arc::clone(&db), task_id.clone());
    *api.during_get_queue.lock().unwrap() = Some(Box::new(move || revise(&edit_db, &edit_task)));

    pass(&mut probe(), &db, &api, Instant::now()).await;

    assert_eq!(api.submit_call_count(), 0);
    assert_eq!(intent_row(&db, &task_id).1.as_deref(), Some(TRUNK_INTENT_WITHDRAW));
}

#[tokio::test]
async fn a_request_ended_while_a_resubmit_is_in_flight_is_still_cancelled() {
    let (_tmp, db) = crate::test_support::open_db();
    let db = Arc::new(db);
    let task_id = seed_request(&db, "mid-resubmit");
    let intent = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_AWAITING_RESUBMIT)
        .unwrap();
    let api = StubTrunkApi::default();
    let (edit_db, edit_task) = (Arc::clone(&db), task_id.clone());
    *api.during_submit.lock().unwrap() = Some(Box::new(move || revise(&edit_db, &edit_task)));
    let mut probe = probe();
    let now = Instant::now();

    pass(&mut probe, &db, &api, now).await;
    assert_eq!(api.submit_call_count(), 1);
    assert_eq!(intent_row(&db, &task_id).1.as_deref(), Some(TRUNK_INTENT_WITHDRAW));
    assert_eq!(stored_queue_state(&db, &task_id).0, None);

    pass(&mut probe, &db, &api, later(now)).await;
    assert_eq!(api.cancel_call_count(), 1);
}

#[tokio::test]
async fn a_revision_cancels_the_submission_once() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "revised");
    revise(&db, &task_id);
    let api = queue_with_entry();
    let mut probe = probe();
    let now = Instant::now();

    pass(&mut probe, &db, &api, now).await;
    pass(&mut probe, &db, &api, later(now)).await;

    assert_eq!(api.cancel_call_count(), 1);
    assert_eq!(intent_row(&db, &task_id).0, "cancelled");
}

#[tokio::test]
async fn a_soft_deleted_card_owing_a_withdrawal_is_cancelled() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "deleted");
    soft_delete(&db, &task_id);
    let api = queue_with_entry();

    pass(&mut probe(), &db, &api, Instant::now()).await;

    assert_eq!(api.cancel_call_count(), 1);
    assert_eq!(intent_row(&db, &task_id).0, "cancelled");
}

#[tokio::test]
async fn switched_off_an_archived_withdrawing_card_is_retired_without_a_cancel() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "switched-off");
    db.set_merge_request_end_withdraws_submission(false).unwrap();
    let intent = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_WITHDRAW)
        .unwrap();
    set_status(&db, &task_id, "archived");
    let api = queue_with_entry();

    let outcome = pass(&mut probe(), &db, &api, Instant::now()).await;

    assert_eq!(api.cancel_call_count(), 0);
    assert_eq!(outcome.intents_retired, 1);
    assert!(db.get_active_trunk_merge_intent(&task_id).unwrap().is_none());
}

#[tokio::test]
async fn a_card_marked_done_by_hand_has_its_submission_cancelled() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "dragged-to-done");
    set_status(&db, &task_id, "done");
    let api = queue_with_entry();
    let evidence = github_reads(PrLifecycleState::Open(OpenPrStatus::clean()));

    pass(&mut probe_with(evidence), &db, &api, Instant::now()).await;

    assert_eq!(api.cancel_call_count(), 1);
    assert_eq!(intent_row(&db, &task_id).0, "cancelled");
    assert!(db.get_merge_evidence(&task_id).unwrap().is_none());
}

#[tokio::test]
async fn a_merge_that_beat_the_cancel_is_recorded_for_a_finished_or_archived_card() {
    for status in ["done", "archived"] {
        let (_tmp, db) = crate::test_support::open_db();
        let task_id = seed_request(&db, status);
        set_status(&db, &task_id, status);
        let api = StubTrunkApi::default();
        api.set_cancel_replies(vec![Err(StubError::NotFound)]);

        pass(
            &mut probe_with(github_reads(PrLifecycleState::Merged)),
            &db,
            &api,
            Instant::now(),
        )
        .await;

        assert_eq!(intent_row(&db, &task_id).0, "merged", "{status}");
        assert!(db.get_merge_evidence(&task_id).unwrap().is_some(), "{status}");
    }
}

#[tokio::test]
async fn an_unreadable_pr_keeps_the_withdrawal_open_until_it_can_be_read() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "unreadable");
    set_status(&db, &task_id, "archived");

    pass(&mut probe(), &db, &StubTrunkApi::default(), Instant::now()).await;

    assert_eq!(intent_row(&db, &task_id).0, "active");
}

#[tokio::test]
async fn a_queue_failure_is_reported_on_a_waiting_card_rather_than_a_deleted_one() {
    let (_tmp, db) = crate::test_support::open_db();
    let deleted = seed_request(&db, "older-deleted");
    soft_delete(&db, &deleted);
    let (_, waiting) = seed_intent(&db, "newer-waiting", PR_NUMBER + 1);
    let api = StubTrunkApi::with_queue(vec![Err(StubError::Auth)]);

    pass(&mut probe(), &db, &api, Instant::now()).await;

    assert!(attention_kinds(&db, &deleted).is_empty());
    let filed = db.list_attention_items_for_work_item(&waiting).unwrap();
    assert_eq!(filed.len(), 1);
    assert!(filed[0].body_markdown.contains("1 merge(s) are waiting"));
    assert!(filed[0].body_markdown.contains("1 ended merge request(s)"));
}
