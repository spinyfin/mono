use super::*;
use crate::TrunkMergeIntentInsertInput;
use crate::WorkDb;
use crate::WorkDbTestCreators;
use crate::test_support::{create_test_chore_manual, create_test_product_named};
use boss_protocol::{
    CreateExecutionInput, ExecutionKind, ExecutionStatus, MERGE_BLOCKING_KIND_CONFLICT,
    MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI,
    MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_INVALIDATED,
    MERGE_INTENT_LAPSED, MERGE_INTENT_REASON_ATTEMPT_ENDED, ReviewSection, TaskStatus, WorkItemPatch,
};
use std::path::PathBuf;

fn test_db() -> WorkDb {
    crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
}

fn get_chore(db: &WorkDb, product_id: &str, chore_id: &str) -> Task {
    db.get_work_tree(product_id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore_id)
        .unwrap()
}

const PR: &str = "https://github.com/brianduff/flunge/pull/2143";

fn set_pr_fields(db: &WorkDb, id: &str, ci_state: &str, mergeable_state: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET ci_required_state = ?2, pr_mergeable_state = ?3 WHERE id = ?1",
        rusqlite::params![id, ci_state, mergeable_state],
    )
    .unwrap();
}

fn seed_review_chore(db: &WorkDb, name: &str) -> (String, String) {
    let product = create_test_product_named(db, &format!("Prod-{name}"));
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    set_pr_fields(db, &chore.id, "success", "mergeable");
    mark_head_reviewed_clean(db, &chore.id);
    (product.id, chore.id)
}

fn mark_head_reviewed_clean(db: &WorkDb, work_item_id: &str) {
    mark_head_reviewed_clean_at(db, work_item_id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
}

fn mark_head_reviewed_clean_at(db: &WorkDb, work_item_id: &str, head: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            rusqlite::params![work_item_id, head],
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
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
        work_item_id,
        &crate::ReviewVerdictInput {
            head_sha: Some(head.to_owned()),
            findings_count: 0,
            revision_warranted: false,
            gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
}

fn trunk_input(work_item_id: &str) -> TrunkMergeIntentInsertInput {
    TrunkMergeIntentInsertInput::builder()
        .work_item_id(work_item_id)
        .pr_url(PR)
        .pr_number(2143)
        .repo("brianduff/flunge")
        .target_branch("main")
        .build()
}

#[test]
fn trunk_superseded_by_conflict_surfaces_on_card_and_blocks_ready_section() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "trunk-conflict");
    let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
        .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).unwrap();
    let blocking = card
        .merge_blocking_state
        .as_ref()
        .expect("Trunk conflict rejection must surface on the card");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT);
    assert_eq!(blocking.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert!(!card.ready_for_review, "rejected PR must not be ready_for_review");
    assert_eq!(card.review_section, Some(ReviewSection::Pending));

    // The kill switch restores the hand-back.
    db.set_merge_conflict_engine_owned(false).unwrap();
    let handed_back = get_chore(&db, &product_id, &chore_id);
    let blocking = handed_back.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT);
    assert_eq!(blocking.badge_label, "Queue rejected: conflict");
    assert!(!blocking.status_line.contains("boss:"));
    assert_eq!(handed_back.review_section, Some(ReviewSection::Blocked));
    db.set_merge_conflict_engine_owned(true).unwrap();

    // Clearing when resubmitted and back in queue clears the badge.
    db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap();
    let tree_after = db.get_work_tree(&product_id).unwrap();
    let card_after = tree_after.chores.iter().find(|c| c.id == chore_id).unwrap();
    assert_eq!(card_after.merge_blocking_state, None);
}

#[test]
fn trunk_failed_eviction_surfaces_queue_rejected_ci_and_clears_on_merge() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "trunk-ci");
    let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, "queue_rejected_ci");
    assert_eq!(blocking.badge_label, "Queue rejected: CI");

    // Merging clears the blocking state.
    db.update_work_item(
        &chore_id,
        WorkItemPatch {
            status: Some("done".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    let done_card = get_chore(&db, &product_id, &chore_id);
    assert_eq!(done_card.status, TaskStatus::Done);
    assert_eq!(done_card.merge_blocking_state, None);
}

#[test]
fn trunk_submit_failed_base_mismatch_and_exhausted_surface_queue_rejected() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "trunk-other");
    let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();

    db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUBMIT_FAILED)
        .unwrap();
    let item = get_chore(&db, &product_id, &chore_id);
    assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");
    assert_eq!(
        item.merge_blocking_state.as_ref().unwrap().badge_label,
        "Queue rejected"
    );

    db.retire_trunk_merge_intent(&intent.id, "base_branch_mismatch")
        .unwrap();
    let item = get_chore(&db, &product_id, &chore_id);
    assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");

    let intent2 = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
    db.retire_trunk_merge_intent(&intent2.id, "exhausted").unwrap();
    let item = get_chore(&db, &product_id, &chore_id);
    assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");
}

#[test]
fn github_conflict_and_active_resolution_precedence() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-conflict");
    set_pr_fields(&db, &chore_id, "success", "conflicting");
    load_signals(&db.connect().unwrap(), &[(&chore_id, PR)]).unwrap();

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, "conflict");
    assert_eq!(blocking.badge_label, "Conflict");

    // When a conflict resolution attempt is running, show Resolving conflict instead.
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at)
         VALUES ('crz_1', ?1, ?2, ?3, 2143, 'feat', 'main', 'running', '100')",
        rusqlite::params![chore_id, product_id, PR],
    )
    .unwrap();
    drop(conn);

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, "resolving_conflict");
    assert_eq!(blocking.badge_label, "Resolving conflict");
    assert_eq!(
        blocking.next_step.as_deref(),
        Some("Boss is resolving the conflict automatically.")
    );
    let popover = item.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.summary, "Merge: resolving conflicts");
    assert!(!popover.detail.contains("Your action"));
    let boss_protocol::WorkItem::Chore(single) = db.get_work_item(&chore_id).unwrap() else {
        panic!("expected a chore");
    };
    assert_eq!(single.merge_popover_status, item.merge_popover_status);
}

#[test]
fn conflict_eviction_tracks_automatic_revision_through_retry_and_failure() {
    use crate::board_caches::BoardCaches;
    use crate::board_projection::CachedProjection;
    use crate::{ConflictResolutionInsertInput, FakePrStateChecker, PrOpenState};
    use boss_metrics::population_timing::PopulationTrace;
    use boss_protocol::CreateRevisionInput;

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "conflict-revision-transition");
    db.record_merge_intent(&chore_id, PR, Some("old-head")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE work_item_id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(
        &chore_id,
        PR,
        "merge_conflict",
        crate::now_string().parse::<i64>().unwrap() - 10,
        Some("old-head"),
    )
    .unwrap();
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: PR.to_owned(),
            pr_number: 2143,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base".to_owned()),
            head_sha_before: Some("old-head".to_owned()),
        })
        .unwrap()
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore_id)
                .description("Repair the branch")
                .created_via(format!("merge-conflict:{}", attempt.id))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
        .unwrap();

    let mut model: Option<CachedProjection> = None;
    for (attempt_status, revision_status, expected) in [
        ("pending", "todo", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        ("running", "active", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        ("running", "in_review", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        ("succeeded", "in_review", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        ("succeeded", "done", MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        ("failed", "blocked", MERGE_BLOCKING_KIND_CONFLICT),
        ("abandoned", "blocked", MERGE_BLOCKING_KIND_CONFLICT),
    ] {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE conflict_resolutions SET status = ?2, finished_at = strftime('%s','now'), head_sha_after = 'new-head' WHERE id = ?1",
            rusqlite::params![attempt.id, attempt_status],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            rusqlite::params![revision.id, revision_status],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET pr_head_sha = 'new-head' WHERE id = ?1", [&chore_id])
            .unwrap();
        drop(conn);

        let (incremental, _) = db
            .refresh_board_projection(
                &product_id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                100,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&incremental).unwrap(),
            serde_json::to_value(db.get_work_tree_at(&product_id, 100).unwrap()).unwrap(),
            "{attempt_status}/{revision_status}: incremental board must match full rebuild"
        );
        let card = incremental.chores.iter().find(|c| c.id == chore_id).unwrap();
        let state = card.merge_blocking_state.as_ref().unwrap();
        assert_eq!(state.kind, expected, "{attempt_status}/{revision_status}");
        let resolving = expected == MERGE_BLOCKING_KIND_RESOLVING_CONFLICT;
        assert_eq!(
            state.next_actor.as_deref(),
            Some(if resolving { NEXT_ACTOR_BOSS } else { NEXT_ACTOR_HUMAN })
        );
        if resolving {
            assert!(state.tooltip.contains("automatically"));
            assert!(state.next_step.as_deref().unwrap().contains("retry the merge"));
        }
    }
}

#[test]
fn replacement_conflict_revision_owns_eviction_without_blocking_parent() {
    use crate::{FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "replacement-conflict");
    db.record_merge_intent(&chore_id, PR, Some("head")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE work_item_id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(
        &chore_id,
        PR,
        "merge_conflict",
        crate::now_string().parse::<i64>().unwrap() - 10,
        None,
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions
         (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at, finished_at)
         VALUES ('crz_stopped', ?1, ?2, ?3, 2143, 'feat', 'main', 'failed', '100', strftime('%s','now'))",
            rusqlite::params![chore_id, product_id, PR],
        )
        .unwrap();
    assert_eq!(
        get_chore(&db, &product_id, &chore_id)
            .merge_blocking_state
            .unwrap()
            .kind,
        MERGE_BLOCKING_KIND_CONFLICT
    );
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore_id)
                .description("Retry branch repair")
                .created_via("merge-conflict:crz_stopped")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    for status in ["todo", "active", "completed", "in_review", "done", "blocked"] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2, autostart = 1 WHERE id = ?1",
                rusqlite::params![revision.id, if status == "completed" { "active" } else { status }],
            )
            .unwrap();
        if status == "active" {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        }
        if status == "completed" {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET pr_head_sha = 'head' WHERE id = ?1", [&chore_id])
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'completed', pr_head_after = 'head',
                 finished_at = strftime('%s','now') WHERE work_item_id = ?1",
                    [&revision.id],
                )
                .unwrap();
        }
        let card = get_chore(&db, &product_id, &chore_id);
        assert_eq!(card.blocked_reason, None);
        assert_eq!(
            card.merge_blocking_state.unwrap().kind,
            if status == "blocked" {
                MERGE_BLOCKING_KIND_CONFLICT
            } else {
                MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
            },
            "{status}"
        );
    }
}

