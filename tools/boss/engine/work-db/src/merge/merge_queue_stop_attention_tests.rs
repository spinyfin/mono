//! The engine-filed attentions that stop a queue CI repair, and the rejection
//! episode each one belongs to.

use super::*;
use boss_engine_storage_values::attention_kinds::{
    QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND, TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND,
};

const KINDS: [&str; 2] = [
    TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND,
    QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND,
];

fn execute(db: &WorkDb, sql: &str) {
    db.connect().unwrap().execute(sql, []).unwrap();
}

/// File `kind` as though it was last raised at epoch second `at`.
fn raise_at(db: &WorkDb, id: &str, kind: &str, at: i64) {
    db.upsert_work_item_attention(id, kind, "Stalled", "Nothing is fixing it")
        .unwrap();
    execute(
        db,
        &format!("UPDATE work_attention_items SET created_at = '{at}', last_raised_at = '{at}'"),
    );
}

/// A review chore with failing checks, engine-owned conflicts and `kind`'s name.
fn seed_failing(kind: &str) -> (WorkDb, String, String) {
    let db = test_db();
    db.set_merge_conflict_engine_owned(true).unwrap();
    let (product_id, id) = seed_review_chore(&db, kind);
    set_pr_fields(&db, &id, "fail", "mergeable");
    execute(
        &db,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure'",
    );
    (db, product_id, id)
}

fn reject_in_trunk(db: &WorkDb, id: &str) {
    let intent = db.insert_trunk_merge_intent(trunk_input(id)).unwrap().unwrap();
    db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();
}

fn assert_boss_owns(db: &WorkDb, product_id: &str, id: &str, context: &str) {
    let task = get_chore(db, product_id, id);
    let actor = task.merge_blocking_state.as_ref().and_then(|s| s.next_actor.as_deref());
    assert_eq!(actor, Some(NEXT_ACTOR_BOSS), "{context}");
    assert_eq!(hand_backs(&task), Vec::<String>::new(), "{context}");
}

fn assert_hands_back(db: &WorkDb, product_id: &str, id: &str, context: &str) {
    let found = hand_backs(&get_chore(db, product_id, id));
    for surface in ["card:", "popover:", "status reason:"] {
        assert!(
            found.iter().any(|entry| entry.starts_with(surface)),
            "{surface} missing {context}: {found:?}"
        );
    }
}

/// A failed Trunk intent with no live repair attempt hands back on every
/// surface once Boss files the stalled-resubmit or queue-CI-contract-error
/// attention. A live repair still takes precedence.
#[test]
fn stalled_trunk_rejection_and_contract_error_hand_back_on_every_surface() {
    for kind in KINDS {
        let (db, product_id, id) = seed_failing(kind);
        reject_in_trunk(&db, &id);
        assert_boss_owns(&db, &product_id, &id, &format!("before {kind}"));

        db.upsert_work_item_attention(&id, kind, "Stalled", "Nothing is fixing it")
            .unwrap();
        assert_hands_back(&db, &product_id, &id, &format!("after {kind}"));

        insert_repair_attempt(&db, &product_id, &id, "trunk:entry@live", RUNNING);
        assert_boss_owns(&db, &product_id, &id, &format!("live attempt after {kind}"));
    }
}

#[test]
fn an_attention_from_an_earlier_episode_does_not_stop_a_new_trunk_rejection() {
    for kind in KINDS {
        let (db, product_id, id) = seed_failing(kind);
        raise_at(&db, &id, kind, 1);
        reject_in_trunk(&db, &id);
        assert_boss_owns(&db, &product_id, &id, kind);

        // Raised again for this rejection, it stops it.
        db.upsert_work_item_attention(&id, kind, "Stalled", "Nothing is fixing it")
            .unwrap();
        assert_hands_back(&db, &product_id, &id, kind);
    }
}

#[test]
fn an_attention_from_an_earlier_episode_does_not_stop_a_new_github_dequeue() {
    for kind in KINDS {
        let (db, product_id, id) = seed_failing(kind);
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.record_merge_intent(&id, PR, Some(head)).unwrap();
        // The request predates the attention, so only the dequeue is newer.
        execute(&db, "UPDATE merge_intents SET created_at = '1'");
        raise_at(&db, &id, kind, 2);
        let at = crate::now_string().parse::<i64>().unwrap();
        db.note_merge_intent_left_queue_at_head(&id, PR, "failed_checks", at, Some(head))
            .unwrap();
        assert_boss_owns(&db, &product_id, &id, kind);
    }
}

/// The rejection still stands between a successful repair and the resubmit.
#[test]
fn a_later_repair_attempt_retires_the_attention() {
    for kind in KINDS {
        let (db, product_id, id) = seed_failing(kind);
        reject_in_trunk(&db, &id);
        execute(
            &db,
            "UPDATE trunk_merge_intents SET created_at = '1', last_trunk_state_at = '1'",
        );
        raise_at(&db, &id, kind, 2);
        assert_hands_back(&db, &product_id, &id, kind);

        insert_repair_attempt(&db, &product_id, &id, "trunk:entry@repaired", Some(("succeeded", None)));
        assert_boss_owns(&db, &product_id, &id, kind);
    }
}
