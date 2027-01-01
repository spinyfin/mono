//! The archive cause the answer and dismiss writers record on question-only
//! cards, which the Activity feed reads to replace the archive entry.

use std::collections::BTreeMap;

use boss_engine_storage_values::work_item_history::{
    QUESTION_CARD_ARCHIVE_ANSWERED_CAUSE, QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE, SCOPE_GATE_CHOICE_OUT_OF_SCOPE,
};
use boss_protocol::OperatorAnswer;

use super::*;
use crate::merge_intent_decision::MergeDecisionCause;
use crate::test_support::{create_test_chore_manual, create_test_product, open_db};

const PR: &str = "https://github.com/example/repo/pull/42";
const HEAD: &str = "head-sha";

fn in_review_chore(db: &WorkDb) -> Task {
    let product = create_test_product(db);
    let id = create_test_chore_manual(db, product.id, "Card owner").id;
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
        params![id, PR],
    )
    .unwrap();
    query_task(&conn, &id).unwrap().unwrap()
}

/// `(reason_code, basis)` of the ledger row that archived `card`.
fn archive_cause(db: &WorkDb, card: &str) -> (String, String) {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT reason_code, basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' AND new_value = 'archived'",
            [card],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

#[test]
fn answering_a_scope_gate_card_records_the_answered_cause() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let finding = boss_pr_review::ConsolidatedFinding::builder()
        .id("C1")
        .severity(boss_pr_review::ReviewFindingSeverity::High)
        .category(boss_pr_review::ReviewFindingCategory::Correctness)
        .confidence(boss_pr_review::ReviewFindingConfidence::High)
        .file("src/lib.rs")
        .title("Unrequested behaviour")
        .detail("Adds behaviour the brief did not ask for")
        .sources(vec!["claude-1".to_owned()])
        .scope_expanding(true)
        .scope_reason("new behaviour")
        .build();
    let card = db
        .test_raise_review_scope_gate_decision(&root, &root.id, "prop_scope", 42, PR, &[finding])
        .unwrap();

    db.answer_operator_question_from(
        &card.id,
        OperatorAnswer::PerItemChoice {
            choices: BTreeMap::from([("C1".to_owned(), SCOPE_GATE_CHOICE_OUT_OF_SCOPE.to_owned())]),
        },
        &FakePrStateChecker::always(crate::PrOpenState::Open),
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        Some("rpc:answer"),
        false,
    )
    .unwrap();

    assert_eq!(
        archive_cause(&db, &card.id),
        (
            QUESTION_CARD_ARCHIVE_ANSWERED_CAUSE.to_owned(),
            format!("{QUESTION_CARD_ARCHIVE_ANSWERED_CAUSE} rpc:answer"),
        )
    );
}

#[test]
fn dismissing_a_merge_intent_card_records_the_withdrawn_cause() {
    let (_dir, db) = open_db();
    let root = in_review_chore(&db);
    let intent = db.record_merge_intent(&root.id, PR, Some(HEAD)).unwrap();
    assert!(
        db.hold_merge_intent_for_owner_decision(
            &intent.id,
            Some(HEAD),
            MergeDecisionCause::ApprovedHeadUnrecorded,
            "The original approval is unavailable.",
            false,
        )
        .unwrap()
    );
    let card: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM tasks WHERE created_via LIKE 'merge_intent:decision:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    db.dismiss_operator_question_from(
        &card,
        None,
        None,
        boss_protocol::LAST_STATUS_ACTOR_HUMAN,
        Some("rpc:dismiss_question"),
    )
    .unwrap();

    assert_eq!(
        archive_cause(&db, &card),
        (
            QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE.to_owned(),
            format!("{QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE} rpc:dismiss_question"),
        )
    );
}
