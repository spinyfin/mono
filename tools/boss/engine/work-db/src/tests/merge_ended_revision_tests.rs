use crate::merge_blocking::{ActiveRevisionSummary, MergeBlockingSignals, resolve};
use crate::test_support::{create_test_chore_manual, create_test_product_named};
use crate::{FakePrStateChecker, PrOpenState, WorkDb};
use boss_protocol::{
    CreateRevisionInput, MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_MERGE_PAUSED,
    MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_INVALIDATED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_NEXT_ACTOR_BOSS, MERGE_NEXT_ACTOR_HUMAN, MergeIntent, Task,
    TaskKind, TaskStatus, WorkItemPatch,
};
use std::path::PathBuf;

fn test_db() -> WorkDb {
    WorkDb::open(PathBuf::from(":memory:")).unwrap()
}

fn card() -> Task {
    let mut t = Task::builder()
        .id("t1")
        .product_id("prod_1")
        .kind(TaskKind::Chore)
        .name("n")
        .description("")
        .status(TaskStatus::InReview)
        .created_at("")
        .updated_at("")
        .pr_url("https://github.com/example/repo/pull/4361")
        .build();
    t.pr_mergeable_state = Some("mergeable".to_owned());
    t
}

fn ended(status: &str, reason: Option<&str>, detail: Option<&str>) -> MergeIntent {
    MergeIntent::builder()
        .id("mi1")
        .work_item_id("t1")
        .pr_url("https://github.com/example/repo/pull/4361")
        .status(status)
        .maybe_reason(reason)
        .maybe_detail(detail)
        .requested_at("1")
        .build()
}

const REVIEW_ENDED: &str = "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.";

#[test]
fn ended_merge_plus_running_review_revision_is_paused_not_red() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    t.has_in_progress_revision = true;
    t.ai_review_state = Some("reviewed_with_findings".to_owned());
    let signals = MergeBlockingSignals {
        active_revision: Some(ActiveRevisionSummary {
            title: "PR #4361 review: 2 finding(s)".to_owned(),
            status: "running".to_owned(),
        }),
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).expect("paused");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_BOSS));
    assert!(
        state
            .next_step
            .as_deref()
            .unwrap()
            .contains("PR #4361 review: 2 finding(s)")
    );
    assert!(!state.blocks_review_progress());
}

#[test]
fn needs_review_plus_in_flight_revision_from_engine_signal_is_paused() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_NEEDS_REVIEW,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    t.has_in_progress_revision = false;
    let signals = MergeBlockingSignals {
        active_revision: Some(ActiveRevisionSummary {
            title: "Rebase onto main".to_owned(),
            status: "running".to_owned(),
        }),
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).expect("paused");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_BOSS));
    assert!(state.next_step.as_deref().unwrap().contains("Rebase onto main"));
}

#[test]
fn ended_merge_without_running_revision_stays_actionable() {
    let mut t = card();
    t.merge_intent = Some(ended(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(REVIEW_ENDED),
    ));
    let state = resolve(&t, None).expect("blocked");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(state.next_actor.as_deref(), Some(MERGE_NEXT_ACTOR_HUMAN));
    assert!(state.next_step.as_deref().unwrap().starts_with("Your action:"));
}

#[test]
fn work_tree_names_running_review_revision_and_keeps_conflict_case() {
    let db = test_db();
    let product = create_test_product_named(&db, "Ended-revision-card");
    let chore = create_test_chore_manual(&db, product.id.clone(), "Fix board");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some("https://github.com/example/repo/pull/4361".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    db.record_merge_intent(&chore.id, "https://github.com/example/repo/pull/4361", Some("head"))
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore.id)
                .name("PR #4361 review: 2 finding(s)")
                .description("Address review findings")
                .created_via(format!("{}prp_1", boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision.id])
        .unwrap();

    let card = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    assert_eq!(
        card.merge_intent.as_ref().map(|i| i.status.as_str()),
        Some(MERGE_INTENT_INVALIDATED)
    );
    let blocking = card.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert!(
        blocking
            .next_step
            .as_deref()
            .unwrap()
            .contains("PR #4361 review: 2 finding(s)")
    );
    let popover = card.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.tone, "progress");
    assert!(popover.detail.contains("PR #4361 review: 2 finding(s)"));
    assert!(!popover.detail.contains("Your action"));

    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
    let idle = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    assert_eq!(
        idle.merge_blocking_state.as_ref().unwrap().kind,
        MERGE_BLOCKING_KIND_MERGE_BLOCKED
    );
    assert_eq!(idle.merge_popover_status.as_ref().unwrap().tone, "attention");

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'conflicting', merge_queue_state = 'resolving_conflicts' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();
    let conflict = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    assert_eq!(
        conflict.merge_blocking_state.as_ref().unwrap().kind,
        MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
    );
    assert_eq!(
        conflict.merge_popover_status.as_ref().unwrap().summary,
        "Merge: resolving conflicts"
    );
}
