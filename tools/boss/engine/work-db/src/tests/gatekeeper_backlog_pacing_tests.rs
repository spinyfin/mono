//! Pickup-based gatekeeper deadlines, paced follow-up backlog enqueue, and
//! live-event claim priority.

use boss_protocol::{GatekeeperDisposition, GatekeeperEventState, GatekeeperTriggerKind, ProposalKind};

use super::gatekeeper_routing_tests::start_chore_execution;
use crate::gatekeeper::{
    GATEKEEPER_EVALUATION_DEADLINE_SECS, GATEKEEPER_QUEUE_BOUND_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS,
    GatekeeperDeadlineBasis, GatekeeperIngressOutcome,
};
use crate::test_support::{create_test_chore, create_test_product, open_db};
use crate::{ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};

const T0: i64 = 1_000_000;

fn set_event_times(db: &WorkDb, event_id: &str, created_at: i64, started_at: Option<i64>) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET created_at = ?2, started_at = ?3 WHERE id = ?1",
            rusqlite::params![event_id, created_at.to_string(), started_at.map(|s| s.to_string())],
        )
        .unwrap();
}

/// Queue one live `live_blocked` event on a fresh chore.
fn queue_live_event(db: &WorkDb, product_id: &str, name: &str) -> String {
    let chore = create_test_chore(db, product_id.to_owned(), name);
    let exec = start_chore_execution(db, &chore.id);
    match db
        .enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap()
    {
        GatekeeperIngressOutcome::Queued { event_id, .. } => event_id,
        other => panic!("expected a queued live event, got {other:?}"),
    }
}

/// Stage `count` pending follow-up groups (each on its own origin chore, with
/// the triage flag "off" so no event exists yet) and give them strictly
/// increasing creation times. Returns the origin chore ids oldest first.
fn stage_followup_backlog(db: &WorkDb, product_id: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|i| {
            let origin = create_test_chore(db, product_id.to_owned(), format!("Backlog origin {i}"));
            let exec = start_chore_execution(db, &origin.id);
            let payload = serde_json::json!({
                "proposed_name": format!("Follow-up {i}"),
                "proposed_description": "Clean up a helper.",
                "rationale": "Spotted nearby"
            })
            .to_string();
            db.submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &exec,
                    work_item_id: &origin.id,
                    kind: ProposalKind::FollowupTask,
                    payload_json: &payload,
                    idempotency_key: &format!("backlog-{i}"),
                },
                ProposalApplyFlags::default(),
            )
            .unwrap()
            .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE attention_groups SET created_at = ?2
                     WHERE kind = 'followup' AND (association_task_id = ?1 OR source_task_id = ?1)",
                    rusqlite::params![origin.id, (T0 + i as i64).to_string()],
                )
                .unwrap();
            origin.id
        })
        .collect()
}

fn active_followup_count(db: &WorkDb) -> usize {
    db.active_bg_coordinator_events()
        .unwrap()
        .iter()
        .filter(|e| e.trigger_kind == GatekeeperTriggerKind::FollowupProposals)
        .count()
}

#[test]
fn evaluation_deadline_counts_from_pickup_not_enqueue() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let event_id = queue_live_event(&db, &product.id, "Slow pickup");

    // Queued for 5000s (far past the legacy 180s/300s bounds), then picked up.
    set_event_times(&db, &event_id, T0, None);
    db.mark_gatekeeper_event_evaluating(&event_id, Some("tok"))
        .unwrap()
        .unwrap();
    let picked_up = T0 + 5_000;
    set_event_times(&db, &event_id, T0, Some(picked_up));
    // Park the queue bound out of reach so only the evaluation deadline can fire.
    let queue_bound = 1_000_000;

    let before = db
        .promote_overdue_gatekeeper_events_with_basis(
            picked_up + GATEKEEPER_EVALUATION_DEADLINE_SECS - 1,
            GatekeeperDeadlineBasis::Pickup,
            queue_bound,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert!(before.is_empty(), "evaluation clock must start at pickup");
    assert_eq!(
        db.get_gatekeeper_event(&event_id).unwrap().unwrap().state,
        GatekeeperEventState::Evaluating
    );

    let after = db
        .promote_overdue_gatekeeper_events_with_basis(
            picked_up + GATEKEEPER_EVALUATION_DEADLINE_SECS,
            GatekeeperDeadlineBasis::Pickup,
            queue_bound,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].event_id, event_id);
    assert_eq!(after[0].prior_state, GatekeeperEventState::Evaluating);
    assert_eq!(after[0].disposition, GatekeeperDisposition::PassthroughTimeout);
    let event = db.get_gatekeeper_event(&event_id).unwrap().unwrap();
    assert_eq!(event.state, GatekeeperEventState::Passthrough);
    assert_eq!(
        event.decision_summary.as_deref(),
        Some("evaluation deadline elapsed after pickup")
    );
}

#[test]
fn enqueue_basis_still_times_out_from_created_at() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let event_id = queue_live_event(&db, &product.id, "Legacy basis");
    set_event_times(&db, &event_id, T0, None);
    db.mark_gatekeeper_event_evaluating(&event_id, Some("tok"))
        .unwrap()
        .unwrap();
    set_event_times(&db, &event_id, T0, Some(T0 + 5_000));

    let promoted = db
        .promote_overdue_gatekeeper_events_with_basis(
            T0 + GATEKEEPER_EVALUATION_DEADLINE_SECS,
            GatekeeperDeadlineBasis::Enqueue,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(promoted.len(), 1, "the legacy basis keeps counting from enqueue");
}