#[test]
fn failed_repairs_own_revision_requires_execution_after_failure() {
    use crate::{FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "failed-own-revision");
    db.record_merge_intent(&chore_id, PR, Some("head")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = '50' WHERE work_item_id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "merge_conflict", 90, Some("head"))
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore_id)
                .description("Repair branch conflicts")
                .created_via("merge-conflict:crz_failed_own")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET created_at = '199', status = 'completed',
             pr_head_after = 'head', finished_at = '210' WHERE work_item_id = ?1",
            [&revision.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head', merge_queue_state = NULL WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions
         (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch,
          revision_task_id, status, created_at, finished_at, failure_reason)
         VALUES ('crz_failed_own', ?1, ?2, ?3, 2143, 'feat', 'main', ?4,
                 'failed', '100', '200', 'repair_failed')",
            rusqlite::params![chore_id, product_id, PR, revision.id],
        )
        .unwrap();
    for revision_status in ["todo", "active", "in_review", "done"] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2, autostart = 1 WHERE id = ?1",
                rusqlite::params![revision.id, revision_status],
            )
            .unwrap();
        for execution_status in ["running", "completed"] {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = ?2, pr_head_after = 'head',
                 finished_at = '210' WHERE id = ?1",
                    rusqlite::params![execution.id, execution_status],
                )
                .unwrap();
            for attempt_status in ["failed", "abandoned"] {
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE conflict_resolutions SET status = ?1,
                     failure_reason = 'pr_mergeable_attempt_stale' WHERE id = 'crz_failed_own'",
                        [attempt_status],
                    )
                    .unwrap();
                for created_at in ["199", "200", "201"] {
                    db.connect()
                        .unwrap()
                        .execute(
                            "UPDATE work_executions SET created_at = ?2 WHERE id = ?1",
                            rusqlite::params![execution.id, created_at],
                        )
                        .unwrap();
                    let state = get_chore(&db, &product_id, &chore_id).merge_blocking_state.unwrap();
                    let restarted = created_at == "201";
                    assert_eq!(
                        state.kind,
                        if attempt_status == "failed" && !restarted {
                            MERGE_BLOCKING_KIND_CONFLICT
                        } else {
                            MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
                        },
                        "{attempt_status}/{revision_status}/{execution_status}/{created_at}"
                    );
                    if attempt_status == "failed" && !restarted {
                        assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
                    }
                }
            }
        }
    }
}

#[test]
fn successful_conflict_repair_requires_current_head_and_standing_request() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "repaired-conflict");
    db.note_merge_intent_left_queue_at_head(
        &chore_id,
        PR,
        "merge_conflict",
        crate::now_string().parse::<i64>().unwrap() - 10,
        None,
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch,
              status, head_sha_after, created_at, finished_at)
             VALUES ('crz_repaired', ?1, ?2, ?3, 2143, 'feat', 'main', 'succeeded', 'repaired-head', strftime('%s','now'), strftime('%s','now'))",
            rusqlite::params![chore_id, product_id, PR],
        )
        .unwrap();
    let kind = || {
        get_chore(&db, &product_id, &chore_id)
            .merge_blocking_state
            .map(|s| s.kind)
    };
    let rejected = Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT.to_owned());
    assert_eq!(kind(), rejected, "no request means no automatic merge retry");

    db.record_merge_intent(&chore_id, PR, Some("repaired-head")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE work_item_id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(
        &chore_id,
        PR,
        "merge_conflict",
        crate::now_string().parse::<i64>().unwrap() - 10,
        None,
    )
    .unwrap();
    assert_eq!(
        kind(),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned()),
        "a repair of a different head did not settle this conflict, so the engine still owes one"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'repaired-head' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    assert_eq!(kind(), Some(MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned()));
    db.connect()
        .unwrap()
        .execute(
            "UPDATE conflict_resolutions SET finished_at = NULL WHERE id = 'crz_repaired'",
            [],
        )
        .unwrap();
    assert_eq!(
        kind(),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned()),
        "a repair without a finish timestamp cannot settle the dequeue"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE conflict_resolutions SET finished_at = strftime('%s','now') WHERE id = 'crz_repaired'",
            [],
        )
        .unwrap();

    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO ci_remediations
         (id, product_id, work_item_id, pr_url, pr_number, head_branch, head_sha_at_trigger,
          head_sha_after, attempt_kind, consumes_budget, failed_checks, status, created_at, finished_at)
         VALUES ('ci_after_conflict', ?1, ?2, ?3, 2143, 'feat', 'repaired-head',
                 'ci-head', 'fix', 1, '[]', 'succeeded', strftime('%s','now'), strftime('%s','now'))",
            rusqlite::params![product_id, chore_id, PR],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'ci-head' WHERE id = ?1", [&chore_id])
        .unwrap();
    assert_eq!(
        kind(),
        Some(MERGE_BLOCKING_KIND_MERGE_PAUSED.to_owned()),
        "a later automatic CI fix continues the conflict repair's head chain"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'unrelated-head' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    assert_eq!(
        kind(),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned()),
        "an unrelated push does not continue the repair"
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'repaired-head' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let intent = db.active_merge_intent(&chore_id, PR).unwrap().unwrap();
    db.record_merge_intent_rearm(&intent.id, "repaired-head").unwrap();
    assert_eq!(kind(), None, "automatic resubmission clears the resolving state");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET merge_queue_state = NULL WHERE id = ?1", [&chore_id])
        .unwrap();
    db.note_merge_intent_left_queue_at_head(
        &chore_id,
        PR,
        "merge_conflict",
        crate::now_string().parse::<i64>().unwrap() + 10,
        Some("repaired-head"),
    )
    .unwrap();
    assert_eq!(
        kind(),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT.to_owned()),
        "an older repair cannot settle a later eviction of the same head"
    );
}

#[test]
fn github_merge_queue_ci_eviction_and_ended_intent_surface() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-mq");
    let intent = db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "failed_checks", i64::MAX / 2, None)
        .unwrap();

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, "queue_rejected_ci");
    assert_eq!(blocking.badge_label, "Queue rejected: CI");
    assert!(!item.ready_for_review);
    assert_eq!(item.review_section, None);
    assert_eq!(
        item.merge_queue_state.as_deref(),
        Some(crate::merge_intent_board::REQUESTED)
    );

    mark_head_reviewed_clean_at(&db, &chore_id, "bbbbbbb");
    db.end_merge_intent(
        &intent.id,
        &crate::MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_CI_FIX_DECLINED,
            detail: Some("Review the change, then merge again.".to_owned()),
            decided_head_sha: Some("bbbbbbb".to_owned()),
        },
    )
    .unwrap();
    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(blocking.badge_label, "Merge blocked");
    assert_eq!(blocking.status_line, "Review the change, then merge again.");
    assert!(
        item.ready_for_review,
        "owner review does not change the CI readiness fact"
    );
    assert_eq!(item.review_section, Some(ReviewSection::Ready));
    assert_eq!(
        item.review_blocked_reason.as_deref(),
        Some("Review the change, then merge again.")
    );

    // Once the PR advances to a later commit (`a73b10d5` != `bbbbbbb`), the
    // review-before-merging block raised for `bbbbbbb` must not survive to
    // gate the new head or mask a fresh conflict on it.
    db.update_task_pr_poll_state(
        &chore_id,
        crate::PrPollStateInput {
            caller: "merge_blocking_head_move_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("a73b10d5"),
            ..Default::default()
        },
    )
    .unwrap();
    let moved_clean = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        moved_clean.merge_blocking_state, None,
        "head-scoped needs_review block from bbbbbbb must clear once head moves to a73b10d5"
    );

    db.update_task_pr_poll_state(
        &chore_id,
        crate::PrPollStateInput {
            caller: "merge_blocking_head_move_conflict_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "conflicting",
            pr_head_sha: Some("a73b10d5"),
            ..Default::default()
        },
    )
    .unwrap();
    let moved_conflict = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        moved_conflict.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some("conflict"),
        "conflicting new head must surface conflict rather than stale merge_blocked"
    );
}

#[test]
fn legacy_needs_review_no_decision_is_head_scoped_and_clears_on_head_move() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-mq-legacy-no-decision");
    let intent = db.record_merge_intent(&chore_id, PR, Some("e0049071")).unwrap();
    db.end_merge_intent(
        &intent.id,
        &crate::MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review before merging: The AFTER patch dropped tests.".to_owned()),
            decided_head_sha: Some("72498e1e".to_owned()),
        },
    )
    .unwrap();

    // On the decided head, the legacy row still projects merge_blocked.
    db.update_task_pr_poll_state(
        &chore_id,
        crate::PrPollStateInput {
            caller: "legacy_no_decision_same_head",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("72498e1e"),
            ..Default::default()
        },
    )
    .unwrap();
    let same_head = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        same_head.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
        "legacy needs_review/no_decision row must still block on its decided head"
    );

    // Once the PR moves to a newer head, the legacy row must clear even before
    // any later AI review covers the new head.
    db.update_task_pr_poll_state(
        &chore_id,
        crate::PrPollStateInput {
            caller: "legacy_no_decision_moved_head",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("a73b10d5"),
            ..Default::default()
        },
    )
    .unwrap();
    let moved_head = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        moved_head.merge_blocking_state, None,
        "legacy needs_review/no_decision row from 72498e1e must clear once head moves to a73b10d5"
    );
}

