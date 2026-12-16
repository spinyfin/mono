use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_active_chore, create_execution_started_now, create_product, open_db};
use boss_protocol::{
    GatekeeperDisposition, GatekeeperEventState, GatekeeperOutcome, GatekeeperResolution, OperatorAnswerType,
    OperatorQuestion, OperatorQuestionStatus, WorkItemPatch,
};

fn fixture() -> (tempfile::TempDir, WorkDb, String, Task) {
    let (dir, db) = open_db();
    let product = create_product(&db);
    let origin = create_active_chore(&db, &product, "Origin change");
    let exec = create_execution_started_now(&db, &origin);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/77' WHERE id = ?1",
            [&origin],
        )
        .unwrap();
    let task = crate::deferred_scope::create_followup_in_tx(
        &db.connect().unwrap(),
        None,
        &exec,
        "proposal",
        "[deferred-scope] summary=\"Add parser recovery\" reason=\"Separate parser change\"",
    )
    .unwrap();
    (dir, db, origin, task)
}

fn claim(db: &WorkDb, task: &Task) -> GatekeeperBinding {
    db.enqueue_deferred_scope_reviews().unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
        .unwrap()
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id,
        spawn_token: "reviewer".into(),
    };
    db.attach_deferred_scope_evidence(&binding, &serde_json::json!({
        "body": "The parser change is independently useful.", "files": [{"path": "parser.rs", "additions": 5, "deletions": 2}],
        "headRefOid": "abc", "additions": 5, "deletions": 2,
    })).unwrap();
    binding
}

fn current(db: &WorkDb, task: &Task) -> Task {
    query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap()
}

fn owner_decision(db: &WorkDb, task: &Task) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT owner_decision FROM deferred_scope_reviews WHERE task_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap()
}

fn merge_origin(db: &WorkDb, origin: &str) {
    db.update_work_item(origin, WorkItemPatch::builder().status("done").build())
        .unwrap();
}

fn structured_outcome(decision: &str, reason: &str) -> GatekeeperOutcome {
    GatekeeperOutcome {
        situation: "Held deferred-scope follow-up".into(),
        decision: decision.into(),
        reason: reason.into(),
        actions: vec!["Record the verdict on the held item.".into()],
    }
}

fn review_reason(db: &WorkDb, task: &Task) -> String {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT reason FROM deferred_scope_reviews WHERE task_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap()
}

fn review_attempts(db: &WorkDb, task: &Task) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT attempts FROM deferred_scope_reviews WHERE task_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap()
}

fn review_verdict(db: &WorkDb, task: &Task) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT verdict FROM deferred_scope_reviews WHERE task_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap()
}

fn event_count(db: &WorkDb, task: &Task) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM gatekeeper_events WHERE work_item_id = ?1 AND trigger_kind = 'deferred_scope'",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap()
}

/// Just past the one-hour backoff cap, still inside the stall cool-down.
const BACKOFF_ELAPSED_SECS: i64 = 3601;

fn set_event_age(db: &WorkDb, task: &Task, age_secs: i64) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = CAST(strftime('%s', 'now') AS INTEGER) - ?2
             WHERE work_item_id = ?1 AND trigger_kind = 'deferred_scope'",
            rusqlite::params![task.id, age_secs],
        )
        .unwrap();
}

fn age_out_events(db: &WorkDb, task: &Task) {
    set_event_age(db, task, BACKOFF_ELAPSED_SECS);
}

fn age_past_stall_cooldown(db: &WorkDb, task: &Task) {
    set_event_age(db, task, STALLED_REVIEW_RETRY_SECS);
}

fn sweep_file_then_enqueue(db: &WorkDb) {
    db.file_deferred_scope_review_stalls().unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
}

fn review_event_id(db: &WorkDb, task: &Task) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT event_id FROM deferred_scope_reviews WHERE task_id = ?1",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap()
}

fn fail_evaluation(db: &WorkDb, task: &Task) {
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    assert!(
        db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
            .unwrap()
            .is_some()
    );
    assert!(
        db.promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughTimeout)
            .unwrap()
            .is_some()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = CAST(strftime('%s', 'now') AS INTEGER) - ?2 WHERE id = ?1",
            rusqlite::params![event.id, BACKOFF_ELAPSED_SECS],
        )
        .unwrap();
}

