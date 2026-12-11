//! A findings revision pushes a new head and the PR is reviewed again, on a PR
//! the merge poller is not probing in full (a product other than the selected
//! one, say), so the only live observation of the new head is the one the
//! verdict apply makes. The card must follow the new head's verdict: a clean
//! re-review leaves AI Review and reaches Ready once CI is known for that
//! head, and new findings show as the new head's findings with a new revision.

use boss_protocol::{ReviewSection, Task, TaskStatus, WorkItem};

use super::review_verdict_apply_tests::{stage_clean_verdict_with_key, stage_findings_verdict};
use super::*;
use crate::test_support::{apply_review_verdict, create_test_product, open_db};
use crate::work::{FakePrStateChecker, PrOpenState};
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus};

const HEAD_A: &str = "head-a";
const HEAD_B: &str = "head-b";

fn card(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a task, got {other:?}"),
    }
}

fn stored_head_and_ci(db: &WorkDb, id: &str) -> (Option<String>, Option<String>) {
    raw(db)
        .query_row(
            "SELECT pr_head_sha, ci_required_state FROM tasks WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// Every reviewer and supervisor run of `root_id` has stopped, as they have by
/// the time a verdict is on the card.
fn finish_review_runs(db: &WorkDb, root_id: &str) {
    raw(db)
        .execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE work_item_id = ?1 AND kind = 'pr_review' AND status != 'completed'",
            [root_id],
        )
        .unwrap();
}

fn checker_at(head: &str) -> FakePrStateChecker {
    FakePrStateChecker::always(PrOpenState::Open).with_head_sha(head)
}

/// An in-review PR the poller last observed at [`HEAD_A`] with green CI, whose
/// review of that head reported findings. Returns `(root_id, revision_id)`.
fn findings_at_head_a(db: &WorkDb) -> (String, String) {
    let product = create_test_product(db);
    let root = create_test_chore_manual(db, product.id, "PR owner").id;
    bind_open_pr(db, &root);
    raw(db)
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            params![root, HEAD_A],
        )
        .unwrap();
    let (_, proposal) = stage_findings_verdict(db, &root, HEAD_A);
    let revision = apply_review_verdict(db, &proposal, &checker_at(HEAD_A))
        .unwrap()
        .expect("findings on an open PR mint a revision");
    finish_review_runs(db, &root);
    let before = card(db, &root);
    assert_eq!(before.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    (root, revision)
}

/// The findings revision's run pushed [`HEAD_B`] and ended; it is held
/// `active` until a review of that push lands. The poller never saw the push,
/// so the owner's stored head is still [`HEAD_A`].
fn revision_pushes_head_b(db: &WorkDb, revision: &str) {
    let run = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.to_owned())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = raw(db);
    conn.execute(
        "UPDATE work_executions SET status = 'abandoned' WHERE work_item_id = ?1 AND id != ?2",
        params![revision, run.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&run.id],
    )
    .unwrap();
    db.set_revision_stop_contributed_head(&run.id, HEAD_B).unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
        params![revision, PR_URL],
    )
    .unwrap();
}