#[test]
fn legacy_needs_review_with_null_decided_head_scopes_by_approved_head() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-mq-legacy");
    let intent = db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
    db.end_merge_intent(
        &intent.id,
        &crate::MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review the change, then merge again.".to_owned()),
            decided_head_sha: None,
        },
    )
    .unwrap();
    // Ensure decided_head_sha is NULL (legacy engine row).
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET decided_head_sha = NULL WHERE id = ?1",
            [&intent.id],
        )
        .unwrap();

    db.update_task_pr_poll_state(
        &chore_id,
        crate::PrPollStateInput {
            caller: "legacy_same_head",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("aaaaaaa"),
            ..Default::default()
        },
    )
    .unwrap();
    let same_head = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        same_head.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
        "legacy NULL decided_head_sha row must still block on approved_head_sha"
    );

    db.update_task_pr_poll_state(
        &chore_id,
        crate::PrPollStateInput {
            caller: "legacy_moved_head",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("ccccccc"),
            ..Default::default()
        },
    )
    .unwrap();
    let moved_head = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        moved_head.merge_blocking_state, None,
        "legacy NULL decided_head_sha row must clear once PR head moves past approved_head_sha"
    );
}

fn base_task() -> Task {
    let mut t = Task::builder()
        .id("t1")
        .product_id("prod_1")
        .kind(TaskKind::Chore)
        .name("n")
        .description("")
        .status(TaskStatus::InReview)
        .created_at("")
        .updated_at("")
        .pr_url(PR)
        .build();
    t.pr_mergeable_state = Some("mergeable".to_owned());
    t
}

fn ended_intent(status: &str, reason: Option<&str>, detail: Option<&str>) -> MergeIntent {
    MergeIntent::builder()
        .id("mi1")
        .work_item_id("t1")
        .pr_url(PR)
        .status(status)
        .maybe_reason(reason)
        .maybe_detail(detail)
        .requested_at("1")
        .build()
}

fn kind_of(task: &Task, signals: MergeBlockingSignals) -> Option<String> {
    resolve(task, Some(&signals)).map(|s| s.kind)
}

#[test]
fn repaired_conflict_names_gates_that_need_human_action() {
    for (ci, review, revision, blocked, actor, gate) in [
        (
            "fail",
            "reviewed_all_clear",
            false,
            false,
            NEXT_ACTOR_HUMAN,
            "checks failed",
        ),
        (
            "success",
            "reviewed_with_findings",
            false,
            false,
            NEXT_ACTOR_HUMAN,
            "findings",
        ),
        (
            "success",
            "not_reviewed",
            false,
            false,
            NEXT_ACTOR_HUMAN,
            "review needed",
        ),
        (
            "fail",
            "reviewed_with_findings",
            true,
            false,
            NEXT_ACTOR_BOSS,
            "repair review",
        ),
        (
            "fail",
            "reviewed_all_clear",
            true,
            true,
            NEXT_ACTOR_HUMAN,
            "checks failed",
        ),
        (
            "in_progress",
            "reviewed_all_clear",
            false,
            false,
            NEXT_ACTOR_BOSS,
            "required checks",
        ),
        (
            "success",
            "review_queued",
            false,
            false,
            NEXT_ACTOR_BOSS,
            "repair review",
        ),
        ("fail", "review_queued", false, false, NEXT_ACTOR_HUMAN, "checks failed"),
    ] {
        let mut task = base_task();
        task.ci_required_state = Some(ci.into());
        task.ai_review_state = Some(review.into());
        task.has_in_progress_revision = revision;
        task.in_revision_blocked_only = blocked;
        task.merge_intent = Some(
            MergeIntent::builder()
                .id("active")
                .work_item_id("t1")
                .pr_url(PR)
                .status("active")
                .approved_head_sha("original")
                .requested_at("1")
                .build(),
        );
        let signals = MergeBlockingSignals {
            has_github_conflict_eviction: true,
            has_finished_conflict_resolution: true,
            pr_head_sha: Some("repaired".into()),
            ..Default::default()
        };
        let state = resolve(&task, Some(&signals)).unwrap();
        assert_eq!(
            state.next_actor.as_deref(),
            Some(actor),
            "{ci}/{review}/{revision}/{blocked}"
        );
        assert!(state.status_line.contains(gate), "{}", state.status_line);
    }
}

#[test]
fn resolve_maps_each_rule_and_precedence_pair() {
    struct Case {
        name: &'static str,
        task: Task,
        signals: MergeBlockingSignals,
        expect: Option<&'static str>,
    }
    let trunk = |status: &str, last: Option<&str>| MergeBlockingSignals {
        trunk_intent: Some(TrunkIntentSummary {
            status: status.to_owned(),
            last_trunk_state: last.map(str::to_owned),
        }),
        ..MergeBlockingSignals::default()
    };
    let cases = [
        Case {
            name: "trunk failed + conflicting PR is queue_rejected_conflict",
            task: {
                let mut t = base_task();
                t.pr_mergeable_state = Some("conflicting".to_owned());
                t
            },
            signals: trunk("active", Some("failed")),
            expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
        },
        Case {
            name: "trunk pending_failure + conflicting PR is queue_rejected_conflict",
            task: {
                let mut t = base_task();
                t.pr_mergeable_state = Some("conflicting".to_owned());
                t
            },
            signals: trunk("active", Some("pending_failure")),
            expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
        },
        Case {
            name: "trunk failed without conflict is queue_rejected_ci",
            task: base_task(),
            signals: trunk("active", Some("failed")),
            expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI),
        },
        Case {
            name: "blocked_reason merge_conflict without a running revision is conflict",
            task: {
                let mut t = base_task();
                t.blocked_reason = Some("merge_conflict".to_owned());
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_CONFLICT),
        },
        Case {
            name: "blocked_reason merge_conflict with an in-progress revision is resolving",
            task: {
                let mut t = base_task();
                t.blocked_reason = Some("merge_conflict".to_owned());
                t.has_in_progress_revision = true;
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        },
        Case {
            name: "merge_queue_state resolving_conflicts is resolving",
            task: {
                let mut t = base_task();
                t.merge_queue_state = Some(RESOLVING_MERGE_CONFLICT.to_owned());
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        },
        Case {
            name: "deferred conflict without a merge request still shows conflict",
            task: {
                let mut t = base_task();
                t.pr_mergeable_state = Some("conflicting".to_owned());
                t.conflict_resolution_deferred = true;
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_CONFLICT),
        },
        Case {
            name: "removed_from_merge_queue ended intent is merge_blocked",
            task: {
                let mut t = base_task();
                t.merge_intent = Some(ended_intent(
                    MERGE_INTENT_LAPSED,
                    Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE),
                    Some("Removed from the merge queue"),
                ));
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
        },
        Case {
            name: "lapsed ended intent is merge_blocked",
            task: {
                let mut t = base_task();
                t.merge_intent = Some(ended_intent(
                    MERGE_INTENT_LAPSED,
                    Some(MERGE_INTENT_REASON_ATTEMPT_ENDED),
                    Some("Merge again to retry"),
                ));
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
        },
        Case {
            name: "invalidated ended intent is merge_blocked",
            task: {
                let mut t = base_task();
                t.merge_intent = Some(ended_intent(MERGE_INTENT_INVALIDATED, None, None));
                t
            },
            signals: MergeBlockingSignals::default(),
            expect: Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED),
        },
        Case {
            name: "active conflict resolution outranks Trunk superseded_by_conflict",
            task: {
                let mut t = base_task();
                t.pr_mergeable_state = Some("conflicting".to_owned());
                t
            },
            signals: MergeBlockingSignals {
                trunk_intent: Some(TrunkIntentSummary {
                    status: "active".to_owned(),
                    last_trunk_state: Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT.to_owned()),
                }),
                has_active_conflict_resolution: true,
                ..MergeBlockingSignals::default()
            },
            expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        },
        Case {
            name: "GitHub conflict eviction on a mergeable PR is queue_rejected_conflict",
            task: base_task(),
            signals: MergeBlockingSignals {
                has_github_conflict_eviction: true,
                ..MergeBlockingSignals::default()
            },
            expect: Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT),
        },
        Case {
            name: "active resolution outranks GitHub conflict eviction",
            task: base_task(),
            signals: MergeBlockingSignals {
                has_github_conflict_eviction: true,
                has_active_conflict_resolution: true,
                ..MergeBlockingSignals::default()
            },
            expect: Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
        },
        Case {
            name: "queued membership clears a stale GitHub eviction presentation",
            task: {
                let mut t = base_task();
                t.merge_queue_state = Some("queued".to_owned());
                t
            },
            signals: MergeBlockingSignals {
                has_github_conflict_eviction: true,
                ..MergeBlockingSignals::default()
            },
            expect: None,
        },
        Case {
            name: "auto_merge_enabled after a conflict eviction is treated as resubmitted",
            task: {
                let mut t = base_task();
                t.merge_queue_state = Some("auto_merge_enabled".to_owned());
                t
            },
            signals: MergeBlockingSignals {
                has_github_conflict_eviction: true,
                ..MergeBlockingSignals::default()
            },
            expect: None,
        },
    ];
    for case in cases {
        assert_eq!(
            kind_of(&case.task, case.signals).as_deref(),
            case.expect,
            "{}",
            case.name
        );
    }
}

#[test]
fn deferred_conflict_without_merge_request_shows_waiting_wording_and_stays_ready() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "deferred-conflict");
    set_pr_fields(&db, &chore_id, "success", "conflicting");
    db.record_conflict_deferral(
        crate::ConflictResolutionInsertInput::builder()
            .product_id(&product_id)
            .work_item_id(&chore_id)
            .pr_url(PR)
            .pr_number(2143)
            .head_branch("feat")
            .base_branch("main")
            .build(),
    )
    .unwrap();

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
    assert!(
        blocking.status_line.contains("resolution waits for a merge request"),
        "{}",
        blocking.status_line
    );
    assert!(item.conflict_resolution_deferred);
    assert!(!item.ready_for_review);
    assert_eq!(item.review_section, Some(ReviewSection::Ready));
}

#[test]
fn github_conflict_eviction_on_mergeable_pr_and_clears_on_resubmit() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-conflict-evict");
    db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "merge_conflict", i64::MAX / 2, None)
        .unwrap();

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT);
    assert_eq!(blocking.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_eq!(item.pr_mergeable_state.as_deref(), Some("mergeable"));

    db.record_merge_intent(&chore_id, PR, Some("bbbbbbb")).unwrap();
    let after = get_chore(&db, &product_id, &chore_id);
    assert_eq!(after.merge_blocking_state, None);
}

