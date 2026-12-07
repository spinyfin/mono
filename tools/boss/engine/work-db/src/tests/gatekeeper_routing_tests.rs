//! End-to-end storage, migration, trigger, hold, loop-cap, storm-cap, and
//! fail-open passthrough tests for the background coordinator gatekeeper.

use boss_protocol::{
    BLOCKED_REASON_AWAITING_GATEKEEPER, BlockedProposalPayload, EffortEscalationProposalPayload, EffortLevel,
    FollowupTaskProposalPayload, GATEKEEPER_STORM_WINDOW_SECS, GatekeeperActionKind, GatekeeperDisposition,
    GatekeeperEventState, GatekeeperTriggerKind, OperatorAnswer, OperatorAnswerType, OperatorQuestion,
    OperatorQuestionProvenanceOrigin, OperatorQuestionStatus, ProposalKind, ProposalState, RunDoneOutcome,
    RunDoneProposalPayload, Task, TaskStatus, WorkItem, WorkerFailureBasis,
};
use rusqlite::{Connection, params};

use crate::exec_status_helpers::task_accepts_execution;
use crate::gatekeeper::{
    GATEKEEPER_EVALUATION_DEADLINE_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS, GatekeeperIngressOutcome,
    GatekeeperSessionEndOutcome, MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS, MAX_GATEKEEPER_EVALUATION_ATTEMPTS,
    MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR, MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION,
    consecutive_autonomous_resolutions_in_tx, count_item_events_in_window_in_tx,
    live_gatekeeper_turns_for_execution_in_tx, task_description_sha256,
};
use crate::pr_state::{FakePrStateChecker, PrOpenState};
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::{CreateRevisionInput, ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};

pub(super) fn sample_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nWorker hit an ambiguity.\nYes:\nTake option A.\nNo:\nTake option B.\nRecommendation:\nI recommend Yes because it is safer.".to_owned(),
    }
}

pub(super) fn load_task(db: &WorkDb, id: &str) -> Task {
    crate::query_ensure::query_task(&db.connect().unwrap(), id)
        .unwrap()
        .unwrap()
}

pub(super) fn start_chore_execution(db: &WorkDb, chore_id: &str) -> String {
    let exec = create_ready_chore_execution(db, chore_id.to_owned());
    db.start_execution_run(&exec.id, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    exec.id
}

pub(super) fn submit_run_done_question(
    db: &WorkDb,
    exec_id: &str,
    chore_id: &str,
    question: &OperatorQuestion,
    background_coordinator: bool,
    key: &str,
) {
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Blocked on decision".to_owned(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: exec_id,
                work_item_id: chore_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: key,
            },
            ProposalApplyFlags {
                pr_created_proposals_seam: false,
                background_coordinator,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(outcome.proposal.state, ProposalState::Applied);
}

#[test]
fn flag_off_preserves_direct_open_question_and_bare_blocked_parity() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // 1. Worker question with flag OFF -> opens immediately, no gatekeeper_events.
    let chore_q = create_test_chore(&db, product.id.clone(), "Flag-off question");
    let exec_q = start_chore_execution(&db, &chore_q.id);
    let q = sample_question("Approve switching the config default?");
    submit_run_done_question(&db, &exec_q, &chore_q.id, &q, false, "done-off-q");
    db.record_worker_awaiting_operator_answer(&exec_q, "blocked", &q)
        .unwrap()
        .unwrap();

    let task_q = load_task(&db, &chore_q.id);
    assert_eq!(task_q.status, TaskStatus::Blocked);
    assert_eq!(task_q.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view = task_q.operator_question.expect("card visible immediately");
    assert!(view.provenance.is_none(), "flag-off cards must carry no provenance");
    assert!(db.list_gatekeeper_events_for_item(&chore_q.id).unwrap().is_empty());

    // 2. Bare declared_blocked with flag OFF -> worker_failed, no gatekeeper_events.
    let chore_b = create_test_chore(&db, product.id.clone(), "Flag-off bare blocked");
    let exec_b = start_chore_execution(&db, &chore_b.id);
    db.record_worker_failure_with_gatekeeper(&exec_b, "stuck", WorkerFailureBasis::DeclaredBlocked, false)
        .unwrap()
        .unwrap();
    let task_b = load_task(&db, &chore_b.id);
    assert_eq!(task_b.blocked_reason.as_deref(), Some("worker_failed"));
    assert!(db.list_gatekeeper_events_for_item(&chore_b.id).unwrap().is_empty());

    // 3. Live blocked proposal with flag OFF -> attention only, no gatekeeper_events.
    let chore_l = create_test_chore(&db, product.id, "Flag-off live signal");
    let exec_l = start_chore_execution(&db, &chore_l.id);
    let blocked_payload = serde_json::to_string(&BlockedProposalPayload {
        reason: "Need staging token".to_owned(),
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &exec_l,
            work_item_id: &chore_l.id,
            kind: ProposalKind::Blocked,
            payload_json: &blocked_payload,
            idempotency_key: "blk-off-1",
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: false,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(db.list_gatekeeper_events_for_item(&chore_l.id).unwrap().is_empty());
}

#[test]
fn flag_on_routes_question_to_pending_gatekeeper_holds_dispatch_and_progression_and_fails_open() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Gatekeeper routed question");
    let expected_sha = task_description_sha256(&chore.description);
    let exec_id = start_chore_execution(&db, &chore.id);
    let q = sample_question("Should we split this into two PRs?");

    submit_run_done_question(&db, &exec_id, &chore.id, &q, true, "done-on-1");
    let completion = db
        .record_worker_awaiting_operator_answer(&exec_id, "worker blocked", &q)
        .unwrap()
        .unwrap();
    assert!(completion.attentions.is_empty());

    // Task is held in awaiting_gatekeeper and invisible on open_operator_questions.
    let task = load_task(&db, &chore.id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some(BLOCKED_REASON_AWAITING_GATEKEEPER));
    assert!(
        task.operator_question.is_none(),
        "pending_gatekeeper must not project into open_operator_questions"
    );
    assert!(
        !task_accepts_execution(&task),
        "awaiting_gatekeeper must hold auto-dispatch"
    );

    // Progression candidate clause view must classify the item as human_held (ineligible).
    let eligible: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT c1_eligible FROM progression_candidate_clauses WHERE work_item_id = ?1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(eligible, 0, "awaiting_gatekeeper must be excluded from progression");

    let questions = db.list_operator_questions(&chore.id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, OperatorQuestionStatus::PendingGatekeeper);
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::OperatorQuestion);
    assert_eq!(event.state, GatekeeperEventState::Queued);
    assert_eq!(event.task_description_sha256, expected_sha);
    assert_eq!(questions[0].gatekeeper_event_id.as_deref(), Some(event.id.as_str()));

    // Mutate question_json as if a partial rewrite happened; timeout passthrough must restore original_question_json.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET question_json = '{\"text\":\"corrupted\",\"answer_type\":{\"kind\":\"yes_no\"},\"explanation\":\"bad\"}' WHERE id = ?1",
            [&questions[0].question.id],
        )
        .unwrap();

    // Promote via timeout sweep DB method -> atomically restores original_question_json and opens card.
    let created: i64 = event.created_at.parse().unwrap();
    let promoted = db
        .promote_overdue_gatekeeper_events(
            created + GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].disposition, GatekeeperDisposition::PassthroughTimeout);

    let after = load_task(&db, &chore.id);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view = after.operator_question.expect("promoted card must be open");
    assert_eq!(view.text, q.text, "passthrough must restore original_question_json");
    let prov = view.provenance.expect("provenance must be present");
    assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::PassthroughTimeout);
    assert_eq!(prov.original_question.unwrap().text, q.text);
}