#[tokio::test]
async fn clean_rereview_of_the_revision_head_leaves_ai_review_and_reaches_ready() {
    let (_dir, db) = open_db();
    let (root, revision) = findings_at_head_a(&db);
    revision_pushes_head_b(&db, &revision);
    assert_eq!(stored_head_and_ci(&db, &root).0.as_deref(), Some(HEAD_A));

    let (_, proposal) = stage_clean_verdict_with_key(&db, &root, HEAD_B, "verdict-2");
    apply_review_verdict(&db, &proposal, &checker_at(HEAD_B)).unwrap();
    finish_review_runs(&db, &root);

    // The apply confirmed HEAD_B is the live head, so the owner now records it.
    // CI was only ever reported for HEAD_A, so it is unknown for HEAD_B.
    assert_eq!(stored_head_and_ci(&db, &root), (Some(HEAD_B.to_owned()), None));
    assert_eq!(card(&db, &revision).status, TaskStatus::InReview);
    let after = card(&db, &root);
    // Clean, waiting only on CI: not AI Review, and not the previous findings.
    assert_eq!(after.ai_review_state.as_deref(), Some("reviewed_clean_pending"));
    let badge = after.ai_review_badge.as_ref().expect("a reviewed card carries a badge");
    assert!(badge.findings_markdown.is_none(), "{badge:?}");
    assert!(badge.tooltip.contains(HEAD_B), "{badge:?}");
    assert_eq!(after.review_section, Some(ReviewSection::Pending));

    // Keep a different product active and drive the actual tier selection and full probe.
    let active_product = crate::test_support::create_test_product_named(&db, "Other");
    let state = crate::merge_poller::PassState::default();
    state.set_active_products(Some(std::collections::HashSet::from([active_product.id])));
    let probe = crate::merge_poller::tests::StubProbe::new();
    probe.set_with_base_head(
        PR_URL,
        crate::merge_poller::PrLifecycleState::Open(crate::merge_poller::OpenPrStatus {
            ci: crate::merge_poller::OpenPrCiStatus::InFlight,
            ..crate::merge_poller::OpenPrStatus::clean()
        }),
        "base",
        HEAD_B,
    );
    crate::merge_poller::run_one_pass_tracked(
        &db,
        probe.as_ref(),
        &crate::merge_poller::test_support::RecordingPublisher::default(),
        crate::merge_poller::SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        std::time::Duration::MAX,
    )
    .await;
    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_B.to_owned()), Some("in_progress".to_owned()))
    );
    let pending = card(&db, &root);
    assert_eq!(pending.ai_review_state.as_deref(), Some("reviewed_clean_pending"));
    assert_eq!(pending.review_section, Some(ReviewSection::Pending));
    assert!(!pending.ready_for_review);
    assert!(
        db.list_reviewed_heads_awaiting_ci()
            .unwrap()
            .iter()
            .any(|row| row.work_item_id == root)
    );
    assert_eq!(probe.call_count(PR_URL), 1);

    // Reuse the pass state: the in-progress head must still receive a full CI probe.
    probe.set_with_base_head(
        PR_URL,
        crate::merge_poller::PrLifecycleState::Open(crate::merge_poller::OpenPrStatus::clean()),
        "base",
        HEAD_B,
    );
    crate::merge_poller::run_one_pass_tracked(
        &db,
        probe.as_ref(),
        &crate::merge_poller::test_support::RecordingPublisher::default(),
        crate::merge_poller::SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        std::time::Duration::MAX,
    )
    .await;
    assert_eq!(probe.call_count(PR_URL), 2);
    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_B.to_owned()), Some("success".to_owned()))
    );
    let ready = card(&db, &root);
    assert_eq!(ready.ai_review_state.as_deref(), Some("reviewed_all_clear"));
    assert_eq!(ready.review_section, Some(ReviewSection::Ready));
    assert!(ready.ready_for_review);
}

#[test]
fn rereview_of_the_revision_head_with_new_findings_shows_them_with_a_new_revision() {
    let (_dir, db) = open_db();
    let (root, first_revision) = findings_at_head_a(&db);
    revision_pushes_head_b(&db, &first_revision);

    let (_, proposal) = stage_findings_verdict(&db, &root, HEAD_B);
    let second_revision = apply_review_verdict(&db, &proposal, &checker_at(HEAD_B))
        .unwrap()
        .expect("findings on the new head mint a revision");
    finish_review_runs(&db, &root);
    assert_ne!(second_revision, first_revision);

    assert_eq!(stored_head_and_ci(&db, &root).0.as_deref(), Some(HEAD_B));
    let after = card(&db, &root);
    assert_eq!(after.ai_review_state.as_deref(), Some("reviewed_with_findings"));
    assert_eq!(
        after.ai_review_findings_revision_id.as_deref(),
        Some(second_revision.as_str())
    );
    let badge = after.ai_review_badge.as_ref().expect("a reviewed card carries a badge");
    assert!(badge.tooltip.contains(HEAD_B), "{badge:?}");
    assert!(!badge.tooltip.contains(HEAD_A), "{badge:?}");
    assert!(badge.findings_markdown.is_some(), "{badge:?}");
}

#[test]
fn verdict_apply_does_not_replace_a_head_the_poller_recorded_since() {
    let (_dir, db) = open_db();
    let (root, revision) = findings_at_head_a(&db);
    revision_pushes_head_b(&db, &revision);
    let (_, proposal) = stage_clean_verdict_with_key(&db, &root, HEAD_B, "verdict-2");
    let inputs = db.review_verdict_comparison(&proposal).unwrap();
    let observation = crate::work::ReviewVerdictObservation {
        head_observation_generation: db.pr_head_observation_generation(&root).unwrap(),
        inputs,
        freshness: Some(crate::work::PreMergeTargetFreshness::Current),
        deletions: Some(Vec::new()),
        severity_gate_bar: Default::default(),
    };
    db.test_apply_observed_review_verdict_proposal_before_commit(&proposal, &checker_at(HEAD_B), observation, || {
        // The force-push restores a previously reviewed SHA after the live check.
        db.set_pr_status_observation(&root, "mergeable", None, Some(HEAD_A), "2026-12-03T18:00:00Z")
            .unwrap();
        raw(&db)
            .execute("UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1", [&root])
            .unwrap();
    })
    .unwrap();

    assert_eq!(
        stored_head_and_ci(&db, &root),
        (Some(HEAD_A.to_owned()), Some("success".to_owned()))
    );
}