#[test]
fn github_conflict_eviction_without_merge_intent_and_clears_on_github_resubmit() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-origin-evict");
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "MERGE_CONFLICT", i64::MAX / 2, None)
        .unwrap();

    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT);
    assert!(item.merge_intent.is_none());
    assert!(!item.ready_for_review);
    assert_eq!(item.review_section, Some(ReviewSection::Blocked));

    db.record_github_merge_intent(
        crate::GithubMergeIntentInsertInput::builder()
            .work_item_id(chore_id.clone())
            .pr_url(PR)
            .head_sha("bbbbbbb")
            .build(),
        "{}",
    )
    .unwrap();
    let after = get_chore(&db, &product_id, &chore_id);
    assert_eq!(after.merge_blocking_state, None);
}

#[test]
fn uppercase_github_dequeue_reasons_badge_and_survive_fix_owed_clear() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-case");
    db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "MERGE_CONFLICT", i64::MAX / 2, None)
        .unwrap();
    let conflict = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        conflict.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT)
    );

    db.record_merge_intent(&chore_id, PR, Some("bbbbbbb")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "FAILED_CHECKS", i64::MAX / 2, None)
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE merge_intents SET fix_owed_since = NULL", [])
        .unwrap();
    let ci = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        ci.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI),
        "uppercase FAILED_CHECKS must keep the CI badge after the owed fix is satisfied"
    );
}

#[test]
fn auto_merge_enabled_after_conflict_dequeue_clears_the_eviction_badge() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-rearm");
    db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "merge_conflict", i64::MAX / 2, None)
        .unwrap();
    db.set_task_merge_queue_state(&chore_id, Some("auto_merge_enabled"), Some("{}"))
        .unwrap();
    let item = get_chore(&db, &product_id, &chore_id);
    assert_eq!(item.merge_blocking_state, None);
    assert_eq!(item.merge_queue_state.as_deref(), Some("auto_merge_enabled"));
}

#[test]
fn lapsed_removed_from_merge_queue_stays_ready() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "gh-lapsed-removal");
    db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "manual_removal", i64::MAX / 2, None)
        .unwrap();
    let item = get_chore(&db, &product_id, &chore_id);
    let blocking = item.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(item.ready_for_review);
    assert_eq!(item.review_section, Some(ReviewSection::Ready));
}

#[test]
fn repaired_conflict_waits_for_checks_then_rearm_updates_a_warm_board_immediately() {
    use crate::board_caches::BoardCaches;
    use boss_metrics::population_timing::PopulationTrace;
    let db = test_db();
    let (product_id, id) = seed_review_chore(&db, "repair-readiness");
    let intent = db.record_merge_intent(&id, PR, Some("original")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(strftime('%s','now') AS INTEGER) - 20 WHERE id = ?1",
            [&intent.id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(
        &id,
        PR,
        "merge_conflict",
        crate::now_string().parse::<i64>().unwrap() - 10,
        Some("original"),
    )
    .unwrap();
    let mut model = None;
    let caches = BoardCaches::default();
    let mut card = || {
        db.refresh_board_projection(&product_id, &mut model, &mut PopulationTrace::disabled(), &caches, 100)
            .unwrap()
            .0
            .chores
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
    };
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'conflicting' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_eq!(
        card().merge_blocking_state.unwrap().kind,
        MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
    );
    db.connect().unwrap().execute(
        "UPDATE tasks SET pr_mergeable_state = 'mergeable', pr_head_sha = 'repaired', ci_required_state = 'in_progress' WHERE id = ?1", [&id],
    ).unwrap();
    let unrecorded = card().merge_blocking_state.unwrap();
    assert_eq!(unrecorded.kind, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT);
    assert_eq!(unrecorded.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions
         (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch,
          status, head_sha_before, head_sha_after, created_at, finished_at)
         VALUES ('published_repair', ?1, ?2, ?3, 2143, 'feat', 'main',
                 'succeeded', 'original', 'repaired', strftime('%s','now'), strftime('%s','now'))",
            rusqlite::params![id, product_id, PR],
        )
        .unwrap();
    let loaded = load_signals(&db.connect().unwrap(), &[(&id, PR)]).unwrap();
    assert!(loaded[&id].has_finished_conflict_resolution);
    let waiting = card();
    let badge = waiting.merge_blocking_state.unwrap();
    assert_eq!(badge.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert!(badge.status_line.contains("waiting for required checks"));
    assert!(!waiting.ready_for_review);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1", [&id])
        .unwrap();
    mark_head_reviewed_clean_at(&db, &id, "repaired");
    assert!(
        card()
            .merge_blocking_state
            .unwrap()
            .status_line
            .contains("checking the repaired")
    );
    db.record_merge_intent_rearm(&intent.id, "repaired").unwrap();
    let merged = card();
    assert_eq!(merged.merge_queue_state.as_deref(), Some("queued"));
    assert!(merged.merge_blocking_state.is_none());
    assert_eq!(merged.review_section, None, "queued cards leave the Review sections");
}

#[test]
fn warm_board_projection_updates_when_only_trunk_or_conflict_resolution_changes() {
    use crate::board_caches::BoardCaches;
    use crate::board_projection::CachedProjection;
    use boss_metrics::population_timing::PopulationTrace;

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "warm-journal");
    let mut model: Option<CachedProjection> = None;
    let mut card = || {
        let (tree, _) = db
            .refresh_board_projection(
                &product_id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                100,
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&tree).unwrap(),
            serde_json::to_value(db.get_work_tree_at(&product_id, 100).unwrap()).unwrap(),
            "incremental board must match a full rebuild"
        );
        tree.chores.into_iter().find(|c| c.id == chore_id).unwrap()
    };

    let initial = card();
    assert_eq!(initial.merge_blocking_state, None);
    assert_eq!(initial.review_section, Some(ReviewSection::Ready));

    let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
        .unwrap();
    let rejected = card();
    assert_eq!(
        rejected.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT)
    );
    assert_eq!(rejected.review_section, Some(ReviewSection::Pending));

    db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap();
    let cleared = card();
    assert_eq!(cleared.merge_blocking_state, None);
    assert_eq!(cleared.review_section, Some(ReviewSection::Ready));

    set_pr_fields(&db, &chore_id, "success", "conflicting");
    let _ = card();
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at)
         VALUES ('crz_warm', ?1, ?2, ?3, 2143, 'feat', 'main', 'running', '100')",
        rusqlite::params![chore_id, product_id, PR],
    )
    .unwrap();
    drop(conn);
    let resolving = card();
    assert_eq!(
        resolving.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_RESOLVING_CONFLICT)
    );

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE conflict_resolutions SET status = 'succeeded' WHERE id = 'crz_warm'",
        [],
    )
    .unwrap();
    drop(conn);
    set_pr_fields(&db, &chore_id, "success", "mergeable");
    let _ = card();

    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO ci_remediations
             (id, work_item_id, product_id, pr_url, pr_number, head_branch,
              head_sha_at_trigger, attempt_kind, consumes_budget, failed_checks,
              failure_kind, status, created_at)
         VALUES ('cir_warm', ?1, ?2, ?3, 2143, 'feat', 'mq:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'fix', 1, '[]',
                 'merge_queue_rebounce', 'running', '101')",
        rusqlite::params![chore_id, product_id, PR],
    )
    .unwrap();
    drop(conn);
    let rebounced = card();
    assert_eq!(
        rebounced.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_QUEUE_REJECTED_CI)
    );

    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE ci_remediations SET status = 'abandoned', failure_reason = 'merge_queue_trigger_superseded' WHERE id = 'cir_warm'",
        [],
    )
    .unwrap();
    drop(conn);
    let retired = card();
    assert_eq!(retired.merge_blocking_state, None);
}

#[test]
fn stale_ended_intent_identifies_older_head_and_clears_when_later_check_covers_new_head() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "stale-head");
    let intent = db.record_merge_intent(&chore_id, PR, Some("e004907000")).unwrap();
    db.end_merge_intent(
        &intent.id,
        &crate::MergeIntentEnd {
            status: MERGE_INTENT_INVALIDATED,
            reason: boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
            detail: Some("Review before merging: The AFTER patch dropped tests.".to_owned()),
            decided_head_sha: Some("72498e1000".to_owned()),
        },
    )
    .unwrap();

    // Same head: warning still gates even when CI is green.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = '72498e1000', ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let same_head = get_chore(&db, &product_id, &chore_id);
    let blocking = same_head.merge_blocking_state.as_ref().expect("same head still blocks");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(
        blocking.status_line,
        "Merge request ended: a revision ran after the merge was requested."
    );

    // Head moved on, no later check covers current head yet: identifies which head it applies to.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'a73b10d540', ci_required_state = 'in_progress' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let moved_uncovered = get_chore(&db, &product_id, &chore_id);
    let blocking = moved_uncovered
        .merge_blocking_state
        .as_ref()
        .expect("uncovered new head still warns");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(
        blocking.status_line.contains("older head 72498e1"),
        "{}",
        blocking.status_line
    );
    assert!(
        blocking.status_line.contains("current head a73b10d"),
        "{}",
        blocking.status_line
    );

    // Later CI success is not bound to this head, so the annotated warning stays.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable', last_reviewed_sha = '2a1fb2d000' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();
    let moved_ci_green = get_chore(&db, &product_id, &chore_id);
    let blocking = moved_ci_green
        .merge_blocking_state
        .as_ref()
        .expect("unbound CI success does not cover a new head");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(
        blocking.status_line.contains("older head 72498e1"),
        "{}",
        blocking.status_line
    );
    assert_eq!(
        moved_ci_green
            .merge_intent
            .as_ref()
            .and_then(|i| i.stale_head_sha.as_deref()),
        Some("72498e1000")
    );

    // Later AI review on current head (even without CI) stops gating/alarming.
    let mut reviewed_task = base_task();
    reviewed_task.ci_required_state = None;
    reviewed_task.last_reviewed_sha = Some("a73b10d540".to_owned());
    reviewed_task.ai_review_state = Some(crate::AI_REVIEW_STATE_REVIEWED_ALL_CLEAR.to_owned());
    let mut intent_val = ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("Review before merging: The AFTER patch dropped tests."),
    );
    intent_val.decided_head_sha = Some("72498e1000".to_owned());
    reviewed_task.merge_intent = Some(intent_val.clone());
    let sig = MergeBlockingSignals {
        pr_head_sha: Some("a73b10d540".to_owned()),
        ..MergeBlockingSignals::default()
    };
    assert_eq!(resolve(&reviewed_task, Some(&sig)), None);

    reviewed_task.ai_review_state = Some(crate::AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS.to_owned());
    assert_eq!(
        resolve(&reviewed_task, Some(&sig)),
        None,
        "reviewed_with_findings on the current head also covers"
    );
}

