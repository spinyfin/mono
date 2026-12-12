//! Owner-pending digest count: only items still waiting on the owner.

use super::gatekeeper_routing_tests::{sample_question, start_chore_execution, submit_run_done_question};
use crate::WorkDb;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_test_chore, create_test_product, open_db};
use boss_protocol::{GatekeeperDisposition, GatekeeperResolution, GatekeeperTriggerKind, OperatorAnswer};

fn binding(event_id: &str) -> GatekeeperBinding {
    GatekeeperBinding {
        event_id: event_id.to_owned(),
        spawn_token: "session".into(),
    }
}

fn enqueue_question(db: &WorkDb, name: &str, key: &str) -> (String, String) {
    let product = create_test_product(db);
    let chore = create_test_chore(db, product.id, name);
    let exec_id = start_chore_execution(db, &chore.id);
    let question = sample_question(&format!("Approve {name}?"));
    submit_run_done_question(db, &exec_id, &chore.id, &question, true, key);
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    (chore.id, event.id)
}

#[test]
fn digest_owner_pending_count_excludes_resolved_and_counts_unanswered_owner_work() {
    let (_dir, db) = open_db();

    let only_resolved = {
        let (_chore, event_id) = enqueue_question(&db, "Answered by coordinator", "ans-1");
        db.resolve_gatekeeper_event(
            &binding(&event_id),
            "Answered from stored context",
            GatekeeperResolution::Answer {
                answer: Some(OperatorAnswer::YesNo { value: true }),
            },
        )
        .unwrap();
        db.gatekeeper_digest(None, 20).unwrap()
    };
    assert_eq!(only_resolved.events.len(), 1);
    assert_eq!(
        only_resolved.events[0].event.disposition,
        Some(GatekeeperDisposition::Answered)
    );
    assert_eq!(
        only_resolved.owner_pending_count, 0,
        "coordinator-answered events must not badge"
    );

    let (forwarded_chore, forwarded_event) = enqueue_question(&db, "Forwarded to owner", "fwd-1");
    let question = sample_question("Approve Forwarded to owner?");
    db.resolve_gatekeeper_event(
        &binding(&forwarded_event),
        "Rewrote for the owner",
        GatekeeperResolution::Forward {
            text: question.text.clone(),
            explanation: question.explanation.clone(),
        },
    )
    .unwrap();
    let with_forward = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(with_forward.owner_pending_count, 1);
    assert!(
        with_forward.events.len() >= 2,
        "resolved activity stays in the digest: {}",
        with_forward.events.len()
    );

    let product = create_test_product(&db);
    let queued_chore = create_test_chore(&db, product.id, "Still queued");
    let queued_exec = start_chore_execution(&db, &queued_chore.id);
    db.enqueue_gatekeeper_live_signal(&queued_exec, GatekeeperTriggerKind::LiveBlocked, "needs help")
        .unwrap();
    let with_unresolved = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(with_unresolved.owner_pending_count, 2);

    let truncated = db.gatekeeper_digest(None, 1).unwrap();
    assert_eq!(truncated.events.len(), 1);
    assert_eq!(
        truncated.owner_pending_count, 2,
        "owner-pending count is independent of the digest event limit"
    );

    let open = db.list_operator_questions(&forwarded_chore).unwrap();
    assert_eq!(open.len(), 1);
    db.answer_operator_question(&open[0].question.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    let after_answer = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(after_answer.owner_pending_count, 1);
    assert!(
        after_answer
            .events
            .iter()
            .any(|detail| detail.event.id == forwarded_event),
        "answered forwarded cards remain browsable in the digest"
    );
}