#[test]
fn unparkable_question_is_withdrawn_and_preserved_in_attention_immediately() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "In-review parent");
    let exec_id = start_chore_execution(&db, &chore.id);
    // Move task to in_review so it is unparkable (like a helper run on an open PR).
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id = ?1",
            [&chore.id],
        )
        .unwrap();

    let q = sample_question("Should helper retry after rebase conflict?");
    submit_run_done_question(&db, &exec_id, &chore.id, &q, true, "done-unparkable-1");
    let completion = db
        .record_worker_awaiting_operator_answer(&exec_id, "blocked", &q)
        .unwrap()
        .unwrap();
    assert!(completion.attentions.is_empty());
    assert_eq!(
        db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
            .unwrap()
            .len(),
        1
    );
    assert!(db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().is_none());
    let event = db.list_gatekeeper_events_for_item(&chore.id).unwrap().remove(0);
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::UnparkableQuestion);
    assert_eq!(event.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
    assert_eq!(
        event.decision_summary.as_deref(),
        Some("question withdrawn: task_not_parkable")
    );
    assert!(event.operator_question_id.is_some());
    assert!(
        db.promote_overdue_gatekeeper_events(i64::MAX / 2, 180, 300)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn bare_declared_blocked_routes_through_gatekeeper_and_materializes_card_on_passthrough() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Bare declared blocked");
    let exec_id = start_chore_execution(&db, &chore.id);

    db.record_worker_failure_with_gatekeeper(&exec_id, "missing fixture", WorkerFailureBasis::DeclaredBlocked, true)
        .unwrap()
        .unwrap();
    let task = load_task(&db, &chore.id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some(BLOCKED_REASON_AWAITING_GATEKEEPER));

    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::DeclaredBlocked);

    let promoted = db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    assert_eq!(promoted.len(), 1);
    let after = load_task(&db, &chore.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = after
        .operator_question
        .expect("declared_blocked passthrough must yield a visible card");
    assert!(card.explanation.contains("missing fixture"), "{}", card.explanation);
    assert_eq!(
        card.provenance.as_deref().map(|p| p.origin),
        Some(OperatorQuestionProvenanceOrigin::PassthroughUnavailable)
    );
    let ev_after = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(ev_after.result_question_id.as_deref(), Some(card.id.as_str()));
}

#[test]
fn live_signals_enqueue_up_to_per_execution_cap_without_dropping_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Live signals");
    let exec_id = start_chore_execution(&db, &chore.id);

    // 1st live signal (effort_escalation) -> queued.
    let esc_payload = serde_json::to_string(&EffortEscalationProposalPayload {
        requested_level: EffortLevel::Large,
        reason: "Multi-subsystem race".to_owned(),
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &exec_id,
            work_item_id: &chore.id,
            kind: ProposalKind::EffortEscalation,
            payload_json: &esc_payload,
            idempotency_key: "esc-1",
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let ev1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(ev1.trigger_kind, GatekeeperTriggerKind::EffortEscalation);
    db.mark_gatekeeper_event_resolved(&ev1.id, GatekeeperDisposition::Answered, Some("raised effort"), None)
        .unwrap();

    // 2nd live signal (blocked) -> queued.
    let blk_payload = serde_json::to_string(&BlockedProposalPayload {
        reason: "Waiting on schema clarification".to_owned(),
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &exec_id,
            work_item_id: &chore.id,
            kind: ProposalKind::Blocked,
            payload_json: &blk_payload,
            idempotency_key: "blk-2",
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: true,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap();
    let ev2 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(ev2.trigger_kind, GatekeeperTriggerKind::LiveBlocked);
    db.mark_gatekeeper_event_resolved(&ev2.id, GatekeeperDisposition::Answered, Some("clarified"), None)
        .unwrap();

    // 3rd live signal in the same execution hits MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION (2).
    assert_eq!(MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION, 2);
    let outcome = db
        .enqueue_gatekeeper_live_signal(&exec_id, GatekeeperTriggerKind::LiveBlocked, &blk_payload)
        .unwrap();
    assert_eq!(outcome, GatekeeperIngressOutcome::LiveSignalCapped);
    assert_eq!(db.list_gatekeeper_events_for_item(&chore.id).unwrap().len(), 2);
}

#[test]
fn loop_cap_and_storm_cap_fail_open_directly_to_open_human_cards() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // --- Loop cap (MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS = 2) ---
    let chore_loop = create_test_chore(&db, product.id.clone(), "Loop cap test");
    for i in 0..MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
        let exec = start_chore_execution(&db, &chore_loop.id);
        let q = sample_question(&format!("Bounce {i}?"));
        submit_run_done_question(&db, &exec, &chore_loop.id, &q, true, &format!("loop-{i}"));
        let ev = db
            .get_active_gatekeeper_event_for_item(&chore_loop.id)
            .unwrap()
            .unwrap();
        let disposition = if i % 2 == 0 {
            GatekeeperDisposition::PushedBack
        } else {
            GatekeeperDisposition::ReBriefed
        };
        db.mark_gatekeeper_event_resolved(&ev.id, disposition, Some("autonomous"), None)
            .unwrap();
        // Withdraw pending question and finish execution as failed so the next run starts cleanly.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'pushed_back' WHERE work_item_id = ?1 AND status = 'pending_gatekeeper'",
                [&chore_loop.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&exec])
            .unwrap();
    }
    assert!(db.is_gatekeeper_loop_capped(&chore_loop.id).unwrap());

    // The third question exceeds the autonomous-resolution cap and fails open.
    let exec_3 = start_chore_execution(&db, &chore_loop.id);
    let q3 = sample_question("Third consecutive question?");
    submit_run_done_question(&db, &exec_3, &chore_loop.id, &q3, true, "loop-3");
    db.record_worker_awaiting_operator_answer(&exec_3, "blocked", &q3)
        .unwrap()
        .unwrap();

    let task_loop = load_task(&db, &chore_loop.id);
    assert_eq!(task_loop.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view = task_loop
        .operator_question
        .expect("loop cap must open card immediately");
    assert_eq!(
        view.provenance.unwrap().origin,
        OperatorQuestionProvenanceOrigin::PassthroughLoopCap
    );

    // --- Storm cap (MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR = 4) ---
    let chore_storm = create_test_chore(&db, product.id, "Storm cap test");
    for i in 0..MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR {
        let exec = start_chore_execution(&db, &chore_storm.id);
        let q = sample_question(&format!("Storm {i}?"));
        submit_run_done_question(&db, &exec, &chore_storm.id, &q, true, &format!("storm-{i}"));
        let ev = db
            .get_active_gatekeeper_event_for_item(&chore_storm.id)
            .unwrap()
            .unwrap();
        // Forwarding resets the autonomous streak, isolating the storm-cap behavior.
        db.mark_gatekeeper_event_resolved(&ev.id, GatekeeperDisposition::Forwarded, Some("forwarded"), None)
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'reset' WHERE work_item_id = ?1 AND status IN ('pending_gatekeeper', 'open')",
                [&chore_storm.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE work_executions SET status = 'failed' WHERE id = ?1", [&exec])
            .unwrap();
    }

    // The fifth event exceeds the hourly cap and fails open.
    let exec_5 = start_chore_execution(&db, &chore_storm.id);
    let q5 = sample_question("Fifth question in an hour?");
    submit_run_done_question(&db, &exec_5, &chore_storm.id, &q5, true, "storm-5");
    db.record_worker_awaiting_operator_answer(&exec_5, "blocked", &q5)
        .unwrap()
        .unwrap();

    let task_storm = load_task(&db, &chore_storm.id);
    assert_eq!(task_storm.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let view_storm = task_storm
        .operator_question
        .expect("storm cap must open card immediately");
    assert_eq!(
        view_storm.provenance.unwrap().origin,
        OperatorQuestionProvenanceOrigin::PassthroughRateLimit
    );
}

#[test]
fn task_override_trigger_supersedes_active_gatekeeper_event_and_withdraws_pending_question() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Human override test");
    let exec = start_chore_execution(&db, &chore.id);
    let q = sample_question("Wait for gatekeeper?");
    submit_run_done_question(&db, &exec, &chore.id, &q, true, "override-1");
    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
        .unwrap()
        .unwrap();

    let ev = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    // Record an action audit row to verify gatekeeper_actions persistence too.
    let action = db
        .record_gatekeeper_action(
            &ev.id,
            GatekeeperActionKind::UpdateBrief,
            &chore.id,
            r#"{"diff":"added note"}"#,
        )
        .unwrap();
    assert_eq!(db.list_gatekeeper_actions_for_event(&ev.id).unwrap(), vec![action]);

    // An explicit human move withdraws the question and cancels evaluation.
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "task_update",
        "human",
        "UPDATE tasks SET status = 'todo', blocked_reason = NULL WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();

    let ev_after = db.get_gatekeeper_event(&ev.id).unwrap().unwrap();
    assert_eq!(ev_after.state, GatekeeperEventState::Resolved);
    assert_eq!(ev_after.disposition, Some(GatekeeperDisposition::SupersededByOperator));
    assert!(ev_after.resolved_at.is_some());

    let questions = db.list_operator_questions(&chore.id).unwrap();
    assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(questions[0].withdrawn_reason.as_deref(), Some("status_edited"));
}

#[test]
fn coordinator_raised_card_supports_null_execution_and_proposal_ids() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Shared prerequisite chore");
    let now = crate::now_string();
    let q = sample_question("Rotate the expired remote build host token?");
    let q_json = serde_json::to_string(&q).unwrap();

    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO gatekeeper_events (
            id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
            task_snapshot_updated_at, task_description_sha256, state, disposition, decision_summary,
            result_question_id, created_at, resolved_at
         ) VALUES ('gk_raised_1', ?1, ?2, 'exec_origin', 'operator_question', '{}', ?3, 'sha', 'resolved',
                   'raised_card', 'Shared host token expired across 2 workers', 'oq_raised_1', ?3, ?3)",
        params![chore.id, product.id, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions (
            id, work_item_id, execution_id, proposal_id, question_json, original_question_json,
            gatekeeper_event_id, complete_item_on_yes, status, created_at
         ) VALUES ('oq_raised_1', ?1, NULL, NULL, ?2, ?2, 'gk_raised_1', 1, 'open', ?3)",
        params![chore.id, q_json, now],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();
    drop(conn);

    // Projects cleanly through open_operator_questions with empty execution_id and raised_by_coordinator provenance.
    let task = load_task(&db, &chore.id);
    let view = task.operator_question.expect("coordinator-raised card must project");
    assert_eq!(view.execution_id, "");
    let prov = view.provenance.expect("provenance must project");
    assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::RaisedByCoordinator);
    assert_eq!(
        prov.decision_summary.as_deref(),
        Some("Shared host token expired across 2 workers")
    );

    // list_operator_questions reads nullable execution_id and complete_item_on_yes cleanly.
    let records = db.list_operator_questions(&chore.id).unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].complete_item_on_yes);
    assert_eq!(records[0].gatekeeper_event_id.as_deref(), Some("gk_raised_1"));

    let linked = create_test_chore(&db, product.id.clone(), "Unfinished linked implementation");
    let linked_exec = start_chore_execution(&db, &linked.id);
    // Existing persisted links must remain safe even though new action-bearing cards cannot share.
    crate::question_dedup::link_to_existing_question(
        &db.connect().unwrap(),
        "oq_raised_1",
        &linked.id,
        &linked_exec,
        "old_proposal",
        &q,
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
            [&linked.id],
        )
        .unwrap();
    let linked_task = load_task(&db, &linked.id);
    assert!(
        crate::question_dedup::find_matching_open_question(
            &db.connect().unwrap(),
            &linked_task,
            &q,
            &serde_json::json!({}),
        )
        .unwrap()
        .is_none()
    );

    // Answering the coordinator-raised card with NULL proposal_id succeeds without SQL null error.
    let answered = db
        .answer_operator_question("oq_raised_1", OperatorAnswer::YesNo { value: true })
        .unwrap();
    let (WorkItem::Task(answered_task) | WorkItem::Chore(answered_task)) = answered.item else {
        panic!("expected task or chore item, got {:?}", answered.item);
    };
    assert_eq!(answered_task.id, chore.id);
    assert_eq!(answered_task.status, TaskStatus::Done);
    assert!(answered.minted_execution, "the unfinished linked asker resumes");
    let canonical_executions: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_executions WHERE work_item_id = ?1",
            [&chore.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(canonical_executions, 0, "the prerequisite completes without a worker");
    assert_ne!(load_task(&db, &linked.id).status, TaskStatus::Done);
}

#[test]
fn migration_preserves_existing_operator_questions_and_foreign_key_links() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade_with_links.db");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let chore_a = create_test_chore(&db, product.id.clone(), "Canonical item");
    let chore_b = create_test_chore(&db, product.id, "Linked item");
    let exec_a = start_chore_execution(&db, &chore_a.id);
    let exec_b = start_chore_execution(&db, &chore_b.id);
    let q = sample_question("Shared build gate?");
    let q_json = serde_json::to_string(&q).unwrap();

    // The upgrade fixture retains questions and foreign-key links from the pre-gatekeeper schema.
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        crate::progression_candidates::drop_views(&conn).unwrap();
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
             DROP TRIGGER IF EXISTS gatekeeper_operator_dep_insert;
             DROP VIEW IF EXISTS open_operator_questions;
             DROP TABLE IF EXISTS operator_questions;
             DROP TABLE IF EXISTS gatekeeper_actions;
             DROP TABLE IF EXISTS gatekeeper_events;
             DELETE FROM schema_migrations WHERE id IN ('20261203_2105_background_coordinator_gatekeeper', '20261204_2310_preserve_gatekeeper_questions', '20261207_0028_gatekeeper_question_withdrawal');",
        )
        .unwrap();
        crate::pr_flow::migrate_operator_questions(&conn).unwrap();
        crate::pr_flow::migrate_operator_question_stuck_classification(&conn).unwrap();
        conn.execute_batch(
            "ALTER TABLE operator_questions ADD COLUMN conflict_resolution_id TEXT;
             ALTER TABLE operator_questions ADD COLUMN dismissal_json TEXT;
             ALTER TABLE operator_questions ADD COLUMN supersede_close_json TEXT;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_questions
             (id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oq_legacy', ?1, ?2, 'prp_a', ?3, 'open', '1700000000')",
            params![chore_a.id, exec_a, q_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO operator_question_links
             (id, canonical_question_id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
             VALUES ('oql_legacy', 'oq_legacy', ?1, ?2, 'prp_b', ?3, 'open', '1700000001')",
            params![chore_b.id, exec_b, q_json],
        )
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    }
    drop(db);

    // Opening the database applies the migration in an immediate transaction with foreign keys enabled.
    let reopened = WorkDb::open(path).unwrap();
    let conn = reopened.connect().unwrap();
    let dependency_trigger_restored: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'gatekeeper_operator_dep_insert')",
        [],
        |row| row.get(0),
    ).unwrap();
    assert!(dependency_trigger_restored);
    let (preserved_q, orig_json): (String, Option<String>) = conn
        .query_row(
            "SELECT question_json, original_question_json FROM operator_questions WHERE id = 'oq_legacy'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(orig_json.as_deref(), Some(preserved_q.as_str()));

    let link_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM operator_question_links WHERE id = 'oql_legacy' AND canonical_question_id = 'oq_legacy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(link_count, 1, "FK links must survive operator_questions rebuild intact");

    // Verify foreign_key_check is clean on the migrated database.
    let fk_errors: i64 = conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |_| Ok(1_i64))
        .unwrap()
        .count() as i64;
    assert_eq!(fk_errors, 0, "migrated DB must have zero FK violations");
    drop(conn);

    // Confirm raw connection also sees the applied migration.
    let raw = Connection::open(dir.path().join("upgrade_with_links.db")).unwrap();
    let applied: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE id = '20261203_2105_background_coordinator_gatekeeper'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(applied, 1);
}

#[test]
fn unparkable_typed_answers_survive_withdrawal_with_or_without_cap() {
    for capped in [false, true] {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id.clone(), "Helper question");
        let prerequisite = create_test_chore(&db, product.id, "Existing prerequisite");
        let exec = start_chore_execution(&db, &chore.id);
        db.connect().unwrap().execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id = ?1",
            [&chore.id],
        ).unwrap();
        if capped {
            for n in 0..MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS {
                db.connect().unwrap().execute(
                    "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, disposition, created_at, resolved_at) VALUES (?1, ?2, ?3, ?4, 'operator_question', '{}', '1', 'sha', 'resolved', 'answered', ?5, ?5)",
                    params![format!("gk_prior_{n}"), chore.id, chore.product_id, exec, (n + 1).to_string()],
                ).unwrap();
            }
        }
        let mut q = sample_question("Wait for the existing prerequisite?");
        q.answer_type = OperatorAnswerType::LinkPrerequisiteTask {
            existing_id: Some(prerequisite.id.clone()),
            existing_pr: None,
            work_item_id: prerequisite.id.clone(),
            name: prerequisite.name.clone(),
            pr_url: None,
        };
        submit_run_done_question(&db, &exec, &chore.id, &q, true, "typed");
        let completion = db
            .record_worker_awaiting_operator_answer(&exec, "blocked", &q)
            .unwrap()
            .unwrap();
        assert!(completion.attentions.is_empty());
        let groups = db
            .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
            .unwrap();
        assert_eq!(groups.len(), 1);
        let attention = db.list_attentions_for_group(&groups[0].id).unwrap().remove(0);
        assert!(db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().is_none());
        assert!(
            db.promote_overdue_gatekeeper_events(i64::MAX / 2, 180, 300)
                .unwrap()
                .is_empty()
        );
        let stored = db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, OperatorQuestionStatus::Withdrawn);
        assert_eq!(stored[0].withdrawn_reason.as_deref(), Some("task_not_parkable"));
        assert_eq!(
            stored[0].question.text,
            "Wait for 'Existing prerequisite'? This task will wait for it."
        );
        let group = db
            .answer_attention(&attention.id, Some("yes".into()), false, false)
            .unwrap();
        let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);
        let actioned = db
            .action_attention_group(&group.id, false, &Default::default(), &checker)
            .unwrap();
        assert_eq!(actioned.produced_work_item_ids.len(), 1);
        let dependencies = db
            .list_dependencies(boss_protocol::ListDependenciesInput {
                work_item: actioned.produced_work_item_ids[0].clone(),
                direction: Some(boss_protocol::DependencyDirection::Prereqs),
            })
            .unwrap();
        assert!(
            dependencies
                .prerequisites
                .iter()
                .any(|edge| edge.prerequisite_id == prerequisite.id)
        );
    }
}

#[test]
fn flag_on_same_as_links_before_gatekeeper_ingress() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let canonical = create_test_chore(&db, product.id.clone(), "Canonical");
    let linked = create_test_chore(&db, product.id, "Linked");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id IN (?1, ?2)",
            params![canonical.id, linked.id],
        )
        .unwrap();
    let first = start_chore_execution(&db, &canonical.id);
    let second = start_chore_execution(&db, &linked.id);
    let q = sample_question("Approve the shared configuration change?");
    submit_run_done_question(&db, &first, &canonical.id, &q, false, "canonical");
    let canonical_id = db.list_operator_questions(&canonical.id).unwrap()[0]
        .question
        .id
        .clone();
    let payload =
        serde_json::json!({"outcome": "blocked", "summary": "shared decision", "question": q, "same_as": canonical_id});
    let result = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &second,
                work_item_id: &linked.id,
                kind: ProposalKind::RunDone,
                payload_json: &payload.to_string(),
                idempotency_key: "linked",
            },
            ProposalApplyFlags {
                pr_created_proposals_seam: false,
                background_coordinator: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(result.proposal.state, ProposalState::Applied);
    db.record_worker_awaiting_operator_answer(&second, "blocked", &q)
        .unwrap()
        .unwrap();
    assert!(db.list_operator_questions(&linked.id).unwrap().is_empty());
    assert!(db.list_gatekeeper_events_for_item(&linked.id).unwrap().is_empty());
    let linked_to: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT canonical_question_id FROM operator_question_links WHERE execution_id = ?1 AND status = 'open'",
            [&second],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(linked_to, canonical_id);
}

/// Historical calibration queries over pre-rollout engine tables
/// (`operator_questions`, `worker_proposals`, `work_executions`,
/// `task_status_audit`, and `tasks`). None of these queries touch
/// `gatekeeper_events`, so the exact SQL text can be run unchanged against a
/// read-only snapshot of a pre-rollout production database.
///
/// 1. Peak live non-terminal worker signals (`blocked`, `effort_escalation`)
///    per execution — matches `live_gatekeeper_turns_for_execution_in_tx`.
const CALIBRATION_PEAK_LIVE_SIGNALS_PER_EXECUTION_SQL: &str =
    include_str!("../../calibration/peak_live_signals_per_execution.sql");

/// 2. Peak gatekeeper-candidate worker signals per `work_item_id` within any
///    rolling 3600-second window `(t - 3600, t]` — matches
///    `count_item_events_in_window_in_tx` (catches bursts straddling clock-hour
///    boundaries and avoids double-counting `run_done` proposals that already
///    created an `operator_questions` row).
const CALIBRATION_PEAK_SIGNALS_PER_ITEM_ROLLING_HOUR_SQL: &str =
    include_str!("../../calibration/peak_signals_per_item_rolling_hour.sql");