fn fail_queue_timeout(db: &WorkDb, task: &Task) {
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    assert!(event.started_at.is_none());
    assert_eq!(event.evaluation_attempts, 0);
    assert!(
        db.promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughTimeout)
            .unwrap()
            .is_some()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = CAST(strftime('%s', 'now') AS INTEGER) - ?2 WHERE id = ?1",
            rusqlite::params![event.id, BACKOFF_ELAPSED_SECS],
        )
        .unwrap();
}

fn fail_requeued_timeout(db: &WorkDb, task: &Task) {
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    assert!(
        db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
            .unwrap()
            .is_some()
    );
    db.requeue_evaluating_gatekeeper_event(&event.id, "session ended")
        .unwrap();
    let requeued = db.get_gatekeeper_event(&event.id).unwrap().unwrap();
    assert!(requeued.started_at.is_none());
    assert!(requeued.evaluation_attempts > 0);
    assert!(
        db.promote_gatekeeper_event_passthrough(&event.id, GatekeeperDisposition::PassthroughTimeout)
            .unwrap()
            .is_some()
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = CAST(strftime('%s', 'now') AS INTEGER) - ?2 WHERE id = ?1",
            rusqlite::params![event.id, BACKOFF_ELAPSED_SECS],
        )
        .unwrap();
}

#[test]
fn migration_replay_preserves_pending_holds_and_recorded_verdicts() {
    let (_dir, db, origin, task) = fixture();
    migrate(&db.connect().unwrap()).unwrap();
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
    let binding = claim(&db, &task);
    db.resolve_gatekeeper_event(
        &binding,
        "Already covered by the origin",
        GatekeeperResolution::DeferredScope {
            verdict: Verdict::Reject,
            question: None,
        },
    )
    .unwrap();
    migrate(&db.connect().unwrap()).unwrap();
    assert_eq!(current(&db, &task).status, TaskStatus::Archived);
    assert_eq!(
        db.get_gatekeeper_event(&binding.event_id)
            .unwrap()
            .unwrap()
            .decision_summary
            .as_deref(),
        Some("REJECT: Already covered by the origin")
    );
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
}

#[test]
fn pending_review_cannot_dispatch_even_after_origin_merges_or_manual_start() {
    let (_dir, db, origin, task) = fixture();
    assert_eq!(task.status, TaskStatus::Todo);
    assert!(!task.autostart);
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().status("active").build())
            .is_err()
    );
}

