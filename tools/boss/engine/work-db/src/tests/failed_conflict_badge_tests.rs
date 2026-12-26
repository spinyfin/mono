//! A merge-conflict attempt that failed leaves its conflict-fix revision
//! parked by the retired-attempt gate, and nothing dispatches it again. The
//! parent card's merge status and its revision status must then agree: the
//! card needs attention, and both name the same single way to resume.

use super::*;
use boss_protocol::{MERGE_BLOCKING_KIND_CONFLICT, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, NEXT_ACTOR_HUMAN};

const PR: &str = "https://github.com/spinyfin/mono/pull/4565";

struct Fixture {
    db: WorkDb,
    product_id: String,
    chore_id: String,
    older_fix_id: String,
    parked_fix_id: String,
}

fn sql(db: &WorkDb, statement: &str, params: impl rusqlite::Params) {
    db.connect().unwrap().execute(statement, params).unwrap();
}

fn parent_card(f: &Fixture) -> Task {
    f.db.get_work_tree(&f.product_id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == f.chore_id)
        .unwrap()
}

/// The reported shape: an earlier conflict repair (now `in_review`) pushed
/// the current head, a review-findings revision is `in_review`, and the
/// newest conflict attempt failed with its revision parked by the engine.
fn failed_attempt_fixture(open_question_on_parked_fix: bool) -> Fixture {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("failed-conflict-badges")).unwrap();
    let product_id = make_revision_product(&db, "failed-conflict-badges");
    let chore_id = make_in_review_chore(&db, &product_id, PR);
    sql(
        &db,
        "UPDATE tasks SET pr_mergeable_state = 'conflicting', ci_required_state = 'success',
                pr_head_sha = 'head-2' WHERE id = ?1",
        [&chore_id],
    );
    db.record_merge_intent(&chore_id, PR, Some("head-2")).unwrap();
    sql(
        &db,
        "UPDATE merge_intents SET created_at = '50' WHERE work_item_id = ?1",
        [&chore_id],
    );

    // Earlier repair: succeeded, its revision rests in review at the head it pushed.
    let older_fix_id = insert_conflict_revision_row(&db, &product_id, &chore_id, "crz_older");
    sql(
        &db,
        "UPDATE tasks SET status = 'in_review', created_at = '100', updated_at = '130' WHERE id = ?1",
        [&older_fix_id],
    );
    sql(
        &db,
        "INSERT INTO work_executions
             (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at, pr_head_after)
         VALUES ('exec_older_fix', ?1, 'revision_implementation', 'completed', 'repo', '110', '120', 'head-2')",
        [&older_fix_id],
    );
    sql(
        &db,
        "INSERT INTO conflict_resolutions
             (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, revision_task_id,
              status, created_at, finished_at, head_sha_after)
         VALUES ('crz_older', ?1, ?2, ?3, 4565, 'feature', 'main', ?4, 'succeeded', '100', '130', 'head-2')",
        rusqlite::params![chore_id, product_id, PR, older_fix_id],
    );
    let review_fix = insert_revision_row(&db, &product_id, &chore_id);
    sql(
        &db,
        "UPDATE tasks SET status = 'in_review', created_via = 'review' WHERE id = ?1",
        [&review_fix],
    );

    // Newest attempt: dispatched, then the worker marked it failed.
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: PR.to_owned(),
            pr_number: 4565,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-2".into()),
            head_sha_before: Some("head-2".into()),
        })
        .unwrap()
        .unwrap();
    let parked_fix_id = insert_conflict_revision_row(&db, &product_id, &chore_id, &attempt.id);
    db.set_conflict_resolution_revision_task_id(&attempt.id, &parked_fix_id)
        .unwrap();
    db.reconcile_product_executions(&product_id).unwrap();
    if open_question_on_parked_fix {
        let question = serde_json::to_string(&boss_protocol::OperatorQuestion {
            text: "Keep both enrollment rules?".into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
            explanation: "Both branches changed the enrollment rules.".into(),
        })
        .unwrap();
        sql(
            &db,
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at)
             VALUES ('q_parked_fix', ?1, ?2, 'open', '1')",
            rusqlite::params![parked_fix_id, question],
        );
    }
    db.mark_conflict_resolution_failed(&attempt.id, "product_decision_required")
        .unwrap()
        .expect("the live attempt flips to failed");
    db.reconcile_product_executions(&product_id).unwrap();
    assert_eq!(task_status(&db, &parked_fix_id), "blocked");

    Fixture {
        db,
        product_id,
        chore_id,
        older_fix_id,
        parked_fix_id,
    }
}