/// 3. Peak consecutive non-withdrawn question rounds per PR revision chain
///    between delivered runs (or `task_status_audit` transitions to `done`) —
///    matches the revision-chain grouping and delivered-run reset rules of
///    `consecutive_autonomous_resolutions_in_tx`.
const CALIBRATION_PEAK_CONSECUTIVE_QUESTION_ROUNDS_SQL: &str =
    include_str!("../../calibration/peak_consecutive_question_rounds.sql");

/// 4. Peak proposal-to-decision latency (seconds) for live blocker /
///    effort-escalation proposals in `worker_proposals` — baseline for
///    `DEFAULT_GATEKEEPER_QUEUED_DEADLINE_SECS` (scaled by the 4x storm-burst
///    serial-drain margin).
const CALIBRATION_PEAK_PROPOSAL_LATENCY_SECS_SQL: &str =
    include_str!("../../calibration/peak_proposal_latency_secs.sql");

/// 5. Peak question-to-answer and `task_status_audit` `awaiting_operator_answer`
///    hold-to-clear latency (seconds) — baseline for
///    `DEFAULT_GATEKEEPER_EVALUATION_DEADLINE_SECS` (scaled by a 2x policy
///    margin; live LLM evaluation latency still requires acceptance testing).
const CALIBRATION_PEAK_QUESTION_LATENCY_SECS_SQL: &str =
    include_str!("../../calibration/peak_question_latency_secs.sql");

fn submit_live_blocked(db: &WorkDb, exec_id: &str, chore_id: &str, key: &str, background_coordinator: bool) -> String {
    let payload = serde_json::to_string(&BlockedProposalPayload {
        reason: "Waiting on clarification".to_owned(),
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: exec_id,
            work_item_id: chore_id,
            kind: ProposalKind::Blocked,
            payload_json: &payload,
            idempotency_key: key,
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap()
    .proposal
    .id
}

fn submit_followup_proposal(db: &WorkDb, exec_id: &str, chore_id: &str, key: &str) -> String {
    let payload = serde_json::to_string(&FollowupTaskProposalPayload {
        proposed_name: "Unrelated cleanup".to_owned(),
        proposed_description: "Refactor helper later.".to_owned(),
        rationale: "Out of scope.".to_owned(),
        proposed_effort: None,
        proposed_work_kind: None,
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: exec_id,
            work_item_id: chore_id,
            kind: ProposalKind::FollowupTask,
            payload_json: &payload,
            idempotency_key: key,
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: false,
            ..ProposalApplyFlags::default()
        },
    )
    .unwrap()
    .unwrap()
    .proposal
    .id
}

#[test]
fn historical_calibration_queries_match_cap_semantics_and_policy_margins() {
    // Seeds a pre-rollout fixture (`background_coordinator = false`, so
    // `gatekeeper_events` stays empty) through real `WorkDb` APIs and runs the
    // five historical calibration queries against `operator_questions`,
    // `worker_proposals`, `work_executions`, `task_status_audit`, and `tasks`.
    // Each constant is checked against its measured fixture peak times its
    // documented policy margin.
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // 1. Revision chain with a delivered run between two question rounds:
    //    root asks at t=1000 (answered at t=1150 -> 150s latency), delivers a
    //    PR at t=1300, then revision asks at t=1500 (answered at t=1600).
    let root = create_test_chore(&db, product.id.clone(), "Calibration root chore");
    let root_exec = start_chore_execution(&db, &root.id);
    let root_q = sample_question("Should this change target v1 or v2?");
    submit_run_done_question(&db, &root_exec, &root.id, &root_q, false, "cal-root-q");
    db.record_worker_awaiting_operator_answer(&root_exec, "blocked", &root_q)
        .unwrap()
        .unwrap();
    let root_q_id = db.list_operator_questions(&root.id).unwrap()[0].question.id.clone();
    db.answer_operator_question(&root_q_id, OperatorAnswer::YesNo { value: true })
        .unwrap();

    // Mark the root chore's PR delivered at t=1300 and open a revision on it.
    let delivery_exec = start_chore_execution(&db, &root.id);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE operator_questions SET created_at = '1000', answered_at = '1150' WHERE id = ?1",
            [&root_q_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE task_status_audit SET changed_at = '1000'
             WHERE work_item_id = ?1 AND property = 'blocked_reason' AND new_value = 'awaiting_operator_answer'",
            [&root.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE task_status_audit SET changed_at = '1150'
             WHERE work_item_id = ?1 AND property = 'blocked_reason' AND old_value = 'awaiting_operator_answer'",
            [&root.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/9001' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions
             SET status = 'completed', run_done_outcome = 'delivered',
                 pr_url = 'https://github.com/spinyfin/mono/pull/9001', finished_at = '1300'
             WHERE id = ?1",
            [&delivery_exec],
        )
        .unwrap();
    }

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .description("Address review feedback")
                .build(),
            &checker,
        )
        .unwrap();
    let rev_exec = start_chore_execution(&db, &rev.id);
    let rev_q = sample_question("Keep the existing error variant name?");
    submit_run_done_question(&db, &rev_exec, &rev.id, &rev_q, false, "cal-rev-q");
    db.record_worker_awaiting_operator_answer(&rev_exec, "blocked", &rev_q)
        .unwrap()
        .unwrap();
    let rev_q_id = db.list_operator_questions(&rev.id).unwrap()[0].question.id.clone();
    db.answer_operator_question(&rev_q_id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE operator_questions SET created_at = '1500', answered_at = '1600' WHERE id = ?1",
            [&rev_q_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE task_status_audit SET changed_at = '1500'
             WHERE work_item_id = ?1 AND property = 'blocked_reason' AND new_value = 'awaiting_operator_answer'",
            [&rev.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE task_status_audit SET changed_at = '1600'
             WHERE work_item_id = ?1 AND property = 'blocked_reason' AND old_value = 'awaiting_operator_answer'",
            [&rev.id],
        )
        .unwrap();
    }

    // 2. Rolling-hour burst straddling the 3600s clock-hour boundary:
    //    signal 1 at t=50 (outside window for t=3650), signal 2 at t=3550
    //    (00:59:10), signal 3 at t=3650 (01:00:50). Each execution emits 1 live
    //    `blocked` proposal plus a non-live `followup_task` proposal that must
    //    be ignored by the live-signal query.
    let burst_item = create_test_chore(&db, product.id, "Rolling hour burst item");
    let exec_old = start_chore_execution(&db, &burst_item.id);
    let p_old = submit_live_blocked(&db, &exec_old, &burst_item.id, "burst-old", false);
    let exec_pre = start_chore_execution(&db, &burst_item.id);
    let p_pre = submit_live_blocked(&db, &exec_pre, &burst_item.id, "burst-pre", false);
    let _p_non_live = submit_followup_proposal(&db, &exec_pre, &burst_item.id, "burst-followup");
    let exec_post = start_chore_execution(&db, &burst_item.id);
    let p_post = submit_live_blocked(&db, &exec_post, &burst_item.id, "burst-post", false);
    {
        let conn = db.connect().unwrap();
        for (pid, created, decided) in [
            (&p_old, "50", "80"),
            (&p_pre, "3550", "3595"),  // 45s proposal latency
            (&p_post, "3650", "3680"), // 30s proposal latency
        ] {
            conn.execute(
                "UPDATE worker_proposals SET created_at = ?2, decided_at = ?3 WHERE id = ?1",
                params![pid, created, decided],
            )
            .unwrap();
        }
    }

    let conn = db.connect().unwrap();
    // Prove the calibration queries do not depend on `gatekeeper_events`.
    let gk_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM gatekeeper_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(gk_rows, 0, "pre-rollout fixture must have zero gatekeeper_events rows");

    let query_u32 = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, u32>(0)).unwrap();
    let query_i64 = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();

    let peak_live_per_exec = query_u32(CALIBRATION_PEAK_LIVE_SIGNALS_PER_EXECUTION_SQL);
    let peak_per_item_hour = query_u32(CALIBRATION_PEAK_SIGNALS_PER_ITEM_ROLLING_HOUR_SQL);
    let peak_consecutive_rounds = query_u32(CALIBRATION_PEAK_CONSECUTIVE_QUESTION_ROUNDS_SQL);
    let peak_proposal_latency_secs = query_i64(CALIBRATION_PEAK_PROPOSAL_LATENCY_SECS_SQL);
    let peak_question_latency_secs = query_i64(CALIBRATION_PEAK_QUESTION_LATENCY_SECS_SQL);

    assert_eq!(
        peak_live_per_exec, 1,
        "non-live proposals must not inflate per-exec peak"
    );
    assert_eq!(
        peak_per_item_hour, 2,
        "rolling 3600s window must catch the 3550..3650 boundary burst while excluding t=50"
    );
    assert_eq!(
        peak_consecutive_rounds, 1,
        "delivered execution at t=1300 must reset the root+revision chain streak"
    );
    assert_eq!(peak_proposal_latency_secs, 45);
    assert_eq!(peak_question_latency_secs, 150);

    // Explicit policy margins:
    // - Live turns per execution: 2x headroom over baseline peak (1 * 2 = 2)
    // - Consecutive autonomous resolutions: 2x headroom over baseline peak (1 * 2 = 2)
    // - Rolling-hour storm cap: 2x headroom over baseline peak (2 * 2 = 4)
    // - Queued deadline: 4x storm-burst serial-drain margin over proposal latency (45 * 4 = 180s)
    // - Evaluation deadline: 2x headroom over question/hold latency (150 * 2 = 300s)
    assert_eq!(MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION, peak_live_per_exec * 2);
    assert_eq!(MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS, peak_consecutive_rounds * 2);
    assert_eq!(MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR, peak_per_item_hour * 2);
    assert_eq!(
        GATEKEEPER_QUEUED_DEADLINE_SECS,
        peak_proposal_latency_secs * i64::from(MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR)
    );
    assert_eq!(GATEKEEPER_EVALUATION_DEADLINE_SECS, peak_question_latency_secs * 2);
}

#[test]
fn calibration_queries_exercise_boundary_and_reset_cases() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);

    // A. Live-signal filter: `blocked` + `effort_escalation` count together;
    //    `followup_task` does not.
    let live_chore = create_test_chore(&db, product.id.clone(), "Live signal filter");
    let live_exec = start_chore_execution(&db, &live_chore.id);
    let p_blk = submit_live_blocked(&db, &live_exec, &live_chore.id, "bnd-blk", false);
    let _p_fu = submit_followup_proposal(&db, &live_exec, &live_chore.id, "bnd-fu");
    let conn = db.connect().unwrap();
    let query_u32 = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, u32>(0)).unwrap();
    assert_eq!(query_u32(CALIBRATION_PEAK_LIVE_SIGNALS_PER_EXECUTION_SQL), 1);

    drop(conn);
    let esc_payload = serde_json::to_string(&EffortEscalationProposalPayload {
        requested_level: EffortLevel::Large,
        reason: "Needs deeper investigation".to_owned(),
    })
    .unwrap();
    let p_esc = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &live_exec,
                work_item_id: &live_chore.id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &esc_payload,
                idempotency_key: "bnd-esc",
            },
            ProposalApplyFlags {
                pr_created_proposals_seam: false,
                background_coordinator: false,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap()
        .proposal
        .id;

    // B. Rolling-hour boundary: exact `t + 3600` is excluded (`> cutoff`),
    //    while `t + 3599` is included.
    let p_third = submit_live_blocked(
        &db,
        &start_chore_execution(&db, &live_chore.id),
        &live_chore.id,
        "bnd-3",
        false,
    );
    {
        let conn = db.connect().unwrap();
        assert_eq!(
            conn.query_row(CALIBRATION_PEAK_LIVE_SIGNALS_PER_EXECUTION_SQL, [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            2,
            "blocked + effort_escalation on one execution must count as 2"
        );
        conn.execute(
            "UPDATE worker_proposals SET created_at = '3550' WHERE id = ?1",
            [&p_blk],
        )
        .unwrap();
        conn.execute(
            "UPDATE worker_proposals SET created_at = '3650' WHERE id = ?1",
            [&p_esc],
        )
        .unwrap();
        // Exactly 3600s after 3550 -> outside (7150 - 3600, 7150] window for 3550.
        conn.execute(
            "UPDATE worker_proposals SET created_at = '7150' WHERE id = ?1",
            [&p_third],
        )
        .unwrap();
        assert_eq!(
            conn.query_row(CALIBRATION_PEAK_SIGNALS_PER_ITEM_ROLLING_HOUR_SQL, [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            2
        );
        // Move to 7149 (3599s after 3550) -> all three fall in one rolling hour.
        conn.execute(
            "UPDATE worker_proposals SET created_at = '7149' WHERE id = ?1",
            [&p_third],
        )
        .unwrap();
        assert_eq!(
            conn.query_row(CALIBRATION_PEAK_SIGNALS_PER_ITEM_ROLLING_HOUR_SQL, [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            3
        );
    }

    // C. Revision-chain grouping without delivery reset vs with reset, plus
    //    withdrawn-question exclusion.
    let chain_root = create_test_chore(&db, product.id.clone(), "Chain grouping root");
    let root_exec = start_chore_execution(&db, &chain_root.id);
    let q1 = sample_question("Root question?");
    submit_run_done_question(&db, &root_exec, &chain_root.id, &q1, false, "chain-q1");
    db.record_worker_awaiting_operator_answer(&root_exec, "blocked", &q1)
        .unwrap()
        .unwrap();
    let q1_id = db.list_operator_questions(&chain_root.id).unwrap()[0]
        .question
        .id
        .clone();
    db.answer_operator_question(&q1_id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/9002' WHERE id = ?1",
            [&chain_root.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE operator_questions SET created_at = '10000' WHERE id = ?1",
            [&q1_id],
        )
        .unwrap();
    }

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chain_root.id)
                .description("Revision without prior delivery")
                .build(),
            &checker,
        )
        .unwrap();
    let rev_exec = start_chore_execution(&db, &rev.id);
    let q2 = sample_question("Revision question?");
    submit_run_done_question(&db, &rev_exec, &rev.id, &q2, false, "chain-q2");
    db.record_worker_awaiting_operator_answer(&rev_exec, "blocked", &q2)
        .unwrap()
        .unwrap();
    let q2_id = db.list_operator_questions(&rev.id).unwrap()[0].question.id.clone();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE operator_questions SET created_at = '10200' WHERE id = ?1",
            [&q2_id],
        )
        .unwrap();
        // No delivered run between root (10000) and revision (10200) -> streak is 2.
        assert_eq!(
            conn.query_row(CALIBRATION_PEAK_CONSECUTIVE_QUESTION_ROUNDS_SQL, [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            2,
            "parent + revision with no delivery between them must group into streak 2"
        );
        // Withdrawn question must not inflate the streak.
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at)
             VALUES ('oq_withdrawn_cal', ?1, '{}', 'withdrawn', '10300')",
            [&rev.id],
        )
        .unwrap();
        assert_eq!(
            conn.query_row(CALIBRATION_PEAK_CONSECUTIVE_QUESTION_ROUNDS_SQL, [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            2,
            "withdrawn question must be excluded from consecutive rounds"
        );
        // A `task_status_audit` transition to `done` at t=10100 resets the chain.
        conn.execute(
            "INSERT INTO task_status_audit (work_item_id, property, old_value, new_value, actor, changed_at, basis)
             VALUES (?1, 'status', 'in_review', 'done', 'system', '10100', 'merged')",
            [&chain_root.id],
        )
        .unwrap();
        assert_eq!(
            conn.query_row(CALIBRATION_PEAK_CONSECUTIVE_QUESTION_ROUNDS_SQL, [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            1,
            "status->done audit reset between root and revision must split streak back to 1"
        );
    }

    // D. Runtime cap parity: verify `live_gatekeeper_turns_for_execution_in_tx`,
    //    `count_item_events_in_window_in_tx`, and `consecutive_autonomous_resolutions_in_tx`
    //    enforce the same filters, rolling window, revision-chain grouping,
    //    non-autonomous break, and human-answer reset.
    let rt_root = create_test_chore(&db, product.id, "Runtime parity root");
    let rt_exec = start_chore_execution(&db, &rt_root.id);
    submit_live_blocked(&db, &rt_exec, &rt_root.id, "rt-blk-1", true);
    let ev1 = db.get_active_gatekeeper_event_for_item(&rt_root.id).unwrap().unwrap();
    db.mark_gatekeeper_event_resolved(&ev1.id, GatekeeperDisposition::Answered, Some("ok"), None)
        .unwrap();
    let rt_q = sample_question("Runtime parity question?");
    submit_run_done_question(&db, &rt_exec, &rt_root.id, &rt_q, true, "rt-q-1");
    let ev2 = db.get_active_gatekeeper_event_for_item(&rt_root.id).unwrap().unwrap();
    db.mark_gatekeeper_event_resolved(&ev2.id, GatekeeperDisposition::ReBriefed, Some("re-briefed"), None)
        .unwrap();
    {
        let conn = db.connect().unwrap();
        // Only `live_blocked` counts toward live turns (not `operator_question`).
        assert_eq!(live_gatekeeper_turns_for_execution_in_tx(&conn, &rt_exec).unwrap(), 1);
        // Pin timestamps across an hour boundary (3550, 3650) and check rolling window.
        conn.execute(
            "UPDATE gatekeeper_events SET created_at = '3550', resolved_at = '3560' WHERE id = ?1",
            [&ev1.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE gatekeeper_events SET created_at = '3650', resolved_at = '3660' WHERE id = ?1",
            [&ev2.id],
        )
        .unwrap();
        assert_eq!(
            count_item_events_in_window_in_tx(&conn, &rt_root.id, 3650, GATEKEEPER_STORM_WINDOW_SECS).unwrap(),
            2
        );
        assert_eq!(
            count_item_events_in_window_in_tx(&conn, &rt_root.id, 7150, GATEKEEPER_STORM_WINDOW_SECS).unwrap(),
            1
        );
        // Both `answered` and `re_briefed` are autonomous resolutions -> streak = 2.
        assert_eq!(consecutive_autonomous_resolutions_in_tx(&conn, &rt_root.id).unwrap(), 2);

        // A human answer after 3660 resets the consecutive autonomous streak to 0.
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, answered_by, answered_at, created_at)
             VALUES ('oq_human_reset', ?1, '{}', 'answered', 'human', '3700', '3690')",
            [&rt_root.id],
        )
        .unwrap();
        assert_eq!(consecutive_autonomous_resolutions_in_tx(&conn, &rt_root.id).unwrap(), 0);
    }
}

#[test]
fn ingress_distinguishes_missing_items_active_events_and_live_caps() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Ingress decisions");
    let exec = start_chore_execution(&db, &chore.id);
    db.enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    assert_eq!(
        db.enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
            .unwrap(),
        GatekeeperIngressOutcome::AlreadyActive
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET deleted_at = '1' WHERE id = ?1", [&chore.id])
        .unwrap();
    assert_eq!(
        db.enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
            .unwrap(),
        GatekeeperIngressOutcome::TaskMissing
    );
}

#[test]
fn replacing_unparkable_question_preserves_attention_and_engine_disposition() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Repeated helper questions");
    let first = start_chore_execution(&db, &chore.id);
    let second = start_chore_execution(&db, &chore.id);
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
        .unwrap();
    drop(conn);
    let q = sample_question("Keep the existing release configuration?");
    submit_run_done_question(&db, &first, &chore.id, &q, true, "first-helper");
    let original = db.list_gatekeeper_events_for_item(&chore.id).unwrap().remove(0);
    submit_run_done_question(&db, &second, &chore.id, &q, true, "second-helper");
    let preserved = db.get_gatekeeper_event(&original.id).unwrap().unwrap();
    assert_eq!(preserved.state, GatekeeperEventState::Resolved);
    assert_eq!(preserved.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
    let groups = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
        .unwrap();
    assert!(groups.iter().any(|g| g.grouping_key
        == format!(
            "worker_question|{first}|{}",
            original.operator_question_id.as_deref().unwrap()
        )));
    assert!(db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().is_none());
    let events = db.list_gatekeeper_events_for_item(&chore.id).unwrap();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| event.disposition == Some(GatekeeperDisposition::QuestionWithdrawn))
    );
}

#[test]
fn in_review_reason_changes_preserve_withdrawal_and_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Helper during CI recovery");
    let exec = start_chore_execution(&db, &chore.id);
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
        .unwrap();
    drop(conn);
    let q = sample_question("Keep the existing release configuration?");
    submit_run_done_question(&db, &exec, &chore.id, &q, true, "helper-ci");
    let event = db.list_gatekeeper_events_for_item(&chore.id).unwrap().remove(0);
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "ci_recovery",
        "engine",
        "UPDATE tasks SET blocked_reason = 'ci_failed' WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();
    assert_eq!(
        db.get_gatekeeper_event(&event.id).unwrap().unwrap().disposition,
        Some(GatekeeperDisposition::QuestionWithdrawn)
    );
    let promoted = db
        .promote_overdue_gatekeeper_events(
            event.created_at.parse::<i64>().unwrap() + GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert!(promoted.is_empty());
    assert_eq!(
        db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn engine_replaces_live_signal_with_distinct_disposition() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Live signal replacement");
    let exec = start_chore_execution(&db, &chore.id);
    db.enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let q = sample_question("Keep the existing release configuration?");
    submit_run_done_question(&db, &exec, &chore.id, &q, true, "replace-live");
    assert_eq!(
        db.get_gatekeeper_event(&event.id).unwrap().unwrap().disposition,
        Some(GatekeeperDisposition::SupersededByNewerEvent)
    );
}

#[test]
fn engine_reason_change_preserves_pending_question_until_attention_fallback() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Pending question during recovery");
    let exec = start_chore_execution(&db, &chore.id);
    let q = sample_question("Keep the existing release configuration?");
    submit_run_done_question(&db, &exec, &chore.id, &q, true, "pending-recovery");
    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
        .unwrap()
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "recovery",
        "engine",
        "UPDATE tasks SET blocked_reason = 'worker_failed' WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();
    assert!(db.get_gatekeeper_event(&event.id).unwrap().unwrap().state.is_active());
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );
    let promoted = db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    assert_eq!(promoted.len(), 1);
    assert!(
        promoted[0].question_attention.is_none(),
        "passthrough must materialize a card instead of an attention-only fallback"
    );
    let after = load_task(&db, &chore.id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert_eq!(
        after.operator_question.as_ref().map(|card| card.text.as_str()),
        Some(q.text.as_str())
    );
}

#[test]
fn superseded_question_attention_keeps_its_original_typed_answer() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let prerequisite = create_test_chore(&db, product.id.clone(), "Original prerequisite");
    let chore = create_test_chore(&db, product.id, "Repeated helper executions");
    let first = start_chore_execution(&db, &chore.id);
    let second = start_chore_execution(&db, &chore.id);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
        .unwrap();
    let mut q = sample_question("Wait for the original prerequisite?");
    q.answer_type = OperatorAnswerType::LinkPrerequisiteTask {
        existing_id: Some(prerequisite.id.clone()),
        existing_pr: None,
        work_item_id: prerequisite.id.clone(),
        name: prerequisite.name.clone(),
        pr_url: None,
    };
    submit_run_done_question(&db, &first, &chore.id, &q, true, "original-typed");
    let original = db.list_gatekeeper_events_for_item(&chore.id).unwrap().remove(0);
    submit_run_done_question(
        &db,
        &second,
        &chore.id,
        &sample_question("Use a different configuration?"),
        true,
        "new-question",
    );
    let groups = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
        .unwrap();
    let key = format!("worker_question|{first}|{}", original.operator_question_id.unwrap());
    let group = groups.iter().find(|g| g.grouping_key == key).unwrap();
    let members = db.list_attentions_for_group(&group.id).unwrap();
    db.answer_attention(&members[0].id, Some("yes".into()), false, false)
        .unwrap();
    let actioned = db
        .action_attention_group(
            &group.id,
            false,
            &Default::default(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert_eq!(actioned.produced_work_item_ids.len(), 1);
    let dependencies = db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: actioned.produced_work_item_ids[0].clone(),
            direction: Some(boss_protocol::DependencyDirection::Prereqs),
        })
        .unwrap();
    assert!(
        dependencies
            .prerequisites
            .iter()
            .any(|edge| edge.prerequisite_id == prerequisite.id)
    );
}

#[test]
fn boss_actor_override_supersedes_active_gatekeeper_event_and_withdraws_pending_question() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Boss status override");
    let exec = start_chore_execution(&db, &chore.id);
    let q = sample_question("Wait for gatekeeper?");
    submit_run_done_question(&db, &exec, &chore.id, &q, true, "boss-status-1");
    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
        .unwrap()
        .unwrap();

    let ev = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "task_update",
        boss_protocol::LAST_STATUS_ACTOR_BOSS,
        "UPDATE tasks SET status = 'todo', blocked_reason = NULL WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();

    let ev_after = db.get_gatekeeper_event(&ev.id).unwrap().unwrap();
    assert_eq!(ev_after.state, GatekeeperEventState::Resolved);
    assert_eq!(ev_after.disposition, Some(GatekeeperDisposition::SupersededByOperator));
    let questions = db.list_operator_questions(&chore.id).unwrap();
    assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(questions[0].withdrawn_reason.as_deref(), Some("status_edited"));

    // Also verify blocked_reason edit by the interactive coordinator (`boss`) overrides.
    let chore2 = create_test_chore(&db, product.id, "Boss reason override");
    let exec2 = start_chore_execution(&db, &chore2.id);
    submit_run_done_question(&db, &exec2, &chore2.id, &q, true, "boss-reason-1");
    db.record_worker_awaiting_operator_answer(&exec2, "blocked", &q)
        .unwrap()
        .unwrap();
    let ev2 = db.get_active_gatekeeper_event_for_item(&chore2.id).unwrap().unwrap();
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "task_update",
        boss_protocol::LAST_STATUS_ACTOR_BOSS,
        "UPDATE tasks SET blocked_reason = 'worker_failed' WHERE id = ?1",
        [&chore2.id],
    )
    .unwrap();
    let ev2_after = db.get_gatekeeper_event(&ev2.id).unwrap().unwrap();
    assert_eq!(ev2_after.state, GatekeeperEventState::Resolved);
    assert_eq!(ev2_after.disposition, Some(GatekeeperDisposition::SupersededByOperator));
    let questions2 = db.list_operator_questions(&chore2.id).unwrap();
    assert_eq!(questions2[0].status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(questions2[0].withdrawn_reason.as_deref(), Some("reason_edited"));
}

#[test]
fn same_execution_redeclaration_does_not_file_stale_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Same execution redeclaration");
    let exec = start_chore_execution(&db, &chore.id);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
        .unwrap();

    submit_run_done_question(
        &db,
        &exec,
        &chore.id,
        &sample_question("Original question?"),
        true,
        "redecl-1",
    );
    let first_event = db.list_gatekeeper_events_for_item(&chore.id).unwrap().remove(0);

    submit_run_done_question(
        &db,
        &exec,
        &chore.id,
        &sample_question("Replacement question?"),
        true,
        "redecl-2",
    );

    let first_after = db.get_gatekeeper_event(&first_event.id).unwrap().unwrap();
    assert_eq!(first_after.state, GatekeeperEventState::Resolved);
    assert_eq!(first_after.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
    let groups = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
        .unwrap();
    assert_eq!(groups.len(), 1);
    let dismissed = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), Some("dismissed"))
        .unwrap();
    assert_eq!(dismissed.len(), 1);
    assert_eq!(dismissed[0].dismissed_reason.as_deref(), Some("declaration_superseded"));
}