#[test]
fn start_preserves_origin_dependency_then_dispatches() {
    let (_dir, db, origin, task) = fixture();
    let binding = claim(&db, &task);
    let outcome = structured_outcome(
        "Small independent correctness fix",
        "The parser change is independently useful and small.",
    );
    let detail = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &outcome,
            GatekeeperResolution::DeferredScope {
                verdict: Verdict::Start,
                question: None,
            },
        )
        .unwrap();
    assert_eq!(detail.event.decision_summary, Some(outcome.summary()));
    assert_eq!(
        review_reason(&db, &task),
        "The parser change is independently useful and small."
    );
    let action: serde_json::Value = serde_json::from_str(&detail.actions.last().unwrap().detail_json).unwrap();
    assert_eq!(
        action["outcome"]["reason"],
        "The parser change is independently useful and small."
    );
    assert_eq!(detail.event.work_item_id, task.id);
    assert!(current(&db, &task).autostart);
    assert_eq!(current(&db, &task).blocked_reason.as_deref(), Some("dependency"));
    let conn = db.connect().unwrap();
    let prerequisite: String = conn
        .query_row(
            "SELECT prerequisite_id FROM work_item_dependencies WHERE dependent_id = ?1 AND relation = 'blocks'",
            [&task.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(prerequisite, origin);
    drop(conn);
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert_eq!(
        db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
        boss_protocol::ExecutionStatus::Ready
    );
}

#[test]
fn keep_stays_in_backlog_after_merge_and_can_be_scheduled_later() {
    let (_dir, db, origin, task) = fixture();
    let binding = claim(&db, &task);
    db.resolve_gatekeeper_event(
        &binding,
        "Useful but not urgent",
        GatekeeperResolution::DeferredScope {
            verdict: Verdict::Keep,
            question: None,
        },
    )
    .unwrap();
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert_eq!(current(&db, &task).status, TaskStatus::Todo);
    assert!(!current(&db, &task).autostart);
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
        .unwrap();
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert_eq!(
        db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
        boss_protocol::ExecutionStatus::Ready
    );
}

#[test]
fn reject_closes_with_reason_on_origin_and_cannot_run() {
    let (_dir, db, origin, task) = fixture();
    let binding = claim(&db, &task);
    let outcome = structured_outcome(
        "Origin concludes this change must not be built",
        "The originating PR says not to build this follow-up.",
    );
    let detail = db
        .resolve_structured_gatekeeper_event(
            &binding,
            &outcome,
            GatekeeperResolution::DeferredScope {
                verdict: Verdict::Reject,
                question: None,
            },
        )
        .unwrap();
    assert_eq!(current(&db, &task).status, TaskStatus::Archived);
    assert_eq!(
        review_reason(&db, &task),
        "The originating PR says not to build this follow-up."
    );
    let action: serde_json::Value = serde_json::from_str(&detail.actions.last().unwrap().detail_json).unwrap();
    assert_eq!(
        action["outcome"]["reason"],
        "The originating PR says not to build this follow-up."
    );
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(
        origin_task
            .description
            .contains("REJECT: The originating PR says not to build this follow-up.")
    );
    assert!(origin_task.description.contains(&task.id));
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
}

#[test]
fn raise_creates_exactly_one_owner_question_and_stays_held() {
    let (_dir, db, origin, task) = fixture();
    let binding = claim(&db, &task);
    let resolution = GatekeeperResolution::DeferredScope {
        verdict: Verdict::Raise,
        question: Some(Box::new(OperatorQuestion {
            text: "Should recovery retry incomplete input?".into(),
            explanation: "Context:\nRecovery can retry or stop.\nYes:\nRetry incomplete input.\nNo:\nStop and report incomplete input.\nRecommendation:\nI recommend Yes to recover automatically.".into(),
            answer_type: OperatorAnswerType::YesNo,
        })),
    };
    db.resolve_gatekeeper_event(&binding, "Owner must choose retry behaviour", resolution.clone())
        .unwrap();
    assert!(
        db.resolve_gatekeeper_event(&binding, "Owner must choose retry behaviour", resolution)
            .is_err()
    );
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(db.list_operator_questions(&task.id).unwrap().len(), 1);
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(!current(&db, &task).autostart);
    assert_eq!(
        current(&db, &task).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
}

#[test]
fn unavailable_coordinator_and_missing_pr_evidence_do_not_release_work() {
    let (_dir, db, origin, task) = fixture();
    db.set_bg_coordinator_available(false).unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_none());
    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("reviewer"))
        .unwrap();
    let binding = GatekeeperBinding {
        event_id: event.id,
        spawn_token: "reviewer".into(),
    };
    assert!(
        db.resolve_gatekeeper_event(
            &binding,
            "No evidence",
            GatekeeperResolution::DeferredScope {
                verdict: Verdict::Start,
                question: None
            }
        )
        .is_err()
    );
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = '0' WHERE id = ?1",
            [&binding.event_id],
        )
        .unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_ne!(
        db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap().id,
        binding.event_id
    );
    assert_eq!(
        db.get_gatekeeper_event(&binding.event_id).unwrap().unwrap().state,
        GatekeeperEventState::Passthrough
    );
    assert!(
        db.attach_deferred_scope_evidence(&binding, &serde_json::json!({}))
            .is_err()
    );
}

#[test]
fn coordinator_cannot_archive_a_candidate_without_recording_a_verdict() {
    let (_dir, db, _origin, task) = fixture();
    let binding = claim(&db, &task);
    assert!(
        db.apply_gatekeeper_mutation(
            &binding,
            boss_protocol::FrontendRequest::UpdateWorkItem {
                id: task.id.clone(),
                patch: Box::new(WorkItemPatch::builder().status("archived").build()),
            },
            |_| false
        )
        .is_err()
    );
    assert_eq!(current(&db, &task).status, TaskStatus::Todo);
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_some());
}

#[test]
fn declaration_waits_for_origin_pr_before_enqueuing_review() {
    let (_dir, db, origin, task) = fixture();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&origin])
        .unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_none());
    assert!(!current(&db, &task).autostart);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/78' WHERE id = ?1",
            [&origin],
        )
        .unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    assert!(event.original_payload_json.contains("pull/78"));
    assert!(event.original_payload_json.contains("Separate parser change"));
}

