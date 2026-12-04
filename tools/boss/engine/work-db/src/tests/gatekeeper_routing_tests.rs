//! End-to-end storage, migration, trigger, hold, loop-cap, storm-cap, and
//! fail-open passthrough tests for the background coordinator gatekeeper.

use boss_protocol::{
    BLOCKED_REASON_AWAITING_GATEKEEPER, BlockedProposalPayload, EffortEscalationProposalPayload, EffortLevel,
    GatekeeperActionKind, GatekeeperDisposition, GatekeeperEventState, GatekeeperTriggerKind, OperatorAnswer,
    OperatorAnswerType, OperatorQuestion, OperatorQuestionProvenanceOrigin, OperatorQuestionStatus, ProposalKind,
    ProposalState, RunDoneOutcome, RunDoneProposalPayload, Task, TaskStatus, WorkItem, WorkerFailureBasis,
};
use rusqlite::{Connection, params};

use crate::exec_status_helpers::task_accepts_execution;
use crate::gatekeeper::{
    GATEKEEPER_EVALUATION_DEADLINE_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS, GatekeeperIngressOutcome,
    MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS, MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR,
    MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION, task_description_sha256,
};
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
use crate::{ProposalApplyFlags, SubmitWorkerProposalInput, WorkDb};

fn sample_question(text: &str) -> OperatorQuestion {
    OperatorQuestion {
        text: text.to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: "Context:\nWorker hit an ambiguity.\nYes:\nTake option A.\nNo:\nTake option B.\nRecommendation:\nI recommend Yes because it is safer.".to_owned(),
    }
}

fn load_task(db: &WorkDb, id: &str) -> Task {
    crate::query_ensure::query_task(&db.connect().unwrap(), id)
        .unwrap()
        .unwrap()
}