#[test]
fn superseding_pending_parkable_question_promotes_open_card_instead_of_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Parkable card preservation");
    let first = start_chore_execution(&db, &chore.id);
    let second = start_chore_execution(&db, &chore.id);

    let q1 = sample_question("Approve the schema migration?");
    submit_run_done_question(&db, &first, &chore.id, &q1, true, "parkable-1");
    db.record_worker_awaiting_operator_answer(&first, "blocked", &q1)
        .unwrap()
        .unwrap();
    let ev1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let oq1_id = ev1.operator_question_id.clone().unwrap();

    // A second execution submits a question while the task is already held at awaiting_gatekeeper.
    let q2 = sample_question("Helper question while parked?");
    submit_run_done_question(&db, &second, &chore.id, &q2, true, "parkable-2");

    let ev1_after = db.get_gatekeeper_event(&ev1.id).unwrap().unwrap();
    assert_eq!(ev1_after.state, GatekeeperEventState::Resolved);
    assert_eq!(
        ev1_after.disposition,
        Some(GatekeeperDisposition::SupersededByNewerEvent)
    );
    assert_eq!(ev1_after.result_question_id.as_deref(), Some(oq1_id.as_str()));

    let task = load_task(&db, &chore.id);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = task
        .operator_question
        .as_ref()
        .expect("parkable pending question must promote to an open Kanban card");
    assert_eq!(card.id.as_str(), oq1_id.as_str());
    let prov = card
        .provenance
        .as_deref()
        .expect("promoted parkable card must carry provenance");
    assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::SupersededByNewerEvent);

    let groups = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
        .unwrap();
    assert!(
        groups.is_empty(),
        "promoted parkable card must not be demoted to an attention group"
    );
}