fn raise_and_get_question(db: &WorkDb, task: &Task) -> String {
    let binding = claim(db, task);
    db.resolve_gatekeeper_event(
        &binding,
        "Owner must choose retry behaviour",
        GatekeeperResolution::DeferredScope {
            verdict: Verdict::Raise,
            question: Some(Box::new(OperatorQuestion {
                text: "Should recovery retry incomplete input?".into(),
                explanation: "Context:\nRecovery can retry or stop.\nYes:\nRetry incomplete input.\nNo:\nStop and report incomplete input.\nRecommendation:\nI recommend Yes to recover automatically.".into(),
                answer_type: OperatorAnswerType::YesNo,
            })),
        },
    )
    .unwrap();
    db.list_operator_questions(&task.id).unwrap().remove(0).question.id
}

#[test]
fn owner_no_to_raise_archives_and_never_runs_even_after_origin_merges() {
    let (_dir, db, origin, task) = fixture();
    let question = raise_and_get_question(&db, &task);
    db.answer_operator_question(&question, boss_protocol::OperatorAnswer::YesNo { value: false })
        .unwrap();
    assert_eq!(owner_decision(&db, &task).as_deref(), Some("NO"));
    assert_eq!(current(&db, &task).status, TaskStatus::Archived);
    assert!(!current(&db, &task).autostart);
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(origin_task.description.contains("NO: archived"));
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
}

#[test]
fn owner_yes_to_raise_schedules_behind_the_origin_then_dispatches() {
    let (_dir, db, origin, task) = fixture();
    let question = raise_and_get_question(&db, &task);
    db.answer_operator_question(&question, boss_protocol::OperatorAnswer::YesNo { value: true })
        .unwrap();
    assert_eq!(owner_decision(&db, &task).as_deref(), Some("YES"));
    assert!(current(&db, &task).autostart);
    assert_eq!(current(&db, &task).blocked_reason.as_deref(), Some("dependency"));
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    merge_origin(&db, &origin);
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert_eq!(
        db.latest_execution_for_work_item(&task.id).unwrap().unwrap().status,
        boss_protocol::ExecutionStatus::Ready
    );
}

#[test]
fn unavailable_passthroughs_do_not_burn_the_review_cap() {
    let (_dir, db, _origin, task) = fixture();
    db.enqueue_deferred_scope_reviews().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        0,
        "a review waiting for automatic retry does not yet need the owner"
    );
    // Inside the backoff window a failed event is not replaced.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET resolved_at = strftime('%s', 'now') WHERE work_item_id = ?1",
            [&task.id],
        )
        .unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(event_count(&db, &task), 1);
    for _ in 1..MAX_REVIEW_ATTEMPTS {
        age_out_events(&db, &task);
        db.enqueue_deferred_scope_reviews().unwrap();
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    }
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(review_attempts(&db, &task), 1);
    age_out_events(&db, &task);
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS + 1);
    assert!(
        db.list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
            .unwrap()
            .is_empty()
    );
    assert!(!current(&db, &task).autostart);
}

#[test]
fn evaluation_failures_stall_then_resume_after_cooldown() {
    let (_dir, db, _origin, task) = fixture();
    db.enqueue_deferred_scope_reviews().unwrap();
    for _ in 1..MAX_REVIEW_ATTEMPTS {
        fail_evaluation(&db, &task);
        db.enqueue_deferred_scope_reviews().unwrap();
    }
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    fail_evaluation(&db, &task);
    sweep_file_then_enqueue(&db);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS);
    let attentions = db
        .list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
        .unwrap();
    assert_eq!(attentions.len(), 1);
    assert_eq!(attentions[0].work_item_id.as_deref(), Some(task.id.as_str()));
    assert!(attentions[0].body_markdown.contains("try again after"));
    assert!(attentions[0].body_markdown.contains("Archive the item"));
    assert!(!attentions[0].body_markdown.contains("Resolve this attention"));
    assert!(!current(&db, &task).autostart);
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        1,
        "only the latest review's open stalled attention counts, not its historical retries"
    );
    db.resolve_work_item_attention_kind(&task.id, DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
        .unwrap();
    sweep_file_then_enqueue(&db);
    assert_eq!(
        event_count(&db, &task),
        MAX_REVIEW_ATTEMPTS,
        "resolving stall attention is not a retry trigger"
    );
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(stalled_attentions(&db).len(), 1);
    age_past_stall_cooldown(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS + 1);
    assert_eq!(review_attempts(&db, &task), 1);
    assert!(
        db.list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
            .unwrap()
            .is_empty()
    );
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_some());
}