#[test]
fn ci_success_left_from_previous_head_does_not_cover_new_head() {
    let mut task = base_task();
    task.ci_required_state = Some("success".to_owned());
    task.pr_mergeable_state = Some("mergeable".to_owned());
    let mut intent = ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(boss_protocol::MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("Review before merging: The AFTER patch dropped tests."),
    );
    intent.decided_head_sha = Some("aaaaaaa111".to_owned());
    task.merge_intent = Some(intent);
    let sig = MergeBlockingSignals {
        pr_head_sha: Some("bbbbbbb222".to_owned()),
        ..MergeBlockingSignals::default()
    };
    let blocking = resolve(&task, Some(&sig)).expect("stale warning remains");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(
        blocking.status_line.contains("older head aaaaaaa"),
        "{}",
        blocking.status_line
    );
    assert!(
        blocking.status_line.contains("current head bbbbbbb"),
        "{}",
        blocking.status_line
    );
}

#[test]
fn annotate_older_head_detail_rewrites_known_prefixes_and_falls_back() {
    struct Case {
        name: &'static str,
        detail: &'static str,
        expect: &'static str,
    }
    let cases = [
        Case {
            name: "review-before-merging prefix",
            detail: "Review before merging: The AFTER patch dropped tests.",
            expect: "Review before merging (older head 72498e1, current head a73b10d): The AFTER patch dropped tests.",
        },
        Case {
            name: "review-before-merging-again prefix",
            detail: "Review before merging again: Semantic conflict still needs a person.",
            expect: "Review before merging again (older head 72498e1, current head a73b10d): Semantic conflict still needs a person.",
        },
        Case {
            name: "generic fallback",
            detail: "Removed from the merge queue",
            expect: "For older head 72498e1 (current head a73b10d): Removed from the merge queue",
        },
    ];
    for case in cases {
        assert_eq!(
            annotate_older_head_detail(case.detail, "72498e1000", "a73b10d540"),
            case.expect,
            "{}",
            case.name
        );
    }
}

#[test]
fn same_head_sha_accepts_prefix_match_and_rejects_short_or_mismatched() {
    struct Case {
        name: &'static str,
        lhs: &'static str,
        rhs: &'static str,
        expect: bool,
    }
    let cases = [
        Case {
            name: "exact",
            lhs: "72498e1000",
            rhs: "72498e1000",
            expect: true,
        },
        Case {
            name: "case-insensitive",
            lhs: "72498E1000",
            rhs: "72498e1000",
            expect: true,
        },
        Case {
            name: "prefix of at least 7",
            lhs: "72498e1",
            rhs: "72498e1000abcd",
            expect: true,
        },
        Case {
            name: "shorter than 7 does not prefix-match",
            lhs: "72498e",
            rhs: "72498e1000",
            expect: false,
        },
        Case {
            name: "mismatched",
            lhs: "72498e1000",
            rhs: "a73b10d540",
            expect: false,
        },
    ];
    for case in cases {
        assert_eq!(same_head_sha(case.lhs, case.rhs), case.expect, "{}", case.name);
    }
}

#[test]
fn stale_ended_intent_lapsed_queue_removal_and_missing_heads() {
    let mut lapsed = base_task();
    let mut intent = ended_intent(
        MERGE_INTENT_LAPSED,
        Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE),
        Some("Removed from the merge queue"),
    );
    intent.decided_head_sha = Some("72498e1000".to_owned());
    lapsed.merge_intent = Some(intent);
    let moved = MergeBlockingSignals {
        pr_head_sha: Some("a73b10d540".to_owned()),
        ..MergeBlockingSignals::default()
    };
    let blocking = resolve(&lapsed, Some(&moved)).expect("lapsed queue removal still surfaces");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(
        blocking.status_line,
        "For older head 72498e1 (current head a73b10d): Removed from the merge queue"
    );

    apply_stale_head_on_intent(&mut lapsed, Some(&moved));
    assert_eq!(
        lapsed.merge_intent.as_ref().and_then(|i| i.stale_head_sha.as_deref()),
        Some("72498e1000")
    );

    let mut missing_current = lapsed.clone();
    apply_stale_head_on_intent(&mut missing_current, Some(&MergeBlockingSignals::default()));
    assert_eq!(
        missing_current
            .merge_intent
            .as_ref()
            .and_then(|i| i.stale_head_sha.as_ref()),
        None,
        "no current head means the engine cannot mark the finding stale"
    );

    let mut missing_decided = base_task();
    missing_decided.merge_intent = Some(ended_intent(
        MERGE_INTENT_NEEDS_REVIEW,
        Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
        Some("Review before merging: The AFTER patch dropped tests."),
    ));
    apply_stale_head_on_intent(&mut missing_decided, Some(&moved));
    assert_eq!(
        missing_decided
            .merge_intent
            .as_ref()
            .and_then(|i| i.stale_head_sha.as_ref()),
        None,
        "no decided head means the engine cannot mark the finding stale"
    );
    let same_head_blocking = resolve(&missing_decided, Some(&moved)).expect("still merge_blocked");
    assert_eq!(same_head_blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(
        same_head_blocking.status_line, "Review before merging: The AFTER patch dropped tests.",
        "missing decided head is not rewritten as an older-head warning"
    );
}

#[test]
fn ended_merge_intent_with_running_findings_revision_projects_merge_paused() {
    let mut t = base_task();
    t.merge_intent = Some(ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(
            "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
        ),
    ));
    t.has_in_progress_revision = true;
    t.ai_review_state = Some("reviewed_with_findings".to_owned());
    t.ai_review_badge = Some(Box::new(
        boss_protocol::AiReviewBadge::builder()
            .label("AI review: 4 findings")
            .system_image("exclamationmark.circle.fill")
            .tooltip("")
            .finding_count(4)
            .findings_revision_title("Fix review findings")
            .findings_revision_status("running")
            .build(),
    ));

    let signals = MergeBlockingSignals {
        active_revisions: vec![ActiveRevisionSummary {
            id: "review".into(),
            title: "Fix review findings".into(),
            status: "running".into(),
        }],
        ..Default::default()
    };
    let state = resolve(&t, Some(&signals)).expect("merge_paused state");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert!(!state.blocks_review_progress());
    assert_eq!(state.badge_label, "Merge paused");
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_eq!(
        state.popover_title.as_deref(),
        Some("Merge paused: revision in progress")
    );
    assert_eq!(
        state.next_step.as_deref(),
        Some(
            "Fix review findings is running; wait for the updated pull request and its review, then request the merge again."
        )
    );
    assert!(!state.status_line.contains("Review the result, then merge again."));
}

#[test]
fn ended_merge_intent_with_rereview_pending_projects_merge_paused() {
    let mut t = base_task();
    t.merge_intent = Some(ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(
            "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
        ),
    ));
    t.ai_reviewing = true;
    t.ai_review_state = Some("reviewing".to_owned());

    let state = resolve(&t, None).expect("merge_paused state");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_PAUSED);
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_eq!(state.popover_title.as_deref(), Some("Merge paused: re-review pending"));
    assert_eq!(
        state.next_step.as_deref(),
        Some("Nothing for you to do yet: AI review is running; wait for it to finish, then request the merge again.")
    );
}