#[test]
fn terminal_item_skips_question_fallback_attention() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Terminal item fallback");
    let exec = start_chore_execution(&db, &chore.id);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
        .unwrap();
    submit_run_done_question(
        &db,
        &exec,
        &chore.id,
        &sample_question("Keep release config?"),
        true,
        "terminal-q",
    );
    let event = db.list_gatekeeper_events_for_item(&chore.id).unwrap().remove(0);
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "pr_merged",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();
    let promoted = db
        .promote_overdue_gatekeeper_events(
            event.created_at.parse::<i64>().unwrap() + GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert!(promoted.is_empty());
    assert_eq!(
        db.list_gatekeeper_events_for_item(&chore.id).unwrap()[0].disposition,
        Some(GatekeeperDisposition::QuestionWithdrawn)
    );
    assert!(load_task(&db, &chore.id).operator_question.is_none());
}

#[test]
fn engine_reason_churn_then_legacy_question_does_not_collide_with_pending_gatekeeper() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Lingering pending_gatekeeper collision");
    let first = start_chore_execution(&db, &chore.id);
    let q1 = sample_question("First question pending gatekeeper?");
    submit_run_done_question(&db, &first, &chore.id, &q1, true, "churn-1");
    db.record_worker_awaiting_operator_answer(&first, "blocked", &q1)
        .unwrap()
        .unwrap();
    let ev1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let oq1_id = ev1.operator_question_id.clone().unwrap();

    // Engine churns status/blocked_reason back to active, leaving pending_gatekeeper lingering.
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "engine_retry",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks SET status = 'active', blocked_reason = NULL WHERE id = ?1",
        [&chore.id],
    )
    .unwrap();
    assert_eq!(
        db.list_operator_questions(&chore.id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );

    // A second execution files a legacy (flag-off) open question on the same item.
    let second = start_chore_execution(&db, &chore.id);
    let q2 = sample_question("Second legacy question after churn?");
    submit_run_done_question(&db, &second, &chore.id, &q2, false, "churn-2");
    db.record_worker_awaiting_operator_answer(&second, "blocked", &q2)
        .unwrap()
        .unwrap();

    let questions = db.list_operator_questions(&chore.id).unwrap();
    assert_eq!(questions.len(), 2);
    let first_q = questions.iter().find(|q| q.question.id == oq1_id).unwrap();
    assert_eq!(first_q.status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(first_q.withdrawn_reason.as_deref(), Some("superseded_by_newer_event"));
    let second_q = questions.iter().find(|q| q.question.id != oq1_id).unwrap();
    assert_eq!(second_q.status, OperatorQuestionStatus::Open);

    // The lingering first question was preserved as an attention group rather than dropped.
    let groups = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
        .unwrap();
    assert!(
        groups
            .iter()
            .any(|g| g.grouping_key == format!("worker_question|{first}|{oq1_id}")),
        "lingering pending_gatekeeper question must be preserved as attention"
    );
}

#[test]
fn two_executions_submitting_questions_while_task_active_keeps_first_on_card_surface() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Two active executions asking");
    let first = start_chore_execution(&db, &chore.id);
    let second = start_chore_execution(&db, &chore.id);

    // Execution A submits a parkable question while the task is still active (before completion parks it).
    let q1 = sample_question("Approve switching the cache backend?");
    submit_run_done_question(&db, &first, &chore.id, &q1, true, "active-two-1");
    let ev1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let oq1_id = ev1.operator_question_id.clone().unwrap();
    assert_eq!(load_task(&db, &chore.id).status, TaskStatus::Active);

    // Execution B submits a second question while the task is STILL active.
    let q2 = sample_question("Should we also rotate the signing key?");
    submit_run_done_question(&db, &second, &chore.id, &q2, true, "active-two-2");

    // Execution A's parkable question stays on the Kanban card surface (never demoted to Notifications).
    let ev1_after = db.get_gatekeeper_event(&ev1.id).unwrap().unwrap();
    assert_eq!(ev1_after.state, GatekeeperEventState::Resolved);
    assert_eq!(
        ev1_after.disposition,
        Some(GatekeeperDisposition::SupersededByNewerEvent)
    );
    assert_eq!(ev1_after.result_question_id.as_deref(), Some(oq1_id.as_str()));
    assert!(
        ev1_after
            .decision_summary
            .as_deref()
            .is_some_and(|s| s.contains("promoted to open card")),
        "promoted event should record promotion summary, got {:?}",
        ev1_after.decision_summary
    );

    let task = load_task(&db, &chore.id);
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = task
        .operator_question
        .as_ref()
        .expect("first execution's parkable question must remain on the Kanban card");
    assert_eq!(card.id.as_str(), oq1_id.as_str());
    let prov = card
        .provenance
        .as_deref()
        .expect("promoted card must carry engine-supersession provenance");
    assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::SupersededByNewerEvent);

    // Execution B's incoming parkable question is queued as operator_question (pending_gatekeeper)
    // behind Execution A's open card — never demoted to unparkable/Notifications.
    let ev2 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(ev2.execution_id, second);
    assert_eq!(ev2.trigger_kind, GatekeeperTriggerKind::OperatorQuestion);
    assert_eq!(ev2.state, GatekeeperEventState::Queued);
    let oq2_id = ev2.operator_question_id.clone().unwrap();

    // A third distinct execution submits a question while Execution A's card is open and Execution B is queued:
    // must not collide with operator_questions_one_open_per_item or evict Execution A's open card.
    let third = start_chore_execution(&db, &chore.id);
    let q3 = sample_question("Should we bump the minimum TLS version?");
    submit_run_done_question(&db, &third, &chore.id, &q3, true, "active-three-3");
    let ev2_after = db.get_gatekeeper_event(&ev2.id).unwrap().unwrap();
    assert_eq!(ev2_after.state, GatekeeperEventState::Resolved);
    assert_eq!(
        ev2_after.disposition,
        Some(GatekeeperDisposition::SupersededByNewerEvent)
    );
    assert!(
        ev2_after
            .decision_summary
            .as_deref()
            .is_some_and(|s| s.contains("queued behind open card")),
        "superseded queued question should note it remains queued behind open card, got {:?}",
        ev2_after.decision_summary
    );
    let ev3 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(ev3.execution_id, third);
    assert_eq!(ev3.trigger_kind, GatekeeperTriggerKind::OperatorQuestion);
    assert_eq!(ev3.state, GatekeeperEventState::Queued);

    // Redeclaration from Execution B must also see Execution A's open card and succeed without collision.
    let q2_redeclared = sample_question("Rotate the signing key before the weekend deploy?");
    submit_run_done_question(&db, &second, &chore.id, &q2_redeclared, true, "active-two-redeclare");
    let ev2_redeclared = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(ev2_redeclared.execution_id, second);
    assert_eq!(ev2_redeclared.trigger_kind, GatekeeperTriggerKind::OperatorQuestion);
    assert_eq!(ev2_redeclared.state, GatekeeperEventState::Queued);
    assert_ne!(ev2_redeclared.operator_question_id.as_deref(), Some(oq2_id.as_str()));

    // Execution A's open card remained untouched throughout.
    let task_after = load_task(&db, &chore.id);
    assert_eq!(
        task_after.operator_question.as_ref().map(|q| q.id.as_str()),
        Some(oq1_id.as_str())
    );

    let groups = db
        .list_attention_groups(&chore.product_id, None, None, Some("question"), None)
        .unwrap();
    assert!(
        groups.is_empty(),
        "parkable questions behind an open card must never be demoted to Notifications"
    );
}

#[test]
fn second_execution_parkable_question_reaches_card_surface_on_timeout_and_cap_passthrough() {
    // 1. Timeout passthrough: Execution B's parkable question times out while Execution A holds
    // the open card, stays queued without firing a Notifications attention, and promotes onto
    // the Kanban card surface as soon as Execution A's card is answered.
    {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Timeout passthrough behind open card");
        let exec_a = start_chore_execution(&db, &chore.id);
        let exec_b = start_chore_execution(&db, &chore.id);

        let qa = sample_question("Approve database index rebuild?");
        submit_run_done_question(&db, &exec_a, &chore.id, &qa, true, "to-a");
        let oq_a_id = db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .unwrap()
            .operator_question_id
            .unwrap();

        let qb = sample_question("Enable strict schema validation?");
        submit_run_done_question(&db, &exec_b, &chore.id, &qb, true, "to-b");
        let ev_b = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
        let oq_b_id = ev_b.operator_question_id.clone().unwrap();

        // Backdate Execution B's event and drive it to passthrough_timeout.
        {
            let conn = db.connect().unwrap();
            let old = (boss_engine_utils::epoch_time::now_epoch_secs() - 600).to_string();
            conn.execute(
                "UPDATE gatekeeper_events SET created_at = ?2 WHERE id = ?1",
                params![ev_b.id, old],
            )
            .unwrap();
        }
        let promoted = db
            .promote_overdue_gatekeeper_events(boss_engine_utils::epoch_time::now_epoch_secs(), 120, 120)
            .unwrap();
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].disposition, GatekeeperDisposition::PassthroughTimeout);
        assert!(
            promoted[0].question_attention.is_none(),
            "parkable question behind open card must not fall back to Notifications on timeout"
        );
        assert!(
            db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            load_task(&db, &chore.id)
                .operator_question
                .as_ref()
                .map(|q| q.id.as_str()),
            Some(oq_a_id.as_str())
        );

        // Answering Execution A's card frees the slot and promotes Execution B's question onto the card.
        db.answer_operator_question(&oq_a_id, OperatorAnswer::YesNo { value: true })
            .unwrap();
        let after_answer = load_task(&db, &chore.id);
        let next_card = after_answer
            .operator_question
            .as_ref()
            .expect("queued parkable question must promote onto the Kanban card once the slot frees");
        assert_eq!(next_card.id.as_str(), oq_b_id.as_str());
        assert_eq!(next_card.text, qb.text);
        assert_eq!(
            next_card.provenance.as_deref().map(|p| p.origin),
            Some(OperatorQuestionProvenanceOrigin::PassthroughTimeout)
        );
        assert!(
            db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
                .unwrap()
                .is_empty()
        );
    }

    // 2. Cap passthrough (storm rate limit): Execution B's parkable question hits the hourly
    // storm cap while Execution A holds the open card, stays queued without firing a Notifications
    // attention, and promotes onto the Kanban card once Execution A's card is answered.
    {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, product.id, "Cap passthrough behind open card");
        let exec_a = start_chore_execution(&db, &chore.id);
        let exec_b = start_chore_execution(&db, &chore.id);

        let qa = sample_question("Approve switching queue backend?");
        submit_run_done_question(&db, &exec_a, &chore.id, &qa, true, "cap-a");
        let oq_a_id = db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .unwrap()
            .operator_question_id
            .unwrap();

        // Seed resolved events within the storm window so the next ingress hits PassthroughRateLimit.
        {
            let conn = db.connect().unwrap();
            let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
            for i in 0..crate::gatekeeper::MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR {
                conn.execute(
                    "INSERT INTO gatekeeper_events (
                        id, work_item_id, product_id, execution_id, trigger_kind,
                        original_payload_json, task_snapshot_updated_at, task_description_sha256,
                        state, disposition, created_at, resolved_at
                     ) VALUES (?1, ?2, ?3, ?4, 'live_blocked', '{}', ?5, 'sha', 'resolved', 'superseded_by_newer_event', ?5, ?5)",
                    params![format!("gk_seed_{i}"), chore.id, chore.product_id, exec_a, now],
                )
                .unwrap();
            }
        }

        let qb = sample_question("Enable automatic retry backoff?");
        submit_run_done_question(&db, &exec_b, &chore.id, &qb, true, "cap-b");
        assert!(
            db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
                .unwrap()
                .is_empty(),
            "capped parkable question behind open card must not fall back to Notifications"
        );
        assert_eq!(
            load_task(&db, &chore.id)
                .operator_question
                .as_ref()
                .map(|q| q.id.as_str()),
            Some(oq_a_id.as_str())
        );

        db.answer_operator_question(&oq_a_id, OperatorAnswer::YesNo { value: true })
            .unwrap();
        let after_answer = load_task(&db, &chore.id);
        let next_card = after_answer
            .operator_question
            .as_ref()
            .expect("capped parkable question must promote onto the Kanban card once the slot frees");
        assert_eq!(next_card.text, qb.text);
        assert_eq!(
            next_card.provenance.as_deref().map(|p| p.origin),
            Some(OperatorQuestionProvenanceOrigin::PassthroughRateLimit)
        );
        assert!(
            db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn lingering_pending_gatekeeper_cleared_on_dedup_link_so_canonical_withdrawal_promotes_link() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let pr_url = "https://github.com/spinyfin/mono/pull/9999";

    let canonical_chore = create_test_chore(&db, product.id.clone(), "Canonical holder");
    let linked_chore = create_test_chore(&db, product.id.clone(), "Linked peer");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id IN (?1, ?3)",
            params![canonical_chore.id, pr_url, linked_chore.id],
        )
        .unwrap();
    }

    // 1. Canonical item has an open owner question.
    let shared_q = sample_question("Copy sandbox.sh onto build-1 through build-4?");
    let canon_exec = start_chore_execution(&db, &canonical_chore.id);
    submit_run_done_question(&db, &canon_exec, &canonical_chore.id, &shared_q, false, "dedup-canon-1");
    db.record_worker_awaiting_operator_answer(&canon_exec, "blocked", &shared_q)
        .unwrap()
        .unwrap();

    // 2. Linked item has a pending_gatekeeper question, then engine churn leaves it lingering.
    let linked_exec1 = start_chore_execution(&db, &linked_chore.id);
    let pending_q = sample_question("Earlier unrelated question on linked item?");
    submit_run_done_question(&db, &linked_exec1, &linked_chore.id, &pending_q, true, "dedup-pend-1");
    db.record_worker_awaiting_operator_answer(&linked_exec1, "blocked", &pending_q)
        .unwrap()
        .unwrap();
    let ev_pending = db
        .get_active_gatekeeper_event_for_item(&linked_chore.id)
        .unwrap()
        .unwrap();
    let oq_pending_id = ev_pending.operator_question_id.clone().unwrap();

    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "engine_retry",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks SET status = 'active', blocked_reason = NULL WHERE id = ?1",
        [&linked_chore.id],
    )
    .unwrap();
    assert_eq!(
        db.list_operator_questions(&linked_chore.id).unwrap()[0].status,
        OperatorQuestionStatus::PendingGatekeeper
    );

    // 3. Linked item's second execution submits a matching question -> deduplicates onto canonical_chore.
    let linked_exec2 = start_chore_execution(&db, &linked_chore.id);
    let payload = serde_json::json!({
        "outcome": "blocked",
        "summary": "blocked on shared question",
        "question": {
            "text": shared_q.text,
            "answer_type": shared_q.answer_type,
            "explanation": shared_q.explanation,
        }
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &linked_exec2,
                work_item_id: &linked_chore.id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "dedup-link-2",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
    assert!(
        outcome.preserved_attentions.is_empty(),
        "dedup linking must keep the prior parkable question on the Kanban card rather than demoting it to Notifications"
    );
    assert!(
        db.list_attention_groups(&linked_chore.product_id, None, None, Some("question"), None)
            .unwrap()
            .is_empty(),
        "no Notifications attention should be filed for a parkable prior question"
    );
    let linked_before_withdraw = load_task(&db, &linked_chore.id);
    let prior_card = linked_before_withdraw
        .operator_question
        .as_ref()
        .expect("prior parkable question must remain a visible open card after dedup linking");
    assert_eq!(prior_card.id.as_str(), oq_pending_id.as_str());
    assert_eq!(
        prior_card.provenance.as_deref().map(|p| p.origin),
        Some(OperatorQuestionProvenanceOrigin::SupersededByNewerEvent)
    );
    db.record_worker_awaiting_operator_answer(&linked_exec2, "blocked", &shared_q)
        .unwrap()
        .unwrap();

    // 4. Withdraw the canonical question: the prior card stays visible, and the linked
    // question queues behind it and promotes to the card once the prior card is answered.
    crate::pr_flow::withdraw_questions(&db.connect().unwrap(), &canonical_chore.id, "restarted_without_answer")
        .unwrap();
    let linked_after_withdraw = load_task(&db, &linked_chore.id);
    assert_eq!(
        linked_after_withdraw.operator_question.as_ref().map(|q| q.id.as_str()),
        Some(oq_pending_id.as_str()),
        "withdrawing the canonical question must not evict the item's own open card"
    );

    db.answer_operator_question(&oq_pending_id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    let after_answer = load_task(&db, &linked_chore.id);
    let promoted = after_answer
        .operator_question
        .as_ref()
        .expect("linked question must promote to an open card once the prior card is answered");
    assert!(
        promoted.id.starts_with("oq_prom_"),
        "expected promoted question id, got {}",
        promoted.id
    );
    assert_eq!(promoted.text, shared_q.text);
}

#[test]
fn preserve_superseded_questions_does_not_claim_promotion_when_row_already_withdrawn() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Stale decision_summary guard");
    let first = start_chore_execution(&db, &chore.id);
    let second = start_chore_execution(&db, &chore.id);

    let q1 = sample_question("First question?");
    submit_run_done_question(&db, &first, &chore.id, &q1, true, "summary-guard-1");
    db.record_worker_awaiting_operator_answer(&first, "blocked", &q1)
        .unwrap()
        .unwrap();
    let ev1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let oq1_id = ev1.operator_question_id.clone().unwrap();

    // Withdrawal retires the event before a newer question can try to promote it.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'manual_test' WHERE id = ?1",
            [&oq1_id],
        )
        .unwrap();

    let q2 = sample_question("Second question?");
    submit_run_done_question(&db, &second, &chore.id, &q2, true, "summary-guard-2");

    let ev1_after = db.get_gatekeeper_event(&ev1.id).unwrap().unwrap();
    assert_eq!(ev1_after.state, GatekeeperEventState::Resolved);
    assert_eq!(ev1_after.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
    assert!(
        !ev1_after
            .decision_summary
            .as_deref()
            .unwrap_or_default()
            .contains("promoted to open card"),
        "decision_summary must not claim promotion when promote_pending_question_to_open_in_tx returned false: {:?}",
        ev1_after.decision_summary
    );
}

#[test]
fn progression_ladder_supersession_returns_preserved_attentions_on_commit_and_rolls_back_cleanly() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Ladder supersession attention");
    let first = start_chore_execution(&db, &chore.id);
    let _second = start_chore_execution(&db, &chore.id);

    let q1 = sample_question("Keep legacy endpoint?");
    submit_run_done_question(&db, &first, &chore.id, &q1, true, "ladder-sup-1");
    let ev1 = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    let oq1_id = ev1.operator_question_id.clone().unwrap();

    // 1. Rollback after `clear_pending_gatekeeper_for_item_in_tx` leaves no persisted attention.
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_ladder_insert BEFORE INSERT ON progression_ladder
             BEGIN SELECT RAISE(ABORT, 'simulated ladder rollback'); END;",
        )
        .unwrap();
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = crate::PendingEvents::new();
        let err = crate::progression_ladder::file_question_with_details(
            &tx,
            &mut pending,
            &chore.id,
            crate::progression_ladder::LadderReason::NoActionStreak,
            Some("ladder rollback test"),
        )
        .expect_err("trigger must abort ladder transaction");
        assert!(err.to_string().contains("simulated ladder rollback"));
        drop(tx);
    }
    let att_count_after_rollback: i64 = db
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM attentions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(att_count_after_rollback, 0);
    assert_eq!(
        db.get_gatekeeper_event(&ev1.id).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );

    // 2. Commit returns the preserved attention in `LadderQuestion.attentions`.
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_ladder_insert;")
        .unwrap();
    let ladder_q = {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        let mut pending = crate::PendingEvents::new();
        let q = crate::progression_ladder::file_question_with_details(
            &tx,
            &mut pending,
            &chore.id,
            crate::progression_ladder::LadderReason::NoActionStreak,
            Some("ladder commit test"),
        )
        .unwrap();
        tx.commit().unwrap();
        q
    };
    assert_eq!(ladder_q.attentions.len(), 1);
    let (attention, group) = &ladder_q.attentions[0];
    assert_eq!(group.product_id, product.id);
    assert_eq!(group.grouping_key, format!("worker_question|{first}|{oq1_id}"));
    assert_eq!(
        db.list_attentions_for_group(&group.id).unwrap(),
        vec![attention.clone()]
    );
    assert_eq!(
        db.get_gatekeeper_event(&ev1.id).unwrap().unwrap().disposition,
        Some(GatekeeperDisposition::SupersededByNewerEvent)
    );
}