#[test]
fn origin_that_finishes_without_a_pr_files_one_attention_and_stays_held() {
    let (_dir, db, origin, task) = fixture();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&origin])
        .unwrap();
    db.set_bg_coordinator_available(false).unwrap();
    merge_origin(&db, &origin);
    db.enqueue_deferred_scope_reviews().unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_none());
    let attentions = db
        .list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
        .unwrap();
    assert_eq!(attentions.len(), 1);
    assert_eq!(attentions[0].work_item_id.as_deref(), Some(task.id.as_str()));
    assert!(attentions[0].title.contains("no pull request"));
    db.reconcile_product_executions(&task.product_id).unwrap();
    assert!(db.latest_execution_for_work_item(&task.id).unwrap().is_none());
    assert!(!current(&db, &task).autostart);
}

fn age_held_item(db: &WorkDb, task_id: &str, older_than_secs: i64) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET created_at = CAST(strftime('%s', 'now') AS INTEGER) - ?2 WHERE id = ?1",
            rusqlite::params![task_id, older_than_secs],
        )
        .unwrap();
}

fn stalled_attentions(db: &WorkDb) -> Vec<boss_protocol::WorkAttentionItem> {
    db.list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
        .unwrap()
}

fn stalled_attention_row_count(db: &WorkDb, task_id: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_attention_items WHERE work_item_id = ?1 AND kind = ?2",
            rusqlite::params![task_id, DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn held_item_with_no_review_event_files_one_attention_after_the_queue_bound() {
    let (_dir, db, _origin, task) = fixture();
    db.set_bg_coordinator_available(false).unwrap();
    db.file_deferred_scope_review_stalls().unwrap();
    assert!(stalled_attentions(&db).is_empty());
    // Ages are whole seconds against the wall clock, so leave room for the
    // clock to tick between ageing the item and sweeping it.
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS - 60);
    db.file_deferred_scope_review_stalls().unwrap();
    assert!(stalled_attentions(&db).is_empty());
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS);
    db.file_deferred_scope_review_stalls().unwrap();
    db.file_deferred_scope_review_stalls().unwrap();
    let attentions = stalled_attentions(&db);
    assert_eq!(attentions.len(), 1);
    assert_eq!(attentions[0].work_item_id.as_deref(), Some(task.id.as_str()));
    assert!(attentions[0].title.contains("has not started"));
    assert!(!current(&db, &task).autostart);
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_none());
}

#[test]
fn held_item_without_origin_pr_files_after_the_queue_bound_while_origin_is_still_open() {
    let (_dir, db, origin, task) = fixture();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&origin])
        .unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_none());
    assert!(stalled_attentions(&db).is_empty());
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS);
    db.enqueue_deferred_scope_reviews().unwrap();
    let attentions = stalled_attentions(&db);
    assert_eq!(attentions.len(), 1);
    assert!(attentions[0].title.contains("has not started"));
    assert!(!current(&db, &task).autostart);
}

#[test]
fn starting_review_clears_the_held_without_review_attention() {
    let (_dir, db, _origin, task) = fixture();
    db.set_bg_coordinator_available(false).unwrap();
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS);
    db.file_deferred_scope_review_stalls().unwrap();
    assert_eq!(stalled_attentions(&db).len(), 1);
    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_some());
    assert!(stalled_attentions(&db).is_empty());
    assert!(!current(&db, &task).autostart);
}

#[test]
fn withdrawn_raise_question_is_requeued_for_review() {
    let (_dir, db, origin, task) = fixture();
    let question = raise_and_get_question(&db, &task);
    assert_eq!(review_verdict(&db, &task).as_deref(), Some("RAISE"));
    assert_eq!(
        current(&db, &task).blocked_reason.as_deref(),
        Some("awaiting_operator_answer")
    );
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS);
    merge_origin(&db, &origin);
    db.update_work_item(&task.id, WorkItemPatch::builder().status("todo").build())
        .unwrap();
    let questions = db.list_operator_questions(&task.id).unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
    assert_eq!(questions[0].question.id, question);
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(review_verdict(&db, &task).is_none());
    assert_eq!(current(&db, &task).status, TaskStatus::Todo);
    assert!(current(&db, &task).blocked_reason.is_none());
    assert!(db.get_active_gatekeeper_event_for_item(&task.id).unwrap().is_some());
    assert_eq!(
        stalled_attention_row_count(&db, &task.id),
        0,
        "recovering a withdrawn RAISE must not file a 'has not started' attention"
    );
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
}