#[test]
fn ended_merge_intent_human_reasons_state_your_action() {
    let mut t = base_task();
    t.merge_intent = Some(ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(
            "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
        ),
    ));
    // Revision is blocked on human -> human acts next.
    t.has_in_progress_revision = true;
    t.in_revision_blocked_only = true;
    let state = resolve(&t, None).expect("merge_blocked state");
    assert_eq!(state.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(state.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(
        state.next_step.as_deref(),
        Some("Your action: review the result, then merge again.")
    );

    // Parked -> human acts next.
    t.has_in_progress_revision = false;
    t.in_revision_blocked_only = false;
    t.merge_intent = Some(ended_intent(
        MERGE_INTENT_INVALIDATED,
        Some(MERGE_INTENT_REASON_PARKED),
        None,
    ));
    let parked = resolve(&t, None).unwrap();
    assert_eq!(parked.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(parked.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert!(parked.next_step.as_deref().unwrap().starts_with("Your action: "));

    // Needs review -> human acts next.
    t.merge_intent = Some(ended_intent(
        MERGE_INTENT_NEEDS_REVIEW,
        None,
        Some("Review before merging: check diff"),
    ));
    let needs_review = resolve(&t, None).unwrap();
    assert_eq!(needs_review.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(needs_review.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(
        needs_review.popover_title.as_deref(),
        Some("Merge blocked: review needed")
    );
    assert!(needs_review.next_step.as_deref().unwrap().starts_with("Your action: "));
}

#[test]
fn ci_budget_exhausted_block_stays_when_later_head_checks_fail_and_clears_when_they_pass() {
    use crate::PrPollStateInput;
    use crate::board_caches::BoardCaches;
    use crate::board_projection::CachedProjection;
    use boss_metrics::population_timing::PopulationTrace;
    use boss_protocol::{MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED, WorkItem};

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "ci-budget-head-transitions");
    let mut model: Option<CachedProjection> = None;
    let mut read_card = |db: &WorkDb| -> Task {
        let (warm_tree, _) = db
            .refresh_board_projection(
                &product_id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                100,
            )
            .unwrap();
        let full_tree = db.get_work_tree_at(&product_id, 100).unwrap();
        assert_eq!(
            serde_json::to_value(&warm_tree).unwrap(),
            serde_json::to_value(&full_tree).unwrap(),
            "warm board projection must agree with full tree rebuild"
        );
        let warm_card = warm_tree.chores.into_iter().find(|c| c.id == chore_id).unwrap();
        let patch = db
            .get_work_runtime_patch(&product_id, std::slice::from_ref(&chore_id))
            .unwrap();
        let WorkItem::Chore(patch_card) = &patch.items[0].item else {
            panic!("expected chore in runtime patch");
        };
        assert_eq!(patch_card.merge_blocking_state, warm_card.merge_blocking_state);
        assert_eq!(patch_card.merge_intent, warm_card.merge_intent);
        let WorkItem::Chore(single_card) = db.get_work_item(&chore_id).unwrap() else {
            panic!("expected chore from get_work_item");
        };
        assert_eq!(single_card.merge_blocking_state, warm_card.merge_blocking_state);
        assert_eq!(single_card.merge_intent, warm_card.merge_intent);
        warm_card
    };

    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-1"),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
    for _ in 0..3 {
        db.increment_ci_attempts_used(&chore_id).unwrap();
    }

    // Head-1 fails checks and exhausts the CI-fix budget.
    db.mark_chore_blocked_ci_failure_exhausted(&chore_id, PR).unwrap();
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "fail",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-1"),
            ..Default::default()
        },
    )
    .unwrap();
    let on_head1 = read_card(&db);
    let block1 = on_head1
        .merge_blocking_state
        .as_ref()
        .expect("exhausted CI failure on head-1 must surface merge_blocked");
    assert_eq!(block1.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(block1.status_line, MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED);

    // Human-filed revision pushes head-2; checks start running (in_progress)
    // and the supersede path returns the parent to in_review with ci_attempts_used still 3.
    db.clear_chore_blocked_ci_failure(&chore_id, PR).unwrap();
    assert_eq!(db.get_ci_attempts_used(&chore_id).unwrap(), 3);
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "in_progress",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-2"),
            ..Default::default()
        },
    )
    .unwrap();
    let head2_running = read_card(&db);
    assert_eq!(
        head2_running.merge_blocking_state, None,
        "previous head's failing-CI block must not project onto head-2 while head-2 checks run"
    );
    assert_eq!(head2_running.merge_intent, None);

    // Head-2's required checks fail -> budget is still spent, so the block stays on head-2.
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "fail",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-2"),
            ..Default::default()
        },
    )
    .unwrap();
    let head2_failed = read_card(&db);
    let block2 = head2_failed
        .merge_blocking_state
        .as_ref()
        .expect("budget-exhausted block must stay when later head-2 checks also fail");
    assert_eq!(block2.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert_eq!(block2.status_line, MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED);
    assert_eq!(
        head2_failed
            .merge_intent
            .as_ref()
            .and_then(|i| i.decided_head_sha.as_deref()),
        Some("head-2")
    );

    // Later head-3's required checks pass (with ci_attempts_used still 3) -> block clears.
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-3"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(db.get_ci_attempts_used(&chore_id).unwrap(), 3);
    let head3_green = read_card(&db);
    assert_eq!(
        head3_green.merge_blocking_state, None,
        "budget-exhausted block must clear when head-3 required checks pass"
    );
    assert_eq!(head3_green.merge_intent, None);

    // Once head-3 cleared the episode, a later unrequested head-4 failure does not revive it.
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "fail",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-4"),
            ..Default::default()
        },
    )
    .unwrap();
    let head4_failed = read_card(&db);
    assert_eq!(head4_failed.merge_blocking_state, None);
    assert_eq!(head4_failed.merge_intent, None);
}

#[test]
fn legacy_untagged_ci_budget_exhausted_row_clears_immediately_when_ci_is_green() {
    use crate::{MergeIntentEnd, PrPollStateInput};
    use boss_protocol::{MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED, MERGE_INTENT_REASON_NO_DECISION};

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "legacy-ci-budget");
    let intent = db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
    // Simulate a pre-fix database row recorded with generic `no_decision`
    // and `decided_head_sha = None` while the PR has since moved to a green head.
    db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some(MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED.to_owned()),
            decided_head_sha: None,
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = '34e5038', ci_required_state = 'success', ci_attempts_used = 3 WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();

    // Even before the next poll writes to SQLite, reads recompute from current state.
    let before_poll = get_chore(&db, &product_id, &chore_id);
    assert_eq!(before_poll.merge_blocking_state, None);
    assert_eq!(before_poll.merge_intent, None);

    // And the next poll of that green head durably clears `on_card` and reports `changed`.
    let outcome = db
        .update_task_pr_poll_state(
            &chore_id,
            PrPollStateInput {
                caller: "test",
                ci_required_state: "success",
                review_required_state: "approved",
                pr_mergeable_state: "mergeable",
                pr_head_sha: Some("34e5038"),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(outcome.changed, "clearing stale on_card intent must flag changed");
    let on_card_count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM merge_intents WHERE work_item_id = ?1 AND on_card = 1",
            [&chore_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(on_card_count, 0);
}

#[test]
fn queue_ci_budget_exhausted_decline_clears_on_green_new_head_and_stays_when_new_head_fails() {
    use crate::{MergeIntentCiFixDecline, PrPollStateInput};

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "queue-ci-budget");
    db.set_ci_attempt_budget(&chore_id, Some(0)).unwrap();
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-1"),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 5 WHERE work_item_id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "failed_checks", i64::MAX / 2, Some("head-1"))
        .unwrap();
    assert!(
        db.decline_owed_merge_intent_ci_fix(&chore_id, PR, MergeIntentCiFixDecline::BudgetExhausted)
            .unwrap()
    );

    // On head-1 (where the merge queue failed checks), the block surfaces even though branch CI is green.
    let on_head1 = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        on_head1.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );

    // Moving to head-2 whose checks fail keeps a budget-exhausted block on head-2.
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "fail",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-2"),
            ..Default::default()
        },
    )
    .unwrap();
    let on_head2_fail = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        on_head2_fail.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );

    // Moving to head-3 whose checks pass clears the block.
    db.update_task_pr_poll_state(
        &chore_id,
        PrPollStateInput {
            caller: "test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-3"),
            ..Default::default()
        },
    )
    .unwrap();
    let on_head3_green = get_chore(&db, &product_id, &chore_id);
    assert_eq!(on_head3_green.merge_blocking_state, None);
    assert_eq!(on_head3_green.merge_intent, None);
}

fn poll(db: &WorkDb, chore_id: &str, ci: &str, head: &str) {
    db.update_task_pr_poll_state(
        chore_id,
        crate::PrPollStateInput {
            caller: "test",
            ci_required_state: ci,
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some(head),
            ..Default::default()
        },
    )
    .unwrap();
}

fn on_card_count(db: &WorkDb, chore_id: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM merge_intents WHERE work_item_id = ?1 AND on_card = 1",
            [chore_id],
            |r| r.get(0),
        )
        .unwrap()
}

fn seed_branch_ci_budget_exhausted(db: &WorkDb, chore_id: &str, head: &str) {
    poll(db, chore_id, "fail", head);
    db.record_merge_intent(chore_id, PR, Some(head)).unwrap();
    for _ in 0..3 {
        db.increment_ci_attempts_used(chore_id).unwrap();
    }
    db.mark_chore_blocked_ci_failure_exhausted(chore_id, PR).unwrap();
    assert_eq!(on_card_count(db, chore_id), 1);
}

fn assert_budget_block_cleared(db: &WorkDb, product_id: &str, chore_id: &str) {
    assert_eq!(on_card_count(db, chore_id), 0);
    let card = get_chore(db, product_id, chore_id);
    assert_eq!(card.merge_blocking_state, None);
    assert_eq!(card.merge_intent, None);
}

#[test]
fn branch_ci_budget_exhausted_clears_on_green_even_when_parent_stays_blocked() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "branch-green-still-blocked");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
            [&product_id],
        )
        .unwrap();
    seed_branch_ci_budget_exhausted(&db, &chore_id, "head-a");

    poll(&db, &chore_id, "fail", "head-b");
    let after_b_fail = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        after_b_fail
            .merge_intent
            .as_ref()
            .and_then(|i| i.decided_head_sha.as_deref()),
        Some("head-b")
    );
    assert_eq!(after_b_fail.status, TaskStatus::Blocked);
    assert_eq!(after_b_fail.blocked_reason.as_deref(), Some("ci_failure_exhausted"));

    poll(&db, &chore_id, "success", "head-b");
    let after_green = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        after_green.status,
        TaskStatus::Blocked,
        "maintenance-off leaves the parent blocked; only the merge-block sentence must clear"
    );
    assert_eq!(after_green.blocked_reason.as_deref(), Some("ci_failure_exhausted"));
    assert_budget_block_cleared(&db, &product_id, &chore_id);
}

#[test]
fn queue_ci_budget_exhausted_is_retained_on_same_head_when_branch_ci_is_green() {
    use crate::MergeIntentCiFixDecline;

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "queue-same-head-retain");
    db.set_ci_attempt_budget(&chore_id, Some(0)).unwrap();
    poll(&db, &chore_id, "success", "head-1");
    db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 5 WHERE work_item_id = ?1",
            [&chore_id],
        )
        .unwrap();
    db.note_merge_intent_left_queue_at_head(&chore_id, PR, "failed_checks", i64::MAX / 2, Some("head-1"))
        .unwrap();
    assert!(
        db.decline_owed_merge_intent_ci_fix(&chore_id, PR, MergeIntentCiFixDecline::BudgetExhausted)
            .unwrap()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure_exhausted' WHERE id = ?1",
            [&chore_id],
        )
        .unwrap();

    poll(&db, &chore_id, "success", "head-1");
    assert_eq!(on_card_count(&db, &chore_id), 1);
    let card = get_chore(&db, &product_id, &chore_id);
    let block = card
        .merge_blocking_state
        .as_ref()
        .expect("genuine same-head queue-budget decline must stay on the card");
    assert_eq!(block.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(
        card.merge_intent
            .as_ref()
            .is_some_and(|i| i.is_queue_ci_budget_exhausted())
    );
}