fn seed_evaluating_live_event(db: &WorkDb, spawn_token: &str) -> String {
    let product = create_test_product(db);
    let chore = create_test_chore(db, product.id, "Session-end requeue");
    let exec_id = start_chore_execution(db, &chore.id);
    db.enqueue_gatekeeper_live_signal(&exec_id, GatekeeperTriggerKind::LiveBlocked, "needs help")
        .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some(spawn_token))
        .unwrap()
        .unwrap();
    event.id
}

#[test]
fn session_end_requeues_evaluating_event_and_digest_counts_attempts() {
    let (_dir, db) = open_db();
    let event_id = seed_evaluating_live_event(&db, "tok-old");
    let outcome = db
        .requeue_evaluating_gatekeeper_event(&event_id, "background coordinator session ended")
        .unwrap()
        .expect("evaluating event must requeue");
    match outcome {
        GatekeeperSessionEndOutcome::Requeued {
            event_id: id,
            evaluation_attempts,
        } => {
            assert_eq!(id, event_id);
            assert_eq!(evaluation_attempts, 1);
        }
        GatekeeperSessionEndOutcome::Passthrough(_) => panic!("first session end must requeue"),
    }
    let event = db.get_gatekeeper_event(&event_id).unwrap().unwrap();
    assert_eq!(event.state, GatekeeperEventState::Queued);
    assert_eq!(event.evaluation_attempts, 1);
    assert!(event.started_at.is_none());
    assert!(event.coordinator_spawn_token.is_none());
    let actions = db.list_gatekeeper_actions_for_event(&event_id).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action_kind, GatekeeperActionKind::RequeueEvent);
    assert!(
        actions[0].detail_json.contains("background coordinator session ended"),
        "{}",
        actions[0].detail_json
    );

    let digest = db.gatekeeper_digest(None, 20).unwrap();
    assert_eq!(digest.evaluation_requeues, 1);
    assert_eq!(digest.events[0].event.evaluation_attempts, 1);
}

#[test]
fn session_end_requeues_every_evaluating_event_claimed_by_the_dead_session() {
    let (_dir, db) = open_db();
    let first = seed_evaluating_live_event(&db, "tok-dead");
    let second = seed_evaluating_live_event(&db, "tok-dead");
    let other = seed_evaluating_live_event(&db, "tok-live");
    let outcomes = db
        .requeue_evaluating_gatekeeper_events_for_session("tok-dead", "background coordinator session ended")
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|outcome| matches!(
        outcome,
        GatekeeperSessionEndOutcome::Requeued {
            evaluation_attempts: 1,
            ..
        }
    )));
    assert_eq!(
        db.get_gatekeeper_event(&first).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );
    assert_eq!(
        db.get_gatekeeper_event(&second).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );
    let live = db.get_gatekeeper_event(&other).unwrap().unwrap();
    assert_eq!(live.state, GatekeeperEventState::Evaluating);
    assert_eq!(live.evaluation_attempts, 0);
}

#[test]
fn session_end_past_retry_cap_passes_through_with_logged_reason() {
    let (_dir, db) = open_db();
    let event_id = seed_evaluating_live_event(&db, "tok-old");
    for attempt in 1..MAX_GATEKEEPER_EVALUATION_ATTEMPTS {
        db.mark_gatekeeper_event_evaluating(&event_id, Some("tok-old")).unwrap();
        let outcome = db
            .requeue_evaluating_gatekeeper_event(&event_id, "background coordinator session ended")
            .unwrap()
            .expect("under-cap session end must return an outcome");
        match outcome {
            GatekeeperSessionEndOutcome::Requeued {
                evaluation_attempts, ..
            } => assert_eq!(evaluation_attempts, attempt),
            GatekeeperSessionEndOutcome::Passthrough(_) => {
                panic!("attempt {attempt} must requeue under cap {MAX_GATEKEEPER_EVALUATION_ATTEMPTS}")
            }
        }
    }
    db.mark_gatekeeper_event_evaluating(&event_id, Some("tok-old"))
        .unwrap()
        .unwrap();
    let outcome = db
        .requeue_evaluating_gatekeeper_event(&event_id, "background coordinator session ended")
        .unwrap()
        .expect("cap session end must return an outcome");
    let GatekeeperSessionEndOutcome::Passthrough(summary) = outcome else {
        panic!("retry cap must pass through");
    };
    assert_eq!(summary.disposition, GatekeeperDisposition::PassthroughUnavailable);
    let event = db.get_gatekeeper_event(&event_id).unwrap().unwrap();
    assert_eq!(event.state, GatekeeperEventState::Passthrough);
    assert_eq!(event.evaluation_attempts, MAX_GATEKEEPER_EVALUATION_ATTEMPTS);
    let reason = event.decision_summary.expect("passthrough must record the reason");
    assert!(
        reason.contains("evaluation retry cap") && reason.contains("background coordinator session ended"),
        "{reason}"
    );
}

#[test]
fn requeued_event_uses_evaluation_deadline_not_queued_deadline() {
    let (_dir, db) = open_db();
    let event_id = seed_evaluating_live_event(&db, "tok-old");
    db.requeue_evaluating_gatekeeper_event(&event_id, "background coordinator session ended")
        .unwrap();
    let created_at: i64 = db
        .get_gatekeeper_event(&event_id)
        .unwrap()
        .unwrap()
        .created_at
        .parse()
        .unwrap();
    let promoted = db
        .promote_overdue_gatekeeper_events(
            created_at + GATEKEEPER_QUEUED_DEADLINE_SECS + 10,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert!(promoted.is_empty(), "requeued event must outlive the queued deadline");
    assert_eq!(
        db.get_gatekeeper_event(&event_id).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );
    let promoted = db
        .promote_overdue_gatekeeper_events(
            created_at + GATEKEEPER_EVALUATION_DEADLINE_SECS,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].disposition, GatekeeperDisposition::PassthroughTimeout);
}

#[test]
fn followup_proposals_flag_off_preserves_existing_attention_group_behaviour() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Origin chore");
    let exec_id = start_chore_execution(&db, &chore.id);

    let payload = serde_json::json!({
        "proposed_name": "Add retry jitter to client",
        "proposed_description": "Add bounded exponential backoff with jitter.",
        "proposed_effort": "small",
        "proposed_work_kind": "chore",
        "rationale": "Observed transient 5xx responses"
    })
    .to_string();
    let outcome = db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &exec_id,
                work_item_id: &chore.id,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: "fu-flag-off-1",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                bg_coordinator_followup_triage: false,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();

    assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Proposed);
    let (attention, group) = outcome.staged_followup.expect("must still stage into followup group");
    assert_eq!(group.kind, "followup");
    assert_eq!(attention.answer_state, "open");
    assert!(
        db.list_gatekeeper_events_for_item(&chore.id).unwrap().is_empty(),
        "flag off must not enqueue any gatekeeper event"
    );
}

