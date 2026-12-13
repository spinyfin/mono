use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_active_chore, create_execution_started_now, create_product, open_db};
use boss_protocol::{GatekeeperResolution, OperatorAnswerType, OperatorQuestion, WorkItemPatch};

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
    let detail = db
        .resolve_gatekeeper_event(
            &binding,
            "Small independent correctness fix",
            GatekeeperResolution::DeferredScope {
                verdict: Verdict::Start,
                question: None,
            },
        )
        .unwrap();
    assert_eq!(
        detail.event.decision_summary.as_deref(),
        Some("START: Small independent correctness fix")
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
    db.resolve_gatekeeper_event(
        &binding,
        "Origin concludes this change must not be built",
        GatekeeperResolution::DeferredScope {
            verdict: Verdict::Reject,
            question: None,
        },
    )
    .unwrap();
    assert_eq!(current(&db, &task).status, TaskStatus::Archived);
    let origin_task = query_task(&db.connect().unwrap(), &origin).unwrap().unwrap();
    assert!(
        origin_task
            .description
            .contains("REJECT: Origin concludes this change must not be built")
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
fn persistent_evidence_failure_backs_off_then_stops_with_one_attention() {
    let (_dir, db, _origin, task) = fixture();
    let conn = db.connect().unwrap();
    let ages_out = |db: &WorkDb| {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE gatekeeper_events SET resolved_at = '0' WHERE work_item_id = ?1 AND trigger_kind = 'deferred_scope'",
                [&task.id],
            )
            .unwrap();
    };
    let events = |db: &WorkDb| -> i64 {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM gatekeeper_events WHERE work_item_id = ?1 AND trigger_kind = 'deferred_scope'",
                [&task.id],
                |r| r.get(0),
            )
            .unwrap()
    };
    drop(conn);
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
    assert_eq!(events(&db), 1);
    for _ in 1..MAX_REVIEW_ATTEMPTS {
        ages_out(&db);
        db.enqueue_deferred_scope_reviews().unwrap();
        db.promote_all_active_gatekeeper_events_unavailable().unwrap();
    }
    assert_eq!(events(&db), MAX_REVIEW_ATTEMPTS);
    ages_out(&db);
    db.enqueue_deferred_scope_reviews().unwrap();
    db.enqueue_deferred_scope_reviews().unwrap();
    assert_eq!(events(&db), MAX_REVIEW_ATTEMPTS);
    let attentions = db
        .list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
        .unwrap();
    assert_eq!(attentions.len(), 1);
    assert_eq!(attentions[0].work_item_id.as_deref(), Some(task.id.as_str()));
    assert!(!current(&db, &task).autostart);
    assert_eq!(
        db.gatekeeper_digest(None, 20).unwrap().owner_pending_count,
        1,
        "only the latest review's open stalled attention counts, not its historical retries"
    );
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

#[test]
fn held_item_with_no_review_event_files_one_attention_after_the_queue_bound() {
    let (_dir, db, _origin, task) = fixture();
    db.set_bg_coordinator_available(false).unwrap();
    db.file_deferred_scope_review_stalls().unwrap();
    assert!(stalled_attentions(&db).is_empty());
    age_held_item(&db, &task.id, HELD_WITHOUT_REVIEW_SECS - 1);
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
