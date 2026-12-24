//! A review fix holding a merge request takes its PR out of Trunk's queue, and
//! the release puts it back once.

use boss_protocol::{CREATED_VIA_PR_REVIEW_PREFIX, CreateRevisionInput};
use boss_work_db::WorkDbTestCreators;

use super::withdrawal::{github_reads, intent_row, later, pass, queue_with_entry, seed_request};
use super::*;
use crate::OpenPrStatus;
use crate::trunk_merge::{TRUNK_INTENT_HELD_CANCELLED, TRUNK_INTENT_HELD_FOR_REVIEW, TRUNK_INTENT_WITHDRAW};
use crate::work::{FakePrStateChecker, PrOpenState};

const PR_NUMBER: i64 = 978;

fn revision_input(task_id: &str, created_via: &str) -> CreateRevisionInput {
    CreateRevisionInput::builder()
        .parent_task_id(task_id)
        .description("Change it")
        .created_via(created_via)
        .build()
}

/// The automatic review asks for a fix, holding the merge request.
fn hold(db: &WorkDb, task_id: &str) {
    db.create_review_finding_revision(
        revision_input(task_id, &format!("{CREATED_VIA_PR_REVIEW_PREFIX}finding-1")),
        &FakePrStateChecker::always(PrOpenState::Open),
        true,
    )
    .unwrap();
}

/// What the settle step does once the gates pass and the request still stands.
fn release(db: &WorkDb, task_id: &str) -> bool {
    db.mark_active_trunk_intent_awaiting_resubmit(task_id, &[TRUNK_INTENT_HELD_CANCELLED])
        .unwrap()
}

fn request_is_active(db: &WorkDb, task_id: &str) -> bool {
    db.active_merge_intent(task_id, &pr_url(PR_NUMBER)).unwrap().is_some()
}

fn submission_state(db: &WorkDb, task_id: &str) -> Option<String> {
    intent_row(db, task_id).1
}

#[tokio::test]
async fn a_hold_cancels_the_submission_once_and_keeps_the_request() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "held");
    hold(&db, &task_id);
    let api = queue_with_entry();
    let mut probe = probe();
    let now = Instant::now();

    pass(&mut probe, &db, &api, now).await;
    pass(&mut probe, &db, &api, later(now)).await;

    assert_eq!(api.cancel_call_count(), 1);
    assert_eq!(api.submit_call_count(), 0);
    assert_eq!(intent_row(&db, &task_id).0, "active");
    assert_eq!(
        submission_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_HELD_CANCELLED)
    );
    assert!(request_is_active(&db, &task_id));
    assert_eq!(stored_queue_state(&db, &task_id).0, None);
}

#[tokio::test]
async fn a_failed_cancel_is_retried() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "flaky-cancel");
    hold(&db, &task_id);
    let api = queue_with_entry();
    api.set_cancel_replies(vec![Err(StubError::Unavailable), Ok(())]);
    let mut probe = probe();
    let now = Instant::now();

    pass(&mut probe, &db, &api, now).await;
    assert_eq!(
        submission_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_HELD_FOR_REVIEW)
    );

    pass(&mut probe, &db, &api, later(now)).await;
    assert_eq!(api.cancel_call_count(), 2);
    assert_eq!(
        submission_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_HELD_CANCELLED)
    );
}

/// The cancel is sent before a submit that was in flight reaches Trunk, and
/// answers only after that submit returned.
#[tokio::test]
async fn a_late_cancel_reply_does_not_overwrite_a_cancel_owed_again() {
    let (_tmp, db) = crate::test_support::open_db();
    let db = std::sync::Arc::new(db);
    let task_id = seed_request(&db, "late-cancel-reply");
    hold(&db, &task_id);
    let intent_id = db.get_active_trunk_merge_intent(&task_id).unwrap().unwrap().id;
    let api = StubTrunkApi::default();
    api.set_cancel_replies(vec![Err(StubError::NotFound), Ok(())]);
    let submit_db = std::sync::Arc::clone(&db);
    *api.during_cancel.lock().unwrap() = Some(Box::new(move || {
        assert!(submit_db.reowe_trunk_merge_intent_hold_cancel(&intent_id).unwrap());
    }));
    let mut probe = probe();
    let now = Instant::now();

    pass(&mut probe, &db, &api, now).await;
    assert_eq!(
        submission_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_HELD_FOR_REVIEW)
    );

    pass(&mut probe, &db, &api, later(now)).await;
    assert_eq!(api.cancel_call_count(), 2);
    assert_eq!(
        submission_state(&db, &task_id).as_deref(),
        Some(TRUNK_INTENT_HELD_CANCELLED)
    );
}