#[test]
fn followup_proposals_batch_delivery_accept_dedup_reject_forward_and_audit() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.id.clone(),
            name: "Target Project".to_owned(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let origin = create_test_chore(&db, product.id.clone(), "Origin delivery chore");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![origin.id, "https://github.com/spinyfin/mono/pull/912"],
        )
        .unwrap();
    let exec_id = start_chore_execution(&db, &origin.id);

    // Seed an existing open chore to verify duplicate rejection on accept.
    let existing_dup = create_test_chore(&db, product.id.clone(), "Already tracked chore");

    let flags = ProposalApplyFlags {
        background_coordinator: true,
        bg_coordinator_followup_triage: true,
        ..ProposalApplyFlags::default()
    };
    let submit = |key: &str, name: &str, desc: &str, kind: &str| {
        let payload = serde_json::json!({
            "proposed_name": name,
            "proposed_description": desc,
            "proposed_effort": "small",
            "proposed_work_kind": kind,
            "rationale": "Found during implementation"
        })
        .to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &exec_id,
                work_item_id: &origin.id,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: key,
            },
            flags,
        )
        .unwrap()
        .unwrap()
    };

    let p1 = submit("fu-1", "Harden parser timeout", "Cap regex backtracking.", "task");
    let p2 = submit("fu-2", "Already tracked chore", "Duplicate of existing work.", "chore");
    let p3 = submit(
        "fu-3",
        "Change retention policy",
        "Drop old logs after 7 days.",
        "chore",
    );
    let group_id = p1.staged_followup.as_ref().unwrap().1.id.clone();

    let p4 = submit("fu-4", "Improve parser diagnostics", "Report input offsets.", "chore");

    // All four proposals coalesce into ONE queued `followup_proposals` event.
    let events = db.list_gatekeeper_events_for_item(&origin.id).unwrap();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.trigger_kind, GatekeeperTriggerKind::FollowupProposals);
    assert_eq!(ev.state, GatekeeperEventState::Queued);
    let batch_payload: serde_json::Value = serde_json::from_str(&ev.original_payload_json).unwrap();
    assert_eq!(batch_payload["group_id"], group_id);
    assert_eq!(batch_payload["proposals"].as_array().unwrap().len(), 4);

    // Originating task moving to `done` must NOT supersede the active followup_proposals event.
    crate::task_status_audit::execute(
        &db.connect().unwrap(),
        "merge",
        "engine",
        "UPDATE tasks SET status = 'done' WHERE id = ?1",
        [&origin.id],
    )
    .unwrap();
    assert_eq!(
        db.get_gatekeeper_event(&ev.id).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );

    // Claim the event for evaluation.
    db.mark_gatekeeper_event_evaluating(&ev.id, Some("tok-followup"))
        .unwrap()
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: ev.id.clone(),
        spawn_token: "tok-followup".to_owned(),
    };

    // Cannot resolve while untriaged open proposals remain.
    let err = db
        .resolve_gatekeeper_event(
            &binding,
            "premature",
            boss_protocol::GatekeeperResolution::Answer { answer: None },
        )
        .unwrap_err();
    assert!(err.to_string().contains("untriaged open proposal"), "{err}");

    // 1. Accept p1 with edits (name, description, target project).
    let accepted = db
        .triage_followup_proposal(
            &binding,
            &p1.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                overrides: boss_protocol::FollowupMemberOverride::builder()
                    .name("Harden parser timeout bounds")
                    .description("Cap regex backtracking and add unit tests.")
                    .project_id(&project.id)
                    .build(),
                reason: Some("Verified unfixed in parser".to_owned()),
            },
        )
        .unwrap();
    let created_id = accepted.created_task_id.expect("accept must create a task");
    let created_task = match db.get_work_item(&created_id).unwrap() {
        boss_protocol::WorkItem::Task(t) => t,
        other => panic!("expected project task, got {other:?}"),
    };
    assert!(
        !created_task.autostart,
        "automatically accepted follow-up must have autostart off"
    );
    assert_eq!(created_task.status, TaskStatus::Todo);
    assert_eq!(created_task.name, "Harden parser timeout bounds");
    assert_eq!(created_task.project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(created_task.origin_task_short_id, origin.short_id);
    assert_eq!(created_task.origin_pr_number, Some(912));
    assert_eq!(
        created_task.created_via,
        format!(
            "{}{}",
            boss_protocol::CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX,
            p1.proposal.id
        )
    );
    assert!(
        created_task
            .description
            .contains("Automatically accepted from worker follow-up"),
        "{}",
        created_task.description
    );
    assert_eq!(created_task.effort_level, Some(boss_protocol::EffortLevel::Small));
    assert!(created_task.reasoning.is_some());
    let p1_stored = db
        .list_worker_proposals(None, Some(&origin.id), None, None, None)
        .unwrap();
    let p1_row = p1_stored.iter().find(|p| p.id == p1.proposal.id).unwrap();
    assert_eq!(p1_row.state, boss_protocol::ProposalState::Applied);
    assert_eq!(p1_row.decided_by, Some(boss_protocol::ProposalDecider::Coordinator));
    assert_eq!(p1_row.applied_ref.as_deref(), Some(created_id.as_str()));

    db.triage_followup_proposal(
        &binding,
        &p4.proposal.id,
        boss_protocol::GatekeeperFollowupAction::Accept {
            overrides: Default::default(),
            reason: None,
        },
    )
    .unwrap();

    // 2. Dedup blocks accepting p2 (same title as existing_dup); rejecting records the reason.
    let dup_err = db
        .triage_followup_proposal(
            &binding,
            &p2.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Accept {
                overrides: Default::default(),
                reason: None,
            },
        )
        .unwrap_err();
    assert!(
        dup_err.to_string().contains("duplicate follow-up proposal") && dup_err.to_string().contains(&existing_dup.id),
        "{dup_err}"
    );
    let reject_reason = format!("Duplicate of existing chore {}", existing_dup.short_label());
    db.triage_followup_proposal(
        &binding,
        &p2.proposal.id,
        boss_protocol::GatekeeperFollowupAction::Reject {
            reason: reject_reason.clone(),
        },
    )
    .unwrap();
    let p2_row = db
        .list_worker_proposals(None, Some(&origin.id), Some(ProposalKind::FollowupTask), None, None)
        .unwrap()
        .into_iter()
        .find(|p| p.id == p2.proposal.id)
        .unwrap();
    assert_eq!(p2_row.state, boss_protocol::ProposalState::Rejected);
    assert_eq!(p2_row.decided_by, Some(boss_protocol::ProposalDecider::Coordinator));
    assert_eq!(p2_row.decision_reason.as_deref(), Some(reject_reason.as_str()));
    let members = db.list_attentions_for_group(&group_id).unwrap();
    let m2 = members
        .iter()
        .find(|m| m.source_proposal_id.as_deref() == Some(p2.proposal.id.as_str()))
        .unwrap();
    assert_eq!(m2.answer_state, "dismissed");
    assert_eq!(m2.answer.as_deref(), Some(reject_reason.as_str()));

    // 3. Forward p3 to the human as a decision card.
    let card_question = sample_question("Approve changing log retention to 7 days?");
    let forwarded = db
        .triage_followup_proposal(
            &binding,
            &p3.proposal.id,
            boss_protocol::GatekeeperFollowupAction::Forward {
                question: Box::new(card_question.clone()),
                overrides: Default::default(),
            },
        )
        .unwrap();
    let card_task_id = forwarded.created_task_id.expect("forward must create a card task");
    let card_task = match db.get_work_item(&card_task_id).unwrap() {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t,
        other => panic!("expected card chore, got {other:?}"),
    };
    assert_eq!(card_task.status, TaskStatus::Blocked);
    assert_eq!(card_task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    assert!(!card_task.autostart);
    assert_eq!(
        card_task.created_via,
        format!(
            "{}{}",
            boss_protocol::CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX,
            p3.proposal.id
        )
    );
    assert!(card_task.operator_question.is_some());

    // Resolve the batch event now that all 4 proposals are decided.
    let detail = db
        .resolve_gatekeeper_event(
            &binding,
            "Accepted 2 parked follow-ups, rejected 1 duplicate, forwarded 1 policy question",
            boss_protocol::GatekeeperResolution::Answer { answer: None },
        )
        .unwrap();
    assert_eq!(detail.event.state, GatekeeperEventState::Resolved);
    assert_eq!(detail.event.disposition, Some(GatekeeperDisposition::RaisedCard));
    let action_kinds: Vec<_> = detail.actions.iter().map(|a| a.action_kind).collect();
    assert!(action_kinds.contains(&boss_protocol::GatekeeperActionKind::CreateFollowup));
    assert!(action_kinds.contains(&boss_protocol::GatekeeperActionKind::RejectFollowupProposal));
    assert!(action_kinds.contains(&boss_protocol::GatekeeperActionKind::RaiseCard));
    assert!(action_kinds.contains(&boss_protocol::GatekeeperActionKind::ResolveEvent));

    // Audit visibility via gatekeeper_digest.
    let digest = db.gatekeeper_digest(Some(&product.id), 10).unwrap();
    assert_eq!(digest.events.len(), 1);
    assert_eq!(digest.events[0].event.id, ev.id);

    // Card provenance projects `raised_by_coordinator` once event is resolved.
    let card_after = match db.get_work_item(&card_task_id).unwrap() {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t,
        other => panic!("expected card chore, got {other:?}"),
    };
    let prov = card_after.operator_question.unwrap().provenance.unwrap();
    assert_eq!(
        prov.origin,
        boss_protocol::OperatorQuestionProvenanceOrigin::RaisedByCoordinator
    );

    // Human answers Yes on the forwarded card -> task lands parked in backlog & proposal marked applied.
    db.answer_operator_question(&card_task_id, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    let card_accepted = match db.get_work_item(&card_task_id).unwrap() {
        boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t,
        other => panic!("expected card chore, got {other:?}"),
    };
    assert_eq!(card_accepted.status, TaskStatus::Todo);
    assert!(!card_accepted.autostart);
    let p3_row = db
        .list_worker_proposals(None, Some(&origin.id), Some(ProposalKind::FollowupTask), None, None)
        .unwrap()
        .into_iter()
        .find(|p| p.id == p3.proposal.id)
        .unwrap();
    assert_eq!(p3_row.state, boss_protocol::ProposalState::Applied);
    assert_eq!(p3_row.decided_by, Some(boss_protocol::ProposalDecider::Human));
    assert_eq!(p3_row.applied_ref.as_deref(), Some(card_task_id.as_str()));

    // Group is actioned with the accepted task recorded.
    let final_group = db.get_attention_group(&group_id).unwrap();
    assert_eq!(final_group.state, "actioned");
}

#[test]
fn enqueue_pending_followup_batches_picks_up_existing_open_groups_and_does_not_requeue_passthrough() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let origin = create_test_chore(&db, product.id.clone(), "Backfill origin");
    let exec_id = start_chore_execution(&db, &origin.id);

    // Stage a proposal with triage flag OFF (no gatekeeper event yet).
    let payload = serde_json::json!({
        "proposed_name": "Clean up dead helper",
        "proposed_description": "Remove unused helper function.",
        "rationale": "Spotted while editing nearby code"
    })
    .to_string();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &exec_id,
            work_item_id: &origin.id,
            kind: ProposalKind::FollowupTask,
            payload_json: &payload,
            idempotency_key: "fu-sweep-1",
        },
        ProposalApplyFlags::default(),
    )
    .unwrap()
    .unwrap();
    assert!(db.list_gatekeeper_events_for_item(&origin.id).unwrap().is_empty());

    // Once triage is enabled, the sweep picks up the pending batch once.
    let first = db.enqueue_pending_followup_batches().unwrap();
    assert_eq!(first.len(), 1);
    assert!(db.enqueue_pending_followup_batches().unwrap().is_empty());

    // If that event fails open (passthrough), the sweep does NOT re-enqueue in a loop.
    db.promote_gatekeeper_event_passthrough(&first[0], GatekeeperDisposition::PassthroughTimeout)
        .unwrap();
    assert!(db.enqueue_pending_followup_batches().unwrap().is_empty());
}

#[path = "gatekeeper_withdrawal_tests.rs"]
mod withdrawal;

#[test]
fn every_trigger_kind_passthrough_yields_visible_actionable_card_on_immediate_and_deferred_paths() {
    for &kind in GatekeeperTriggerKind::ALL {
        for immediate in [false, true] {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let chore = create_test_chore(
                &db,
                product.id.clone(),
                format!("Passthrough {kind} immediate={immediate}"),
            );
            let pr_url = "https://github.com/spinyfin/mono/pull/4373";
            {
                let conn = db.connect().unwrap();
                conn.execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![chore.id, pr_url])
                    .unwrap();
            }
            let exec = start_chore_execution(&db, &chore.id);
            if immediate {
                db.set_bg_coordinator_available(false).unwrap();
            }

            let verbatim_reason = format!("Verbatim blocker for {kind} (immediate={immediate})");
            match kind {
                GatekeeperTriggerKind::OperatorQuestion => {
                    let q = sample_question("Approve switching schema version?");
                    submit_run_done_question(&db, &exec, &chore.id, &q, true, "all-oq");
                    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
                        .unwrap()
                        .unwrap();
                }
                GatekeeperTriggerKind::UnparkableQuestion => {
                    db.connect()
                        .unwrap()
                        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore.id])
                        .unwrap();
                    let q = sample_question("Proceed with helper retry?");
                    submit_run_done_question(&db, &exec, &chore.id, &q, true, "all-unparkable");
                    db.record_worker_awaiting_operator_answer(&exec, "blocked", &q)
                        .unwrap()
                        .unwrap();
                }
                GatekeeperTriggerKind::DeclaredBlocked => {
                    db.record_worker_failure_with_gatekeeper(
                        &exec,
                        &verbatim_reason,
                        WorkerFailureBasis::DeclaredBlocked,
                        true,
                    )
                    .unwrap()
                    .unwrap();
                }
                GatekeeperTriggerKind::LiveBlocked => {
                    let payload = serde_json::to_string(&BlockedProposalPayload {
                        reason: verbatim_reason.clone(),
                    })
                    .unwrap();
                    db.submit_worker_proposal_with_apply_flags(
                        SubmitWorkerProposalInput {
                            execution_id: &exec,
                            work_item_id: &chore.id,
                            kind: ProposalKind::Blocked,
                            payload_json: &payload,
                            idempotency_key: "all-live-blocked",
                        },
                        ProposalApplyFlags {
                            pr_created_proposals_seam: false,
                            background_coordinator: true,
                        },
                    )
                    .unwrap()
                    .unwrap();
                }
                GatekeeperTriggerKind::EffortEscalation => {
                    let payload = serde_json::to_string(&EffortEscalationProposalPayload {
                        requested_level: EffortLevel::Large,
                        reason: verbatim_reason.clone(),
                    })
                    .unwrap();
                    db.submit_worker_proposal_with_apply_flags(
                        SubmitWorkerProposalInput {
                            execution_id: &exec,
                            work_item_id: &chore.id,
                            kind: ProposalKind::EffortEscalation,
                            payload_json: &payload,
                            idempotency_key: "all-effort",
                        },
                        ProposalApplyFlags {
                            pr_created_proposals_seam: false,
                            background_coordinator: true,
                        },
                    )
                    .unwrap()
                    .unwrap();
                }
            }

            if kind == GatekeeperTriggerKind::UnparkableQuestion {
                if !immediate {
                    assert!(db.promote_all_active_gatekeeper_events_unavailable().unwrap().is_empty());
                }
                let events = db.list_gatekeeper_events_for_item(&chore.id).unwrap();
                assert_eq!(events.len(), 1);
                let ev = &events[0];
                assert_eq!(ev.trigger_kind, kind);
                assert_eq!(ev.state, GatekeeperEventState::Resolved);
                assert_eq!(ev.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
                let after = load_task(&db, &chore.id);
                assert_eq!(after.status, TaskStatus::InReview);
                assert!(after.operator_question.is_none());
                assert_eq!(
                    db.list_attention_groups(&chore.product_id, None, None, Some("question"), None)
                        .unwrap()
                        .len(),
                    1
                );
                continue;
            }

            if !immediate {
                let promoted = db.promote_all_active_gatekeeper_events_unavailable().unwrap();
                assert_eq!(promoted.len(), 1, "expected 1 promoted event for {kind}");
                assert!(promoted[0].question_attention.is_none());
            }

            let events = db.list_gatekeeper_events_for_item(&chore.id).unwrap();
            assert_eq!(
                events.len(),
                1,
                "expected 1 gatekeeper event for {kind} immediate={immediate}"
            );
            let ev = &events[0];
            assert_eq!(ev.trigger_kind, kind);
            assert_eq!(ev.state, GatekeeperEventState::Passthrough);
            assert_eq!(ev.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));

            let after = load_task(&db, &chore.id);
            assert_eq!(after.status, TaskStatus::Blocked, "{kind} immediate={immediate}");
            assert_eq!(
                after.blocked_reason.as_deref(),
                Some("awaiting_operator_answer"),
                "{kind} immediate={immediate}"
            );
            let card = after
                .operator_question
                .unwrap_or_else(|| panic!("passthrough for {kind} (immediate={immediate}) must yield a visible card"));
            assert_eq!(ev.result_question_id.as_deref(), Some(card.id.as_str()));
            assert_eq!(
                card.provenance.as_deref().map(|p| p.origin),
                Some(OperatorQuestionProvenanceOrigin::PassthroughUnavailable)
            );

            if matches!(
                kind,
                GatekeeperTriggerKind::DeclaredBlocked
                    | GatekeeperTriggerKind::LiveBlocked
                    | GatekeeperTriggerKind::EffortEscalation
            ) {
                assert!(
                    card.explanation.contains(&verbatim_reason),
                    "card for {kind} must carry worker reason verbatim: {}",
                    card.explanation
                );
                let OperatorAnswerType::MultipleChoice { options, subject, .. } = &card.answer_type else {
                    panic!("synthesized passthrough card for {kind} must be multiple_choice");
                };
                let dispositions: Vec<_> = options.iter().map(|o| o.disposition).collect();
                assert_eq!(
                    dispositions,
                    vec![
                        boss_protocol::ChoiceDisposition::Resume,
                        boss_protocol::ChoiceDisposition::LinkPrerequisite,
                        boss_protocol::ChoiceDisposition::Park,
                        boss_protocol::ChoiceDisposition::Archive,
                    ]
                );
                let subj = subject.as_ref().expect("synthesized card must carry subject");
                assert_eq!(subj.work_item_id.as_deref(), Some(chore.id.as_str()));
                assert_eq!(subj.pr_url.as_deref(), Some(pr_url));
                assert_eq!(subj.pr_number, Some(4373));
            }
        }
    }
}