#[test]
fn dismissed_raise_question_is_not_requeued_and_files_one_attention() {
    let (_dir, db, origin, task) = fixture();
    let question = raise_and_get_question(&db, &task);
    db.dismiss_operator_question_from(&task.id, Some(&question), Some("Not needed right now"), "human", None)
        .unwrap();
    merge_origin(&db, &origin);
    sweep_file_then_enqueue(&db);
    sweep_file_then_enqueue(&db);
    assert_eq!(review_verdict(&db, &task).as_deref(), Some("RAISE"));
    assert_eq!(event_count(&db, &task), 1);
    assert_eq!(db.list_operator_questions(&task.id).unwrap().len(), 1);
    assert_eq!(
        current(&db, &task).blocked_reason.as_deref(),
        Some("question_dismissed")
    );
    assert!(!current(&db, &task).autostart);
    assert!(
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .is_err()
    );
    let attentions = stalled_attentions(&db);
    assert_eq!(attentions.len(), 1);
    assert_eq!(attentions[0].work_item_id.as_deref(), Some(task.id.as_str()));
    assert!(attentions[0].title.contains("dismissed"));
}

#[test]
fn stalled_attention_commits_when_review_slots_are_full() {
    let (_dir, db, origin, task) = fixture();
    let exec = db.latest_execution_for_work_item(&origin).unwrap().unwrap();
    for i in 0..crate::gatekeeper::FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS.saturating_sub(1) {
        crate::deferred_scope::create_followup_in_tx(
            &db.connect().unwrap(),
            None,
            &exec.id,
            "proposal",
            &format!("[deferred-scope] summary=\"Extra {i}\" reason=\"More work {i}\""),
        )
        .unwrap();
    }
    db.enqueue_deferred_scope_reviews().unwrap();
    let active: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM gatekeeper_events WHERE trigger_kind = 'deferred_scope' AND state IN ('queued', 'evaluating')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(active, crate::gatekeeper::FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS as i64);

    let product = task.product_id.clone();
    let stranded_origin = create_active_chore(&db, &product, "Origin without PR");
    let stranded_exec = create_execution_started_now(&db, &stranded_origin);
    let stranded = crate::deferred_scope::create_followup_in_tx(
        &db.connect().unwrap(),
        None,
        &stranded_exec,
        "proposal",
        "[deferred-scope] summary=\"Needs origin PR\" reason=\"Cannot review yet\"",
    )
    .unwrap();
    merge_origin(&db, &stranded_origin);
    db.enqueue_deferred_scope_reviews().unwrap();
    let attentions = db
        .list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
        .unwrap();
    assert_eq!(attentions.len(), 1);
    assert_eq!(attentions[0].work_item_id.as_deref(), Some(stranded.id.as_str()));
    assert!(attentions[0].title.contains("no pull request"));
    assert!(db.get_active_gatekeeper_event_for_item(&stranded.id).unwrap().is_none());
}

fn fail_counted_cycle(db: &WorkDb, task: &Task, events: i64) {
    db.enqueue_deferred_scope_reviews().unwrap();
    for _ in 1..events {
        fail_evaluation(db, task);
        db.enqueue_deferred_scope_reviews().unwrap();
    }
}

