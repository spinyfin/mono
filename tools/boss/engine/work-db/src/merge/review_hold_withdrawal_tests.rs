use super::*;
use crate::trunk_merge_intents::{TRUNK_INTENT_AWAITING_RESUBMIT, TrunkMergeIntentInsertInput};
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, CreateRevisionInput,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
};

const PR: &str = "https://github.com/example/repo/pull/42";

/// A chore in review on [`PR`] with a standing merge request that has been
/// submitted to Trunk.
struct Fixture {
    db: WorkDb,
    task: String,
    request: String,
    submission: String,
}

fn submitted_to_trunk() -> Fixture {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Review hold");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let request = db.record_merge_intent(&task.id, PR, Some("head-1")).unwrap().id;
    let submission = db
        .insert_trunk_merge_intent(
            TrunkMergeIntentInsertInput::builder()
                .work_item_id(&task.id)
                .pr_url(PR)
                .repo("example/repo")
                .pr_number(42)
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .unwrap()
        .id;
    Fixture {
        db,
        task: task.id,
        request,
        submission,
    }
}

impl Fixture {
    fn revision_input(&self, created_via: &str) -> CreateRevisionInput {
        CreateRevisionInput::builder()
            .parent_task_id(&self.task)
            .description("Change it")
            .created_via(created_via)
            .build()
    }

    fn revision(&self, created_via: &str) {
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        self.db
            .create_revision(self.revision_input(created_via), &checker)
            .unwrap();
    }

    /// The automatic review asks for a fix, holding the merge request.
    fn review_finding(&self, name: &str) {
        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let input = self.revision_input(&format!("{CREATED_VIA_PR_REVIEW_PREFIX}{name}"));
        self.db.create_review_finding_revision(input, &checker, true).unwrap();
    }

    fn request_row(&self) -> (String, Option<String>) {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT status, reason FROM merge_intents WHERE id = ?1",
                [&self.request],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn submission_state(&self) -> Option<String> {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT last_trunk_state FROM trunk_merge_intents WHERE id = ?1",
                [&self.submission],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn record(&self, state: &str) {
        self.db
            .record_trunk_merge_intent_state(&self.submission, state)
            .unwrap();
    }
}

#[test]
fn a_review_finding_hold_owes_a_trunk_cancel_and_keeps_the_request() {
    let f = submitted_to_trunk();

    f.review_finding("finding-1");

    assert_eq!(
        f.request_row(),
        (
            "active".to_owned(),
            Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX.to_owned())
        )
    );
    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_FOR_REVIEW));
}

#[test]
fn a_finding_during_delta_review_also_withdraws_the_submission() {
    let f = submitted_to_trunk();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET reason = ?2 WHERE id = ?1",
            params![f.request, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW],
        )
        .unwrap();

    f.review_finding("finding-1");

    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_FOR_REVIEW));
}

#[test]
fn automatic_ci_and_conflict_fixes_leave_the_submission_in_place() {
    for prefix in [CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX] {
        let f = submitted_to_trunk();
        f.revision(&format!("{prefix}attempt-1"));
        assert_eq!(f.submission_state(), None, "{prefix}");
    }
}

#[test]
fn switched_off_a_hold_leaves_the_submission_alone() {
    let f = submitted_to_trunk();
    f.db.set_review_fix_hold_withdraws_trunk_submission(false).unwrap();

    f.review_finding("finding-1");

    assert_eq!(
        f.request_row().1.as_deref(),
        Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
    );
    assert_eq!(f.submission_state(), None);
}

#[test]
fn a_request_ended_during_the_hold_is_withdrawn_for_good() {
    for held_state in [TRUNK_INTENT_HELD_FOR_REVIEW, TRUNK_INTENT_HELD_CANCELLED] {
        let f = submitted_to_trunk();
        f.review_finding("finding-1");
        f.record(held_state);

        f.revision("cli");

        assert_ne!(f.request_row().0, "active", "{held_state}");
        assert_eq!(
            f.submission_state().as_deref(),
            Some(TRUNK_INTENT_WITHDRAW),
            "{held_state}"
        );
        assert!(
            !f.db
                .mark_active_trunk_intent_awaiting_resubmit(&f.task, &[TRUNK_INTENT_HELD_CANCELLED])
                .unwrap(),
            "{held_state}"
        );
    }
}

#[test]
fn other_writers_cannot_undo_a_hold() {
    let f = submitted_to_trunk();
    f.review_finding("finding-1");

    // A poll or resubmit that was already in flight when the hold began.
    f.record("pending");
    assert!(
        f.db.record_trunk_merge_intent_resubmit(&f.submission)
            .unwrap()
            .is_none()
    );
    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_FOR_REVIEW));

    f.record(TRUNK_INTENT_HELD_CANCELLED);
    f.record("pending");
    f.record(TRUNK_INTENT_HELD_FOR_REVIEW);
    assert!(
        f.db.record_trunk_merge_intent_resubmit(&f.submission)
            .unwrap()
            .is_none()
    );
    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_CANCELLED));
}

#[test]
fn a_second_finding_does_not_ask_for_a_second_cancel() {
    let f = submitted_to_trunk();
    f.review_finding("finding-1");
    f.record(TRUNK_INTENT_HELD_CANCELLED);

    f.review_finding("finding-2");

    assert_eq!(f.request_row().0, "active");

    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_CANCELLED));
}

#[test]
fn a_confirmed_cancel_can_be_parked_for_resubmission() {
    let f = submitted_to_trunk();
    f.review_finding("finding-1");
    f.record(TRUNK_INTENT_HELD_CANCELLED);

    assert!(
        f.db.mark_active_trunk_intent_awaiting_resubmit(&f.task, &[TRUNK_INTENT_HELD_CANCELLED])
            .unwrap()
    );
    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_AWAITING_RESUBMIT));
}

#[test]
fn a_late_submission_owes_the_cancel_again_only_while_held() {
    let f = submitted_to_trunk();
    assert!(!f.db.reowe_trunk_merge_intent_hold_cancel(&f.submission).unwrap());
    assert_eq!(f.submission_state(), None);

    f.review_finding("finding-1");
    f.record(TRUNK_INTENT_HELD_CANCELLED);

    assert!(f.db.reowe_trunk_merge_intent_hold_cancel(&f.submission).unwrap());
    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_FOR_REVIEW));
}

#[test]
fn only_an_unconfirmed_cancel_can_be_forgotten() {
    let f = submitted_to_trunk();
    f.review_finding("finding-1");
    assert!(f.db.forget_trunk_merge_intent_hold(&f.submission).unwrap());
    assert_eq!(f.submission_state(), None);

    f.record(TRUNK_INTENT_HELD_FOR_REVIEW);
    f.record(TRUNK_INTENT_HELD_CANCELLED);
    assert!(!f.db.forget_trunk_merge_intent_hold(&f.submission).unwrap());
    assert_eq!(f.submission_state().as_deref(), Some(TRUNK_INTENT_HELD_CANCELLED));
}