#[test]
fn budget_exhausted_on_card_clears_on_raise_reset_retry_validated_green_and_signal_retirement() {
    let db = test_db();

    let (product_raise, chore_raise) = seed_review_chore(&db, "clear-raise");
    seed_branch_ci_budget_exhausted(&db, &chore_raise, "head-1");
    db.set_ci_attempt_budget(&chore_raise, Some(6)).unwrap();
    assert_budget_block_cleared(&db, &product_raise, &chore_raise);

    let (product_reset, chore_reset) = seed_review_chore(&db, "clear-reset");
    seed_branch_ci_budget_exhausted(&db, &chore_reset, "head-1");
    db.reset_ci_attempts_used(&chore_reset).unwrap();
    assert_budget_block_cleared(&db, &product_reset, &chore_reset);

    let (product_retry, chore_retry) = seed_review_chore(&db, "clear-retry");
    seed_branch_ci_budget_exhausted(&db, &chore_retry, "head-1");
    db.retry_ci_remediation_for_work_item(&chore_retry).unwrap();
    assert_budget_block_cleared(&db, &product_retry, &chore_retry);

    let (product_green, chore_green) = seed_review_chore(&db, "clear-validated-green");
    seed_branch_ci_budget_exhausted(&db, &chore_green, "head-1");
    let attempt = db
        .insert_ci_remediation(
            crate::CiRemediationInsertInput::builder()
                .product_id(&product_green)
                .work_item_id(&chore_green)
                .pr_url(PR)
                .pr_number(2143)
                .head_branch("feat")
                .head_sha_at_trigger("head-1")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    db.mark_ci_remediation_validated_green(&attempt.id, Some("head-1"))
        .unwrap();
    assert_budget_block_cleared(&db, &product_green, &chore_green);

    let (product_retire, chore_retire) = seed_review_chore(&db, "clear-retire");
    seed_branch_ci_budget_exhausted(&db, &chore_retire, "head-1");
    db.clear_resolved_pr_signal(&chore_retire, PR, true).unwrap();
    assert_budget_block_cleared(&db, &product_retire, &chore_retire);
}

#[test]
fn budget_exhausted_clear_paths_leave_non_budget_needs_review_intents_alone() {
    use crate::MergeIntentEnd;
    use boss_protocol::MERGE_INTENT_REASON_NO_DECISION;

    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "leave-semantic");
    poll(&db, &chore_id, "fail", "head-1");
    let intent = db.record_merge_intent(&chore_id, PR, Some("head-1")).unwrap();
    db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review before merging: src/lib.rs changes public behavior.".into()),
            decided_head_sha: Some("head-1".into()),
        },
    )
    .unwrap();
    assert_eq!(on_card_count(&db, &chore_id), 1);

    db.set_ci_attempt_budget(&chore_id, Some(8)).unwrap();
    db.reset_ci_attempts_used(&chore_id).unwrap();
    db.retry_ci_remediation_for_work_item(&chore_id).unwrap();
    db.clear_resolved_pr_signal(&chore_id, PR, true).unwrap();

    assert_eq!(on_card_count(&db, &chore_id), 1);
    let card = get_chore(&db, &product_id, &chore_id);
    assert_eq!(
        card.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
    );
    assert!(card.merge_intent.is_some());
}

#[test]
fn fail_poll_clears_budget_exhausted_after_product_budget_raise_and_honors_used_guard() {
    let db = test_db();
    let (product_id, chore_id) = seed_review_chore(&db, "product-budget-raise");
    seed_branch_ci_budget_exhausted(&db, &chore_id, "head-1");
    db.connect()
        .unwrap()
        .execute("UPDATE products SET ci_attempt_budget = 6 WHERE id = ?1", [&product_id])
        .unwrap();
    poll(&db, &chore_id, "fail", "head-1");
    assert_budget_block_cleared(&db, &product_id, &chore_id);

    let (product_zero, chore_zero) = seed_review_chore(&db, "used-zero-guard");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET ci_attempt_budget = 0 WHERE id = ?1",
            [&product_zero],
        )
        .unwrap();
    poll(&db, &chore_zero, "fail", "head-1");
    db.record_merge_intent(&chore_zero, PR, Some("head-1")).unwrap();
    db.mark_chore_blocked_ci_failure_exhausted(&chore_zero, PR).unwrap();
    assert_eq!(on_card_count(&db, &chore_zero), 1);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET ci_attempt_budget = 6 WHERE id = ?1",
            [&product_zero],
        )
        .unwrap();
    poll(&db, &chore_zero, "fail", "head-1");
    assert_eq!(
        on_card_count(&db, &chore_zero),
        1,
        "fail-poll budget refresh requires ci_attempts_used > 0"
    );
}

#[test]
fn revisions_are_deduplicated_by_id_and_keep_queued_work() {
    let mut signals = MergeBlockingSignals::default();
    record_active_revision(&mut signals, "one", "Rebase onto main", "running");
    record_active_revision(&mut signals, "two", "Rebase", "running");
    record_active_revision(&mut signals, "three", "Fix findings", "queued");
    record_active_revision(&mut signals, "one", "Rebase onto main", "running");
    assert_eq!(signals.active_revisions.len(), 3);
    assert_eq!(
        revision_work(&signals.active_revisions).as_deref(),
        Some("Rebase onto main and Rebase are running; Fix findings is queued")
    );
}

#[test]
fn board_slice_skips_deleted_and_archived_revisions() {
    let revision = |id: &str| {
        let mut task = base_task();
        task.id = id.to_owned();
        task.parent_task_id = Some("root".into());
        task.kind = TaskKind::Revision;
        task.name = id.to_owned();
        task.status = TaskStatus::Active;
        task
    };
    let mut root = base_task();
    root.id = "root".into();
    let mut deleted = revision("deleted");
    deleted.deleted_at = Some("1".into());
    let mut archived_at = revision("archived-at");
    archived_at.archived_at = Some("1".into());
    let mut archived_by = revision("archived-by");
    archived_by.archived_by = Some("human".into());
    let tasks = vec![deleted, archived_at, archived_by, revision("live")];
    let mut signals = HashMap::new();

    attach_active_revisions(&tasks, std::slice::from_ref(&root), &mut signals);

    assert_eq!(
        revision_work(&signals["root"].active_revisions).as_deref(),
        Some("live is running")
    );
}

#[test]
fn needs_review_blocking_state_never_refers_to_changes_above_and_preserves_skipped_baseline() {
    let mut task = base_task();
    task.last_reviewed_sha = Some("approved000".into());
    task.ai_review_state = Some(crate::AI_REVIEW_STATE_REVIEWED_ALL_CLEAR.into());
    let mut intent = ended_intent(
        MERGE_INTENT_NEEDS_REVIEW,
        Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
        Some("Review before merging: The conflict fix needs your review before merging."),
    );
    intent.approved_head_sha = Some("approved000".into());
    intent.decided_head_sha = Some("repaired999".into());
    task.merge_intent = Some(intent);
    let sig = MergeBlockingSignals {
        pr_head_sha: Some("repaired999".into()),
        ..MergeBlockingSignals::default()
    };
    let blocking = resolve(&task, Some(&sig)).expect("current-head repair review must block");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
    assert!(
        !blocking.tooltip.to_ascii_lowercase().contains("changes above"),
        "tooltip referenced unseen changes: {}",
        blocking.tooltip
    );
    task.merge_blocking_state = Some(Box::new(blocking));
    assert!(
        !ended_intent_suppressed(&task, task.merge_intent.as_ref().unwrap(), None),
        "skipped-review pre-repair baseline must not suppress current-head ended intent"
    );
}

#[test]
fn a_plain_check_failure_under_repair_is_not_blamed_on_a_merge_queue() {
    let db = test_db();
    let (product_id, id) = seed_review_chore(&db, "branch-ci-repair");
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    db.record_merge_intent(&id, PR, Some(head)).unwrap();
    set_pr_fields(&db, &id, "fail", "mergeable");
    db.insert_ci_remediation(
        crate::CiRemediationInsertInput::builder()
            .product_id(&product_id)
            .work_item_id(&id)
            .pr_url(PR)
            .pr_number(2143)
            .head_branch("feature")
            .head_sha_at_trigger(head)
            .attempt_kind("fix")
            .consumes_budget(1)
            .failed_checks("[]")
            .failure_kind("pr_branch_ci")
            .build(),
    )
    .unwrap()
    .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [id.as_str(), head])
        .unwrap();

    let card = get_chore(&db, &product_id, &id);
    let state = card.merge_blocking_state.as_ref().expect("repair state");
    assert_eq!(state.next_actor.as_deref(), Some("boss"));
    assert!(state.blocks_review_progress());
    assert!(crate::merge_blocking::engine_repairs_checks(&card));
    for text in [&state.badge_label, &state.status_line, &state.tooltip] {
        assert!(!text.to_lowercase().contains("queue"), "blamed on a queue: {text}");
    }
}

#[path = "merge_request_recovery_tests.rs"]
mod merge_request_recovery_tests;