#[tokio::test]
async fn a_released_hold_submits_again_exactly_once() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "released");
    hold(&db, &task_id);
    let api = StubTrunkApi::default();
    let mut probe = probe();
    let now = Instant::now();
    pass(&mut probe, &db, &api, now).await;

    assert!(release(&db, &task_id));
    pass(&mut probe, &db, &api, later(now)).await;
    assert!(!release(&db, &task_id));
    pass(&mut probe, &db, &api, later(later(now))).await;

    assert_eq!(api.submit_call_count(), 1);
    assert_eq!(api.cancel_call_count(), 1);
}

#[tokio::test]
async fn a_request_ended_during_the_hold_is_not_resubmitted() {
    for cancel_first in [false, true] {
        let (_tmp, db) = crate::test_support::open_db();
        let task_id = seed_request(&db, "ended-while-held");
        hold(&db, &task_id);
        let api = StubTrunkApi::default();
        let mut probe = probe();
        let now = Instant::now();
        if cancel_first {
            pass(&mut probe, &db, &api, now).await;
        }

        db.create_revision(
            revision_input(&task_id, "cli"),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
        assert_eq!(submission_state(&db, &task_id).as_deref(), Some(TRUNK_INTENT_WITHDRAW));
        assert!(!release(&db, &task_id));
        pass(&mut probe, &db, &api, later(now)).await;

        assert_eq!(api.submit_call_count(), 0, "cancel_first={cancel_first}");
        assert_eq!(intent_row(&db, &task_id).0, "cancelled", "cancel_first={cancel_first}");
    }
}

#[tokio::test]
async fn a_merge_that_beat_the_hold_cancel_is_recorded() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "merged-while-held");
    hold(&db, &task_id);
    db.mark_chore_pr_merged(&task_id, &pr_url(PR_NUMBER)).unwrap();
    let api = StubTrunkApi::default();
    api.set_cancel_replies(vec![Err(StubError::NotFound)]);

    pass(
        &mut probe_with(github_reads(PrLifecycleState::Merged)),
        &db,
        &api,
        Instant::now(),
    )
    .await;

    assert_eq!(api.cancel_call_count(), 1);
    assert_eq!(api.submit_call_count(), 0);
    assert_eq!(intent_row(&db, &task_id).0, "merged");
}

/// The merge poller records the merge after the cancel was confirmed. The
/// hold path does not read GitHub for a card still in review.
#[tokio::test]
async fn a_merge_recorded_after_the_hold_cancel_retires_the_submission_as_merged() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "merged-after-cancel");
    hold(&db, &task_id);
    let api = StubTrunkApi::default();
    api.set_cancel_replies(vec![Err(StubError::NotFound)]);
    let mut probe = probe();
    let now = Instant::now();
    pass(&mut probe, &db, &api, now).await;

    db.mark_chore_pr_merged(&task_id, &pr_url(PR_NUMBER)).unwrap();
    pass(&mut probe, &db, &api, later(now)).await;

    assert_eq!(api.submit_call_count(), 0);
    assert_eq!(intent_row(&db, &task_id).0, "merged");
}

#[tokio::test]
async fn switching_the_flag_off_before_the_cancel_drops_the_hold() {
    let (_tmp, db) = crate::test_support::open_db();
    let task_id = seed_request(&db, "switched-off");
    hold(&db, &task_id);
    db.set_review_fix_hold_withdraws_trunk_submission(false).unwrap();
    let api = queue_with_entry();

    pass(
        &mut probe_with(github_reads(PrLifecycleState::Open(OpenPrStatus::clean()))),
        &db,
        &api,
        Instant::now(),
    )
    .await;

    assert_eq!(api.cancel_call_count(), 0);
    assert_eq!(submission_state(&db, &task_id), None);
}