#[test]
fn passthrough_invariant_fails_loudly_when_card_cannot_be_created() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Invariant failure check");
    let exec = start_chore_execution(&db, &chore.id);

    db.record_worker_failure_with_gatekeeper(
        &exec,
        "Cannot proceed without dependency order",
        WorkerFailureBasis::DeclaredBlocked,
        true,
    )
    .unwrap()
    .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();

    // Block card insertion with a SQLite trigger to simulate a broken card path:
    // passthrough promotion must fail loudly and roll back rather than leaving
    // a cardless `passthrough` event.
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_passthrough_card BEFORE INSERT ON operator_questions
             BEGIN SELECT RAISE(ABORT, 'simulated card creation failure'); END;",
        )
        .unwrap();

    let err = db
        .promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughUnavailable)
        .expect_err("passthrough must fail loudly when card creation fails");
    assert!(
        err.to_string().contains("simulated card creation failure"),
        "unexpected error: {err:#}"
    );
    let ev_after = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert_eq!(
        ev_after.state,
        GatekeeperEventState::Queued,
        "failed passthrough must roll back instead of leaving a cardless passthrough row"
    );

    // Also verify `materialize_passthrough_card_in_tx` fails loudly on a terminal work item.
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_passthrough_card;")
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&chore.id])
        .unwrap();
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    let mut pending = crate::PendingEvents::new();
    let mut synthetic_event = ev_after;
    synthetic_event.state = GatekeeperEventState::Passthrough;
    let err =
        crate::gatekeeper_passthrough::materialize_passthrough_card_in_tx(&tx, &mut pending, &synthetic_event, "200")
            .expect_err("materializing a passthrough card on a terminal task must fail loudly");
    assert!(
        err.to_string().contains("deleted or terminal"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn passthrough_blocked_card_actions_unblock_with_guidance_link_prerequisite_cycle_and_cancel() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);

    // Reproduce a review revision for PR #4373 blocked on ordering with PR #4357.
    let parent_4373 = create_test_chore(&db, product.id.clone(), "Parent PR 4373");
    let prereq_4357 = create_test_chore(&db, product.id.clone(), "Prerequisite PR 4357");
    let cyclic_item = create_test_chore(&db, product.id.clone(), "Cyclic dependent");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4373', repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&parent_4373.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4357', repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&prereq_4357.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4400', repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            [&cyclic_item.id],
        )
        .unwrap();
    }
    let rev_id = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(parent_4373.id.clone())
                .name("Review revision for #4373")
                .description("Address finding C1")
                .build(),
            &checker,
        )
        .unwrap()
        .id;
    // Make `cyclic_item` depend on `rev_id` so linking `cyclic_item` as a prereq of `rev_id` would cycle.
    db.add_dependency(boss_protocol::AddDependencyInput {
        dependent: cyclic_item.id.clone(),
        prerequisite: rev_id.clone(),
        relation: Some("blocks".into()),
    })
    .unwrap();

    db.set_bg_coordinator_available(false).unwrap();
    let rev_exec = start_chore_execution(&db, &rev_id);
    let reason = "Resolve the dependency order between #4357 and #4373 before implementing finding C1";
    db.record_worker_failure_with_gatekeeper(&rev_exec, reason, WorkerFailureBasis::DeclaredBlocked, true)
        .unwrap()
        .unwrap();

    let blocked_rev = load_task(&db, &rev_id);
    assert_eq!(blocked_rev.status, TaskStatus::Blocked);
    assert_eq!(blocked_rev.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = blocked_rev
        .operator_question
        .expect("revision declared_blocked passthrough must produce visible card");
    assert!(card.explanation.contains(reason), "{}", card.explanation);
    let OperatorAnswerType::MultipleChoice { subject, .. } = &card.answer_type else {
        panic!("expected multiple choice");
    };
    let subj = subject.as_ref().expect("subject must inherit chain-root PR");
    assert_eq!(subj.pr_number, Some(4373));
    assert_eq!(
        subj.pr_url.as_deref(),
        Some("https://github.com/spinyfin/mono/pull/4373")
    );

    // 1. Linking a cyclic prerequisite is refused cleanly without closing the card.
    let cycle_err = db
        .answer_operator_question_with(
            &card.id,
            OperatorAnswer::GuidedChoice {
                value: boss_protocol::PASSTHROUGH_CHOICE_LINK_PREREQUISITE.into(),
                guidance: None,
                prerequisite: Some("#4400".into()),
            },
            &checker,
        )
        .expect_err("linking a cyclic prerequisite must fail validation");
    assert!(
        cycle_err.to_string().contains("cycle"),
        "expected cycle error, got: {cycle_err:#}"
    );
    assert!(load_task(&db, &rev_id).operator_question.is_some());

    // 2. Linking a valid prerequisite (#4357) with optional guidance succeeds and parks behind it.
    let outcome = db
        .answer_operator_question_with(
            &card.id,
            OperatorAnswer::GuidedChoice {
                value: boss_protocol::PASSTHROUGH_CHOICE_LINK_PREREQUISITE.into(),
                guidance: Some("Rebase onto #4357 once it merges".into()),
                prerequisite: Some("#4357".into()),
            },
            &checker,
        )
        .unwrap();
    assert_eq!(
        outcome.prerequisite_work_item_id.as_deref(),
        Some(prereq_4357.id.as_str())
    );
    let after_link = load_task(&db, &rev_id);
    assert_eq!(after_link.blocked_reason.as_deref(), Some("dependency"));
    assert!(after_link.description.contains("Rebase onto #4357 once it merges"));

    // 3. Unblock with guidance on a live-blocked passthrough card records guidance,
    // resolves the open worker_blocked attention, stops the stalled live execution, and restarts.
    let live_chore = create_test_chore(&db, product.id.clone(), "Live blocked item");
    let live_exec = start_chore_execution(&db, &live_chore.id);
    let blk_payload = serde_json::to_string(&BlockedProposalPayload {
        reason: "Need API endpoint choice".to_owned(),
    })
    .unwrap();
    db.submit_worker_proposal_with_apply_flags(
        SubmitWorkerProposalInput {
            execution_id: &live_exec,
            work_item_id: &live_chore.id,
            kind: ProposalKind::Blocked,
            payload_json: &blk_payload,
            idempotency_key: "live-blk-guidance",
        },
        ProposalApplyFlags {
            pr_created_proposals_seam: false,
            background_coordinator: true,
        },
    )
    .unwrap()
    .unwrap();
    let live_card = load_task(&db, &live_chore.id)
        .operator_question
        .expect("live_blocked passthrough must produce visible card");
    let unblock = db
        .answer_operator_question_with(
            &live_card.id,
            OperatorAnswer::GuidedChoice {
                value: boss_protocol::PASSTHROUGH_CHOICE_UNBLOCK.into(),
                guidance: Some("Use the v2 endpoint and skip legacy fallback.".into()),
                prerequisite: None,
            },
            &checker,
        )
        .unwrap();
    assert!(
        unblock.stopped_execution_ids.contains(&live_exec),
        "unblocking a live-blocked passthrough card must release the stalled live execution"
    );
    let after_unblock = load_task(&db, &live_chore.id);
    assert_eq!(after_unblock.status, TaskStatus::Todo);
    assert!(
        after_unblock
            .description
            .contains("Use the v2 endpoint and skip legacy fallback."),
        "{}",
        after_unblock.description
    );
    let open_live_attentions: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_attention_items WHERE execution_id = ?1 AND status = 'open'",
            [&live_exec],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open_live_attentions, 0);

    // 4. Cancel archives the work item.
    let cancel_chore = create_test_chore(&db, product.id, "Cancel passthrough item");
    let cancel_exec = start_chore_execution(&db, &cancel_chore.id);
    db.record_worker_failure_with_gatekeeper(
        &cancel_exec,
        "Work is obsolete",
        WorkerFailureBasis::DeclaredBlocked,
        true,
    )
    .unwrap()
    .unwrap();
    let cancel_card = load_task(&db, &cancel_chore.id)
        .operator_question
        .expect("declared_blocked passthrough card");
    db.answer_operator_question_with(
        &cancel_card.id,
        OperatorAnswer::MultipleChoice {
            value: boss_protocol::PASSTHROUGH_CHOICE_CANCEL.into(),
        },
        &checker,
    )
    .unwrap();
    assert_eq!(load_task(&db, &cancel_chore.id).status, TaskStatus::Archived);
}

#[test]
fn startup_backfill_creates_cards_for_blocked_passthrough_items_and_is_idempotent() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let checker = crate::FakePrStateChecker::always(crate::PrOpenState::Open);

    // 1. Stuck revision matching the pre-fix production state (blocked: worker_failed,
    //    passthrough declared_blocked event with result_question_id = NULL, zero cards).
    let parent = create_test_chore(&db, product.id.clone(), "Parent PR #4373");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/4373' WHERE id = ?1",
            [&parent.id],
        )
        .unwrap();
    let stuck_id = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .name("Stuck review revision")
                .description("Implement finding C1")
                .build(),
            &checker,
        )
        .unwrap()
        .id;
    let stuck_exec = start_chore_execution(&db, &stuck_id);
    let reason = "Resolve the dependency order between #4357 and #4373 before implementing finding C1";
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed', blocked_detail = ?2 WHERE id = ?1",
            params![stuck_id, reason],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', created_at = '100' WHERE work_item_id = ?1",
            [&stuck_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                id, work_item_id, product_id, execution_id, trigger_kind,
                original_payload_json, task_snapshot_updated_at, task_description_sha256,
                state, disposition, created_at, resolved_at
             ) VALUES (
                'gk_backfill_stuck', ?1, ?2, ?3, 'declared_blocked', ?4, '100', 'sha',
                'passthrough', 'passthrough_unavailable', '100', '100'
             )",
            params![
                stuck_id,
                product.id,
                stuck_exec,
                serde_json::json!({"execution_id": stuck_exec, "diagnostic": reason}).to_string()
            ],
        )
        .unwrap();
    }

    // 2. Historical passthrough superseded by a later execution must NOT be backfilled.
    let newer_chore = create_test_chore(&db, product.id.clone(), "Retried after old passthrough");
    let old_exec = start_chore_execution(&db, &newer_chore.id);
    let new_exec = start_chore_execution(&db, &newer_chore.id);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&newer_chore.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', created_at = '100' WHERE id = ?1",
            [&old_exec],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', created_at = '200', started_at = '200' WHERE id = ?1",
            [&new_exec],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (
                id, work_item_id, product_id, execution_id, trigger_kind,
                original_payload_json, task_snapshot_updated_at, task_description_sha256,
                state, disposition, created_at, resolved_at
             ) VALUES (
                'gk_backfill_old', ?1, ?2, ?3, 'declared_blocked', '{\"diagnostic\":\"stale\"}', '100', 'sha',
                'passthrough', 'passthrough_unavailable', '100', '100'
             )",
            params![newer_chore.id, product.id, old_exec],
        )
        .unwrap();
    }

    let backfilled = db.backfill_passthrough_cards_on_startup().unwrap();
    assert_eq!(backfilled.len(), 1);
    assert_eq!(backfilled[0].event_id, "gk_backfill_stuck");
    assert_eq!(backfilled[0].work_item_id, stuck_id);

    let after = load_task(&db, &stuck_id);
    assert_eq!(after.status, TaskStatus::Blocked);
    assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
    let card = after
        .operator_question
        .expect("backfilled revision must have a visible open card");
    assert!(card.explanation.contains(reason), "{}", card.explanation);
    assert!(
        load_task(&db, &newer_chore.id).operator_question.is_none(),
        "historical passthrough superseded by newer execution must not be backfilled"
    );

    // Second startup pass is idempotent.
    assert!(db.backfill_passthrough_cards_on_startup().unwrap().is_empty());

    // Dismissing the backfilled card must NOT be resurrected on the next startup.
    db.dismiss_operator_question_from(&stuck_id, Some(&card.id), Some("handled manually"), "human", None)
        .unwrap();
    assert!(load_task(&db, &stuck_id).operator_question.is_none());
    assert!(
        db.backfill_passthrough_cards_on_startup().unwrap().is_empty(),
        "dismissed backfilled card must never be resurrected on startup"
    );
}

#[path = "gatekeeper_passthrough_tests.rs"]
mod passthrough_regressions;