#[test]
fn stall_recovery_does_not_clobber_an_active_review_or_reset_twice() {
    let (_dir, db, _origin, task) = fixture();
    db.set_bg_coordinator_available(false).unwrap();
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS);
    db.file_deferred_scope_review_stalls().unwrap();
    assert_eq!(stalled_attentions(&db).len(), 1);
    assert!(stalled_attentions(&db)[0].title.contains("has not started"));
    db.set_bg_coordinator_available(true).unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert!(stalled_attentions(&db).is_empty());
    assert_eq!(event_count(&db, &task), 1);

    fail_evaluation(&db, &task);
    fail_counted_cycle(&db, &task, MAX_REVIEW_ATTEMPTS - 1);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    fail_evaluation(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(stalled_attentions(&db).len(), 1);

    age_past_stall_cooldown(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS + 1);
    assert_eq!(review_attempts(&db, &task), 1);
    fail_evaluation(&db, &task);
    fail_counted_cycle(&db, &task, MAX_REVIEW_ATTEMPTS - 1);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS * 2);
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    let eighth = review_event_id(&db, &task).expect("eighth review of the second cycle");
    assert_eq!(
        db.get_gatekeeper_event(&eighth).unwrap().unwrap().state,
        GatekeeperEventState::Queued
    );
    sweep_file_then_enqueue(&db);
    assert_eq!(review_event_id(&db, &task).as_deref(), Some(eighth.as_str()));
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS * 2);
    assert!(
        stalled_attentions(&db).is_empty(),
        "an in-flight eighth review must not be stalled or rewritten as not started"
    );

    fail_evaluation(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS * 2);
    assert_eq!(stalled_attentions(&db).len(), 1);
    assert!(stalled_attentions(&db)[0].title.contains("keeps failing"));
}

#[test]
fn unavailable_passthroughs_past_the_bound_file_exactly_one_attention() {
    let (_dir, db, _origin, task) = fixture();
    db.enqueue_deferred_scope_reviews().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    for _ in 1..MAX_UNAVAILABLE_PASSTHROUGHS {
        age_out_events(&db, &task);
        db.enqueue_deferred_scope_reviews().unwrap();
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    }
    assert_eq!(event_count(&db, &task), MAX_UNAVAILABLE_PASSTHROUGHS);
    assert_eq!(review_attempts(&db, &task), 1);
    sweep_file_then_enqueue(&db);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_UNAVAILABLE_PASSTHROUGHS);
    let attentions = stalled_attentions(&db);
    assert_eq!(attentions.len(), 1);
    assert!(attentions[0].title.contains("unreadable"));
    assert!(attentions[0].body_markdown.contains("deleted or renamed"));
    assert_eq!(review_attempts(&db, &task), 1);

    age_past_stall_cooldown(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_UNAVAILABLE_PASSTHROUGHS + 1);
}

#[test]
fn requeued_evaluation_timeout_counts_toward_the_cap() {
    let (_dir, db, _origin, task) = fixture();
    db.enqueue_deferred_scope_reviews().unwrap();
    fail_requeued_timeout(&db, &task);
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(event_count(&db, &task), 2);
    assert_eq!(review_attempts(&db, &task), 2);
}

#[test]
fn unavailable_passthroughs_back_off_exponentially() {
    let (_dir, db, _origin, task) = fixture();
    db.enqueue_deferred_scope_reviews().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    // 1st unavailable -> 60s backoff
    set_event_age(&db, &task, 61);
    db.enqueue_deferred_scope_reviews().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    // 2nd unavailable -> 120s backoff
    set_event_age(&db, &task, 121);
    db.enqueue_deferred_scope_reviews().unwrap();
    db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    assert_eq!(event_count(&db, &task), 3);
    assert_eq!(review_attempts(&db, &task), 1);

    // 3rd unavailable -> 240s backoff; an event resolved 2 minutes ago must not re-enqueue.
    set_event_age(&db, &task, 120);
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(event_count(&db, &task), 3);

    // Once past 240s, the next attempt enqueues without incrementing counted attempts.
    set_event_age(&db, &task, 241);
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(event_count(&db, &task), 4);
    assert_eq!(review_attempts(&db, &task), 1);
}

#[test]
fn uncounted_last_event_at_cap_undoes_only_that_increment() {
    let (_dir, db, _origin, task) = fixture();
    fail_counted_cycle(&db, &task, MAX_REVIEW_ATTEMPTS - 1);
    fail_evaluation(&db, &task);
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    fail_queue_timeout(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS + 1);
    assert!(review_event_id(&db, &task).is_some());
    assert!(stalled_attentions(&db).is_empty());

    fail_evaluation(&db, &task);
    sweep_file_then_enqueue(&db);
    assert_eq!(event_count(&db, &task), MAX_REVIEW_ATTEMPTS + 1);
    assert_eq!(review_attempts(&db, &task), MAX_REVIEW_ATTEMPTS);
    let attentions = stalled_attentions(&db);
    assert_eq!(attentions.len(), 1);
    assert!(attentions[0].title.contains("keeps failing"));
}