fn assert_badges_agree_on_restart(card: &Task) {
    let start_paths = crate::RETIRED_ATTEMPT_START_PATHS;

    let blocking = card.merge_blocking_state.as_ref().expect("merge badge");
    assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
    assert_eq!(blocking.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    let next_step = blocking.next_step.as_deref().unwrap();
    assert!(
        next_step.contains("request merge to retry the conflict fix"),
        "{next_step}"
    );
    assert!(
        blocking.tooltip.contains("failed: product_decision_required"),
        "{}",
        blocking.tooltip
    );
    assert!(
        blocking.tooltip.contains("Resolve merge conflict against main"),
        "{}",
        blocking.tooltip
    );

    let merge = card.merge_popover_status.as_ref().expect("merge popover");
    assert_eq!(merge.summary, "Merge: conflict fix failed");
    assert_eq!(merge.tone, "attention");
    assert_eq!(
        merge.action.as_deref(),
        Some(boss_protocol::MERGE_POPOVER_ACTION_REQUEST_MERGE)
    );
    assert!(!merge.detail.contains("Boss is fixing"), "{}", merge.detail);
    assert!(
        merge.detail.contains("Request merge to retry the conflict fix"),
        "{}",
        merge.detail
    );
    assert!(!merge.detail.contains(start_paths), "{}", merge.detail);
    assert!(!merge.detail.contains("compare both versions"), "{}", merge.detail);

    let revision = card.in_progress_revision_status.as_ref().expect("revision badge");
    assert_eq!(revision.tone, "attention");
    assert_eq!(revision.summary, "needs attention — fix attempt ended unsuccessfully");
    let revision_detail = revision.detail.as_deref().unwrap();
    assert!(revision_detail.contains(start_paths), "{revision_detail}");
    assert!(
        revision_detail.contains("failed: product_decision_required"),
        "{revision_detail}"
    );

    for text in [merge.detail.as_str(), revision_detail] {
        assert!(!text.contains("question"), "no question is left to answer: {text}");
    }
}

#[test]
fn failed_conflict_attempt_with_parked_revision_needs_attention_on_both_badges() {
    let f = failed_attempt_fixture(false);
    assert_badges_agree_on_restart(&parent_card(&f));

    // A later update to the earlier repair's row does not make that repair
    // the owner of the newer, failed conflict.
    sql(
        &f.db,
        "UPDATE tasks SET updated_at = CAST(strftime('%s','now') AS INTEGER) + 60 WHERE id = ?1",
        [&f.older_fix_id],
    );
    assert_badges_agree_on_restart(&parent_card(&f));
}

/// Parking the revision withdraws a question that was still open on it, so
/// neither badge may offer answering one.
#[test]
fn parked_conflict_fix_does_not_offer_answering_a_withdrawn_question() {
    let f = failed_attempt_fixture(true);
    let status: String =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT status FROM operator_questions WHERE id = 'q_parked_fix'",
                [],
                |r| r.get(0),
            )
            .unwrap();
    assert_eq!(status, "withdrawn");
    assert_badges_agree_on_restart(&parent_card(&f));
}

#[test]
fn restarted_conflict_fix_shows_resolving_on_the_merge_badge() {
    let f = failed_attempt_fixture(false);
    let exec =
        f.db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&f.parked_fix_id)
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    assert_eq!(exec.status, ExecutionStatus::Ready);
    let card = parent_card(&f);
    assert_eq!(
        card.merge_blocking_state.as_ref().unwrap().kind,
        MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
    );
    assert_eq!(card.merge_popover_status.unwrap().summary, "Merge: resolving conflicts");
}

#[test]
fn earlier_repair_restarted_after_the_failed_attempt_owns_the_conflict() {
    let f = failed_attempt_fixture(false);
    sql(
        &f.db,
        "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
         VALUES ('exec_older_restart', ?1, 'revision_implementation', 'running', 'repo',
                 CAST(strftime('%s','now') AS INTEGER) + 60)",
        [&f.older_fix_id],
    );
    let card = parent_card(&f);
    assert_eq!(
        card.merge_blocking_state.as_ref().unwrap().kind,
        MERGE_BLOCKING_KIND_RESOLVING_CONFLICT
    );
}

#[test]
fn a_card_waiting_on_a_failed_conflict_fix_says_to_request_merge_again() {
    let f = failed_attempt_fixture(false);
    let waiting =
        f.db.create_chore(
            CreateChoreInput::builder()
                .product_id(&f.product_id)
                .name("Waits for the conflicted PR")
                .build(),
        )
        .unwrap();
    f.db.add_dependency(AddDependencyInput {
        dependent: waiting.id.clone(),
        prerequisite: f.chore_id.clone(),
        relation: Some("blocks".to_owned()),
    })
    .unwrap();

    let card =
        f.db.get_work_tree(&f.product_id)
            .unwrap()
            .chores
            .into_iter()
            .find(|c| c.id == waiting.id)
            .unwrap();
    let summary = card.blocked_status_summary.expect("blocked summary");
    assert_eq!(
        summary.next_step.as_deref(),
        Some("Your move, on that card: request merge to retry the conflict fix.")
    );
}