#[test]
fn queued_event_outlives_legacy_deadline_but_fails_open_at_queue_bound() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let event_id = queue_live_event(&db, &product.id, "Stuck queued");
    set_event_times(&db, &event_id, T0, None);

    for now in [
        T0 + GATEKEEPER_QUEUED_DEADLINE_SECS + 10,
        T0 + GATEKEEPER_EVALUATION_DEADLINE_SECS + 10,
        T0 + GATEKEEPER_QUEUE_BOUND_SECS - 1,
    ] {
        let promoted = db
            .promote_overdue_gatekeeper_events_with_basis(
                now,
                GatekeeperDeadlineBasis::Pickup,
                GATEKEEPER_QUEUE_BOUND_SECS,
                GATEKEEPER_EVALUATION_DEADLINE_SECS,
            )
            .unwrap();
        assert!(promoted.is_empty(), "queued event must survive until the queue bound");
    }

    let promoted = db
        .promote_overdue_gatekeeper_events_with_basis(
            T0 + GATEKEEPER_QUEUE_BOUND_SECS,
            GatekeeperDeadlineBasis::Pickup,
            GATEKEEPER_QUEUE_BOUND_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].prior_state, GatekeeperEventState::Queued);
    assert_eq!(promoted[0].disposition, GatekeeperDisposition::PassthroughTimeout);
    assert_eq!(
        db.get_gatekeeper_event(&event_id)
            .unwrap()
            .unwrap()
            .decision_summary
            .as_deref(),
        Some("queue bound elapsed before pickup")
    );
}

#[test]
fn requeued_event_is_bounded_by_queue_bound_from_enqueue() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let event_id = queue_live_event(&db, &product.id, "Requeued");
    set_event_times(&db, &event_id, T0, None);
    db.mark_gatekeeper_event_evaluating(&event_id, Some("tok"))
        .unwrap()
        .unwrap();
    db.requeue_evaluating_gatekeeper_event(&event_id, "session ended")
        .unwrap()
        .unwrap();
    set_event_times(&db, &event_id, T0, None);

    let early = db
        .promote_overdue_gatekeeper_events_with_basis(
            T0 + GATEKEEPER_QUEUE_BOUND_SECS - 1,
            GatekeeperDeadlineBasis::Pickup,
            GATEKEEPER_QUEUE_BOUND_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert!(early.is_empty());
    let late = db
        .promote_overdue_gatekeeper_events_with_basis(
            T0 + GATEKEEPER_QUEUE_BOUND_SECS,
            GatekeeperDeadlineBasis::Pickup,
            GATEKEEPER_QUEUE_BOUND_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(late.len(), 1);
}

#[test]
fn backlog_is_enqueued_in_bounded_batches_oldest_first() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let origins = stage_followup_backlog(&db, &product.id, 10);
    let max_active = 3;

    let first = db.enqueue_pending_followup_batches(max_active).unwrap();
    assert_eq!(first.enqueued.len(), 3);
    assert_eq!((first.active, first.remaining), (3, 7));

    // At capacity: nothing more is enqueued until events resolve.
    let idle = db.enqueue_pending_followup_batches(max_active).unwrap();
    assert!(idle.enqueued.is_empty());
    assert_eq!((idle.active, idle.remaining), (3, 7));

    let mut enqueued_ids = first.enqueued.clone();
    let mut passes = 0;
    while enqueued_ids.len() < origins.len() {
        passes += 1;
        assert!(passes < 20, "backlog failed to drain");
        // The coordinator finishes the oldest active event.
        let oldest = db.active_bg_coordinator_events().unwrap()[0].id.clone();
        db.mark_gatekeeper_event_resolved(&oldest, GatekeeperDisposition::Answered, Some("done"), None)
            .unwrap()
            .unwrap();
        let progress = db.enqueue_pending_followup_batches(max_active).unwrap();
        assert!(progress.active <= max_active);
        assert_eq!(active_followup_count(&db), progress.active);
        enqueued_ids.extend(progress.enqueued);
    }
    let order: Vec<String> = enqueued_ids
        .iter()
        .map(|id| db.get_gatekeeper_event(id).unwrap().unwrap().work_item_id)
        .collect();
    assert_eq!(order, origins, "groups must be enqueued oldest first");

    let done = db.enqueue_pending_followup_batches(max_active).unwrap();
    assert!(done.enqueued.is_empty());
    assert_eq!(done.remaining, 0, "every group was enqueued exactly once");
}

#[test]
fn live_events_are_claimed_ahead_of_a_followup_backlog() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    stage_followup_backlog(&db, &product.id, 6);
    let backlog = db.enqueue_pending_followup_batches(4).unwrap();
    assert_eq!(backlog.enqueued.len(), 4);
    for (i, id) in backlog.enqueued.iter().enumerate() {
        set_event_times(&db, id, T0 + i as i64, None);
    }

    // A live event arrives after the backlog: pacing never gates live ingress.
    let live = queue_live_event(&db, &product.id, "Live worker block");
    set_event_times(&db, &live, T0 + 100, None);

    let order = db.active_bg_coordinator_events().unwrap();
    assert_eq!(order.len(), 5);
    assert_eq!(
        order[0].id, live,
        "the live event is claimed before any follow-up event"
    );
    assert!(
        order[1..]
            .iter()
            .all(|e| e.trigger_kind == GatekeeperTriggerKind::FollowupProposals)
    );
    let created: Vec<i64> = order[1..].iter().map(|e| e.created_at.parse().unwrap()).collect();
    assert!(created.windows(2).all(|w| w[0] <= w[1]), "follow-ups stay oldest first");
}