fn start_chore_execution(db: &WorkDb, chore_id: &str) -> String {
    let exec = create_ready_chore_execution(db, chore_id.to_owned());
    db.start_execution_run(&exec.id, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    exec.id
}

fn submit_run_done_question(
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
    assert!(completion.question_attention.is_none());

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
fn unparkable_question_queues_in_gatekeeper_and_falls_back_to_attention_on_timeout() {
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
    // Gatekeeper owns it — no Notifications attention filed yet.
    assert!(completion.question_attention.is_none());
    let event = db.get_active_gatekeeper_event_for_item(&chore.id).unwrap().unwrap();
    assert_eq!(event.trigger_kind, GatekeeperTriggerKind::UnparkableQuestion);
    assert!(event.operator_question_id.is_some());

    // Timeout passthrough must fall back to filing the worker-question attention so nothing is dropped.
    let created: i64 = event.created_at.parse().unwrap();
    let promoted = db
        .promote_overdue_gatekeeper_events(
            created + GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS,
        )
        .unwrap();
    assert_eq!(promoted.len(), 1);
    assert!(
        promoted[0].question_attention.is_some(),
        "unparkable question timeout must fall back to attention group (zero dropped questions)"
    );
}

#[test]
fn bare_declared_blocked_routes_through_gatekeeper_and_falls_back_to_worker_failed_on_timeout() {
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
    assert_eq!(after.blocked_reason.as_deref(), Some("worker_failed"));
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

    // 3rd question immediately fails open with passthrough_loop_cap!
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
        // Mark forwarded (non-autonomous) so loop cap does NOT fire before storm cap!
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

    // 5th event in the same hour hits storm cap -> immediate passthrough_rate_limit!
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

    // Human moves task from blocked -> todo: triggers must supersede event & withdraw pending question.
    db.connect()
        .unwrap()
        .execute(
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

    // Rewind the database to the pre-gatekeeper schema with populated operator_questions + operator_question_links!
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        crate::progression_candidates::drop_views(&conn).unwrap();
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
             DROP VIEW IF EXISTS open_operator_questions;
             DROP TABLE IF EXISTS operator_questions;
             DROP TABLE IF EXISTS gatekeeper_actions;
             DROP TABLE IF EXISTS gatekeeper_events;
             DELETE FROM schema_migrations WHERE id = '20261203_2105_background_coordinator_gatekeeper';",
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

    // Re-open through WorkDb::open -> runs migration inside BEGIN IMMEDIATE with PRAGMA foreign_keys = ON!
    let reopened = WorkDb::open(path).unwrap();
    let conn = reopened.connect().unwrap();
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
fn unparkable_typed_answers_survive_cap_and_timeout_passthrough() {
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
        let (attention, _) = if capped {
            completion.question_attention.expect("immediate cap fallback")
        } else {
            assert!(completion.question_attention.is_none());
            db.promote_overdue_gatekeeper_events(i64::MAX / 2, 180, 300)
                .unwrap()
                .remove(0)
                .question_attention
                .unwrap()
        };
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

#[test]
fn isolated_fixture_baseline_measures_gatekeeper_threshold_margins() {
    // A deterministic workload model, not a claim about production traffic or LLM latency.
    // Twelve independent items: four finish directly, four ask once, four retry once.
    // Virtual evaluation service times exercise 15/30/45-second turns without sleeping.
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE operator_questions (item INTEGER, execution INTEGER, created_at INTEGER, answered_at INTEGER);
         CREATE TABLE worker_proposals (execution INTEGER, kind TEXT, created_at INTEGER, resolved_at INTEGER);
         CREATE TABLE task_status_audit (item INTEGER, status TEXT, created_at INTEGER);",
    )
    .unwrap();
    for item in 0..12 {
        let questions = item / 4;
        conn.execute("INSERT INTO task_status_audit VALUES (?1, 'active', 0)", [item])
            .unwrap();
        for turn in 0..questions {
            let start = turn * 60;
            let duration = [15, 30, 45][(item % 3) as usize];
            conn.execute(
                "INSERT INTO operator_questions VALUES (?1, ?2, ?3, ?4)",
                params![item, item, start, start + duration],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO worker_proposals VALUES (?1, 'run_done', ?2, ?3)",
                params![item, start, start + duration],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO task_status_audit VALUES (?1, 'blocked', ?2)",
                params![item, start],
            )
            .unwrap();
        }
        if item % 2 == 1 {
            conn.execute("INSERT INTO worker_proposals VALUES (?1, 'blocked', 0, 15)", [item])
                .unwrap();
        }
        conn.execute("INSERT INTO task_status_audit VALUES (?1, 'done', 180)", [item])
            .unwrap();
    }
    let counts: (i64, i64, i64) = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM operator_questions), (SELECT COUNT(*) FROM worker_proposals), (SELECT COUNT(*) FROM task_status_audit)", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    let (live_peak, hourly_peak, retry_peak, evaluation_peak): (u32, u32, u32, i64) = conn.query_row(
        "SELECT
          (SELECT MAX(n) FROM (SELECT COUNT(*) n FROM worker_proposals WHERE kind = 'blocked' GROUP BY execution)),
          (SELECT MAX(n) FROM (SELECT COUNT(*) n FROM operator_questions GROUP BY item, created_at / 3600)),
          (SELECT MAX(n) - 1 FROM (SELECT COUNT(*) n FROM operator_questions q WHERE NOT EXISTS (SELECT 1 FROM task_status_audit a WHERE a.item = q.item AND a.status = 'done' AND a.created_at < q.created_at) GROUP BY item)),
          (SELECT MAX(resolved_at - created_at) FROM worker_proposals)", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(counts, (12, 18, 36));
    assert_eq!((live_peak, hourly_peak, retry_peak, evaluation_peak), (1, 2, 1, 45));
    assert_eq!(MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION, live_peak * 2);
    assert_eq!(MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS, retry_peak * 2);
    assert_eq!(MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR, hourly_peak * 2);
    assert_eq!(
        GATEKEEPER_QUEUED_DEADLINE_SECS,
        evaluation_peak * i64::from(MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR)
    );
    assert_eq!(GATEKEEPER_EVALUATION_DEADLINE_SECS - evaluation_peak, 255);
    eprintln!(
        "isolated fixture baseline: 12 items/executions, questions/proposals/audits={counts:?}; live/hourly/retry/evaluation peaks={live_peak}/{hourly_peak}/{retry_peak}/{evaluation_peak}s; margins=2x/2x/2x, queue=4x, evaluation=+255s"
    );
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