/// Every surface that says who acts next, checked over each blocking state a
/// standing request can sit in. `engine_owns` false is the kill switch, which
/// proves the assertions can fail.
#[derive(Clone, Copy, Debug)]
enum Rejection {
    /// A standing request whose GitHub queue entry was dequeued for this reason.
    GitHub(&'static str),
    /// A Trunk queue intent observed in this state.
    Trunk(&'static str),
}

/// The latest repair attempt: its status and failure reason.
type Attempt = Option<(&'static str, Option<&'static str>)>;

const NO_ATTEMPT: Attempt = None;
const RUNNING: Attempt = Some(("running", None));
const FAILED: Attempt = Some(("failed", None));
const ABANDONED: Attempt = Some(("abandoned", Some("revision_create_failed")));
const SUPERSEDED: Attempt = Some(("abandoned", Some("merge_queue_trigger_superseded")));

#[derive(Clone, Copy, Debug)]
struct Case {
    rejection: Rejection,
    mergeable: &'static str,
    ci: &'static str,
    blocked: bool,
    attempt: Attempt,
}

impl Case {
    fn records_a_stopped_check_repair(&self) -> bool {
        matches!(self.attempt, FAILED | ABANDONED)
            && self.mergeable != "conflicting"
            && !matches!(self.rejection, Rejection::GitHub("merge_conflict"))
    }
}

fn insert_repair_attempt(db: &WorkDb, product_id: &str, work_item_id: &str, head_key: &str, attempt: Attempt) {
    let Some((status, failure_reason)) = attempt else {
        return;
    };
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO ci_remediations (id, product_id, work_item_id, pr_url, pr_number, head_branch,
                 head_sha_at_trigger, attempt_kind, consumes_budget, failed_checks, status, failure_reason,
                 created_at, failure_kind)
             VALUES ('cir_matrix', ?1, ?2, ?3, 2143, 'feature', ?4, 'fix', 1, '[]', ?5, ?6,
                 CAST(unixepoch() AS TEXT), 'pr_checks')",
            rusqlite::params![product_id, work_item_id, PR, head_key, status, failure_reason],
        )
        .unwrap();
}

/// The surfaces that ask the person to act for `case`.
fn surfaces_that_hand_back(case: Case, engine_owns: bool) -> Vec<String> {
    let Case {
        rejection,
        mergeable,
        ci,
        blocked,
        attempt,
    } = case;
    let db = test_db();
    db.set_merge_conflict_engine_owned(engine_owns).unwrap();
    let (product_id, id) = seed_review_chore(&db, "matrix");
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    match rejection {
        Rejection::GitHub(reason) => {
            db.record_merge_intent(&id, PR, Some(head)).unwrap();
            let at = crate::now_string().parse::<i64>().unwrap() + 10;
            db.note_merge_intent_left_queue_at_head(&id, PR, reason, at, Some(head))
                .unwrap();
            set_pr_fields(&db, &id, ci, mergeable);
            insert_repair_attempt(&db, &product_id, &id, head, attempt);
        }
        Rejection::Trunk(state) => {
            let intent = db.insert_trunk_merge_intent(trunk_input(&id)).unwrap().unwrap();
            db.record_trunk_merge_intent_state(&intent.id, state).unwrap();
            set_pr_fields(&db, &id, ci, mergeable);
            insert_repair_attempt(&db, &product_id, &id, "trunk:entry@2026-01-01T00:00:00Z", attempt);
        }
    }
    if blocked {
        let blocked_reason = if matches!(rejection, Rejection::GitHub("merge_conflict")) {
            "merge_conflict"
        } else {
            "ci_failure"
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                rusqlite::params![id, blocked_reason],
            )
            .unwrap();
    }

    hand_backs(&get_chore(&db, &product_id, &id))
}

/// The surfaces of `task` that ask the person to act.
fn hand_backs(task: &Task) -> Vec<String> {
    let mut hand_backs = Vec::new();
    if let Some(state) = &task.merge_blocking_state
        && state.next_actor.as_deref() == Some("human")
    {
        hand_backs.push(format!("card: {}", state.status_line));
    }
    if let Some(popover) = &task.merge_popover_status
        && (popover.next_actor.as_deref() == Some("human")
            || popover.action.as_deref() == Some(boss_protocol::MERGE_POPOVER_ACTION_REQUEST_MERGE))
    {
        hand_backs.push(format!("popover: {}", popover.summary));
    }
    if let Some(summary) = &task.blocked_status_summary
        && summary.next_actor.as_deref() == Some("human")
    {
        hand_backs.push(format!("status reason: {summary:?}"));
    }
    let section = [
        crate::review_section_reason::blocking_reason(task, task.ci_attempt_budget),
        Some(crate::review_section_reason::card_summary(task)),
    ];
    for text in section.into_iter().flatten() {
        let lower = text.to_lowercase();
        if [
            "fix the failing checks",
            "request merge",
            "your action",
            "action needed",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
        {
            hand_backs.push(format!("review section: {text}"));
        }
    }
    hand_backs
}

#[test]
fn a_standing_request_never_hands_an_engine_fixable_cause_to_the_person() {
    let rejections = crate::MERGE_QUEUE_ENGINE_FIXABLE_REASONS
        .iter()
        .copied()
        .map(Rejection::GitHub)
        .chain(["failed", "pending_failure"].map(Rejection::Trunk));
    let mut kill_switch_hand_backs = 0;
    for rejection in rejections {
        for mergeable in ["mergeable", "conflicting"] {
            for ci in ["success", "fail"] {
                for blocked in [false, true] {
                    for attempt in [NO_ATTEMPT, RUNNING, FAILED, ABANDONED, SUPERSEDED] {
                        let case = Case {
                            rejection,
                            mergeable,
                            ci,
                            blocked,
                            attempt,
                        };
                        let hand_backs = surfaces_that_hand_back(case, true);
                        if case.records_a_stopped_check_repair() {
                            assert!(!hand_backs.is_empty(), "{case:?}");
                        } else {
                            assert_eq!(hand_backs, Vec::<String>::new(), "{case:?}");
                        }
                        kill_switch_hand_backs += surfaces_that_hand_back(case, false).len();
                    }
                }
            }
        }
    }
    assert!(kill_switch_hand_backs > 0, "the surfaces checked here can hand back");
    for engine_owns_conflicts in [true, false] {
        let db = test_db();
        db.set_merge_conflict_engine_owned(engine_owns_conflicts).unwrap();
        let (product, id) = seed_review_chore(&db, "snapshot-wait");
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let intent = db.record_merge_intent(&id, PR, Some(head)).unwrap();
        db.claim_merge_repair_review_with_snapshot_recovery(&intent.id, head, true)
            .unwrap();
        db.record_merge_repair_review_failure(&intent.id, head, "main_snapshot", "503 Service Unavailable")
            .unwrap();
        db.record_merge_main_snapshot_wait(&intent.id, head).unwrap();
        let card = get_chore(&db, &product, &id);
        let blocking = card.merge_blocking_state.unwrap();
        assert_eq!(blocking.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
        assert_eq!(blocking.badge_label, "Checking rebase");
        assert!(
            blocking
                .next_step
                .unwrap()
                .contains("retry collecting the main snapshot")
        );
        db.hold_merge_intent_for_owner_judgement(
            &intent.id,
            head,
            "Can't verify rebase equivalence",
            "Inspect the rebased change and confirm or decline",
            "missing Git object",
            None,
        )
        .unwrap();
        let held = get_chore(&db, &product, &id);
        assert!(held.merge_intent.unwrap().is_active());
        assert_eq!(held.status, TaskStatus::InReview);
        assert_eq!(
            held.merge_blocking_state.unwrap().next_actor.as_deref(),
            Some(NEXT_ACTOR_HUMAN)
        );
    }
    for (conflict, live_repair) in [(false, false), (false, true), (true, false)] {
        let db = test_db();
        db.set_merge_conflict_engine_owned(true).unwrap();
        let (product, id) = seed_review_chore(&db, "held repair");
        db.record_merge_intent(&id, PR, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"))
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET reason = 'waiting_for_review_fix',
                 detail = 'The unchanged review-fix push does not resolve the findings; an authored fix or a clean review is required.'
                 WHERE work_item_id = ?1",
                [&id],
            )
            .unwrap();
        set_pr_fields(
            &db,
            &id,
            if conflict { "success" } else { "fail" },
            if conflict { "conflicting" } else { "mergeable" },
        );
        if live_repair {
            insert_repair_attempt(&db, &product, &id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", RUNNING);
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
                rusqlite::params![id, if conflict { "merge_conflict" } else { "ci_failure" }],
            )
            .unwrap();
        let hand_backs = hand_backs(&get_chore(&db, &product, &id));
        assert!(hand_backs.is_empty(), "conflict={conflict}: {hand_backs:?}");
    }
}

#[test]
fn an_abandoned_queue_repair_hands_back_on_every_surface() {
    let hand_backs = surfaces_that_hand_back(
        Case {
            rejection: Rejection::GitHub("failed_checks"),
            mergeable: "mergeable",
            ci: "fail",
            blocked: true,
            attempt: ABANDONED,
        },
        true,
    );
    for surface in ["card:", "popover:", "status reason:", "review section:"] {
        assert!(
            hand_backs.iter().any(|entry| entry.starts_with(surface)),
            "{surface} missing from {hand_backs:?}"
        );
    }
}

#[test]
fn a_repair_that_stopped_in_an_earlier_trunk_episode_does_not_hand_back_the_next() {
    let db = test_db();
    let (product_id, id) = seed_review_chore(&db, "trunk-episodes");
    insert_repair_attempt(&db, &product_id, &id, "trunk:entry@first", FAILED);
    db.connect()
        .unwrap()
        .execute("UPDATE ci_remediations SET created_at = '1'", [])
        .unwrap();
    let intent = db.insert_trunk_merge_intent(trunk_input(&id)).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

    let card = get_chore(&db, &product_id, &id);
    let blocking = card.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));

    db.retire_trunk_merge_intent(&intent.id, crate::merge_intent::TRUNK_INTENT_STATUS_REPAIR_DECLINED)
        .unwrap();
    let card = get_chore(&db, &product_id, &id);
    let blocking = card.merge_blocking_state.as_ref().unwrap();
    assert_eq!(blocking.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
}

/// A declined repair retires the rejected Trunk intent, so the card does not
/// read as a repair in progress. The kill switch keeps the intent active.
#[test]
fn a_declined_trunk_repair_retires_the_intent() {
    use crate::MergeIntentCiFixDecline;

    for engine_owns in [true, false] {
        let db = test_db();
        db.set_merge_conflict_engine_owned(engine_owns).unwrap();
        let (_, id) = seed_review_chore(&db, "trunk-declined");
        let intent = db.insert_trunk_merge_intent(trunk_input(&id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        db.decline_owed_merge_intent_ci_fix(&id, &intent.pr_url, MergeIntentCiFixDecline::EpisodeAlreadyHandled)
            .unwrap();
        assert!(db.get_active_trunk_merge_intent(&id).unwrap().is_some());

        db.decline_owed_merge_intent_ci_fix(&id, &intent.pr_url, MergeIntentCiFixDecline::Suppressed)
            .unwrap();
        let still_active = db.get_active_trunk_merge_intent(&id).unwrap().is_some();
        assert_eq!(still_active, !engine_owns, "engine_owns={engine_owns}");
    }
}

#[path = "merge_queue_stop_attention_tests.rs"]
mod merge_queue_stop_attention_tests;
