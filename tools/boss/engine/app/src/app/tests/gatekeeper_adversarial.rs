//! Real socket peers exercise authentication, atomic audit and scope rollback.
use super::background_confinement::{child_requests, snapshot};
use super::*;
use boss_protocol::{GatekeeperDisposition, GatekeeperEventState, Task, WorkItemPatch};
use boss_work_db::gatekeeper_guard::GatekeeperBinding;
use rusqlite::params;
use serde_json::{Value, json};

fn fixture() -> (Arc<ServerState>, tempfile::TempDir, Task) {
    let (state, dir) = test_server_state();
    let product = create_test_product(&state.work_db);
    let item = create_test_chore_manual(&state.work_db, product.id, "Asking item");
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
        conn.execute("INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, coordinator_spawn_token, created_at, started_at)
            VALUES ('gk_test', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', 'spawn-secret', strftime('%s', 'now'), strftime('%s', 'now'))",
            params![item.id, item.product_id, execution.id, item.updated_at, boss_work_db::gatekeeper::task_description_sha256(&item.description)]).unwrap();
    }
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_test".into(),
        spawn_token: "spawn-secret".into(),
    }));
    (state, dir, item)
}

async fn request(state: &Arc<ServerState>, mut payload: Value) -> Value {
    if let Some(Value::Object(input)) = payload.as_object_mut().unwrap().remove("input") {
        payload.as_object_mut().unwrap().extend(input);
    }
    child_requests(state.clone(), &[payload]).await.remove(0)["payload"].clone()
}

fn resolution(value: Value) -> Value {
    json!({"type": "resolve_gatekeeper_event", "event_id": "gk_test", "decision_summary": "Reviewed the worker evidence", "resolution": value})
}

fn question(state: &ServerState, item: &Task, answer_type: Value) -> String {
    let value = json!({"text": "Proceed?", "answer_type": answer_type, "explanation": "Original evidence"});
    let original = value.to_string();
    let conn = state.work_db.connect().unwrap();
    conn.execute("INSERT INTO operator_questions (id, work_item_id, execution_id, question_json, original_question_json, status, created_at, gatekeeper_event_id)
        VALUES ('oq_test', ?1, (SELECT execution_id FROM gatekeeper_events WHERE id = 'gk_test'), ?2, ?2, 'pending_gatekeeper', '1', 'gk_test')", params![item.id, original]).unwrap();
    conn.execute("UPDATE gatekeeper_events SET trigger_kind = 'operator_question', operator_question_id = 'oq_test' WHERE id = 'gk_test'", []).unwrap();
    original
}

const EXPLANATION: &str = "Context:\nThe build machine needs a credential.\nYes:\nUse the replacement credential and resume the build.\nNo:\nCancel this build and keep the existing configuration.\nRecommendation:\nChoose Yes to restore the build.";

#[tokio::test]
async fn event_binding_is_engine_owned_and_terminal_or_stale_sessions_cannot_write() {
    for state_name in ["queued", "resolved", "passthrough", "wrong_session"] {
        let (state, _dir, item) = fixture();
        let conn = state.work_db.connect().unwrap();
        if state_name == "wrong_session" {
            conn.execute("UPDATE gatekeeper_events SET coordinator_spawn_token = 'old'", [])
                .unwrap();
        } else {
            conn.execute("UPDATE gatekeeper_events SET state = ?1", [state_name])
                .unwrap();
        }
        drop(conn);
        let before = snapshot(&state);
        let reply = request(
            &state,
            json!({"type": "update_work_item", "id": item.id, "patch": {"description": "Injected rewrite"}}),
        )
        .await;
        assert_eq!(reply["reason"], "event_required", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
    let (state, _dir, _) = fixture();
    let before = snapshot(&state);
    let reply = request(&state, json!({"type": "write_gatekeeper_notes", "event_id": "gk_other", "spawn_token": "spawn-secret", "body": "injected"})).await;
    assert_eq!(reply["reason"], "scope", "{reply}");
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn brief_edits_are_audited_and_later_operator_edits_win_even_in_the_same_second() {
    for actor in ["human", "boss"] {
        let (state, _dir, item) = fixture();
        for text in ["First repaired brief", "Second repaired brief"] {
            let reply = request(
                &state,
                json!({"type": "update_work_item", "id": item.id, "patch": {"description": text}}),
            )
            .await;
            assert_eq!(reply["type"], "work_item_updated", "{reply}");
        }
        assert_eq!(
            state
                .work_db
                .list_gatekeeper_actions_for_event("gk_test")
                .unwrap()
                .len(),
            2
        );
        question(&state, &item, json!({"kind": "yes_no"}));
        state
            .work_db
            .update_task(
                &item.id,
                WorkItemPatch::builder()
                    .description("Operator's replacement brief")
                    .build(),
                actor,
            )
            .unwrap();
        let before = snapshot(&state);
        let reply = request(
            &state,
            json!({"type": "update_work_item", "id": item.id, "patch": {"description": "Overwrite operator"}}),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_superseded_by_operator", "{reply}");
        assert_eq!(snapshot(&state), before);
        let event = state.work_db.get_gatekeeper_event("gk_test").unwrap().unwrap();
        assert_eq!(event.disposition, Some(GatekeeperDisposition::SupersededByOperator));
        assert_eq!(
            state.work_db.list_operator_questions(&item.id).unwrap()[0].status,
            boss_protocol::OperatorQuestionStatus::Open
        );
    }
}

#[tokio::test]
async fn creation_is_capped_across_verbs_and_autostart_requires_the_correct_edge() {
    let (state, _dir, item) = fixture();
    let before = snapshot(&state);
    let reply = request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Unbounded work", "autostart": true}})).await;
    assert_eq!(reply["reason"], "scope", "{reply}");
    assert_eq!(snapshot(&state), before);
    let reply = request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "One prerequisite", "autostart": false}})).await;
    assert_eq!(reply["type"], "work_item_created", "{reply}");
    let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
    let created = actions[0].target_id.clone();
    let before = snapshot(&state);
    let reply = request(&state, json!({"type": "create_revision", "input": {"parent_task_id": item.id, "description": "Second item", "autostart": false}})).await;
    assert_eq!(reply["reason"], "creation_limit", "{reply}");
    assert_eq!(snapshot(&state), before);
    let enable = json!({"type": "update_work_item", "id": created, "patch": {"autostart": true}});
    assert_eq!(request(&state, enable.clone()).await["reason"], "scope");
    let reply = request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": created}}),
    )
    .await;
    assert_eq!(reply["type"], "dependency_added", "{reply}");
    assert_eq!(
        state.work_db.get_gatekeeper_event("gk_test").unwrap().unwrap().state,
        GatekeeperEventState::Evaluating
    );
    assert_eq!(request(&state, enable).await["type"], "work_item_updated");
    assert_eq!(
        state
            .work_db
            .list_gatekeeper_actions_for_event("gk_test")
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn forged_scope_and_lifecycle_patches_leave_no_partial_writes_or_audit() {
    let (state, _dir, item) = fixture();
    let sibling = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Other item");
    for payload in [
        json!({"type": "update_work_item", "id": sibling.id, "patch": {"description": "Injected"}}),
        json!({"type": "update_work_item", "id": item.id, "patch": {"description": "Partial edit", "status": "done"}}),
        json!({"type": "update_work_item", "id": item.id, "patch": {"human_driven": false}}),
        json!({"type": "update_work_item", "id": item.id, "patch": {"priority": "critical"}}),
        json!({"type": "create_chore", "input": {"product_id": "prod_other", "name": "Other product", "autostart": false}}),
    ] {
        let before = snapshot(&state);
        let reply = request(&state, payload).await;
        assert!(
            matches!(
                reply["type"].as_str(),
                Some("gatekeeper_rejected" | "worker_tier_denied")
            ),
            "{reply}"
        );
        assert_eq!(snapshot(&state), before);
    }
}

#[tokio::test]
async fn forwarding_preserves_original_and_answer_bindings_and_requires_complete_explanations() {
    let (state, _dir, item) = fixture();
    let answer_type = json!({"kind": "multiple_choice", "choices": ["Archive", "Resume"], "options": [{"label": "Archive", "disposition": "archive"}, {"label": "Resume", "disposition": "resume"}]});
    let original = question(&state, &item, answer_type.clone());
    for explanation in [
        "Context:\nMissing consequences",
        "Context:\nAn exec_secret is blocked\nArchive:\nCancel work\nResume:\nContinue\nRecommendation:\nResume",
    ] {
        let before = snapshot(&state);
        let reply = request(
            &state,
            resolution(json!({"outcome": "forward", "text": "Continue this build?", "explanation": explanation})),
        )
        .await;
        assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
    let explanation = "Context:\nThe build needs a decision.\nArchive:\nCancel the build.\nResume:\nContinue the build.\nRecommendation:\nResume to complete the work.";
    let reply = request(
        &state,
        resolution(json!({"outcome": "forward", "text": "Continue this build?", "explanation": explanation})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let (stored, untouched): (String, String) = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT question_json, original_question_json FROM operator_questions WHERE id = 'oq_test'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(untouched, original);
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["answer_type"], answer_type);
    assert_eq!(stored["text"], "Continue this build?");
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Resume"}})),
    )
    .await;
    assert_eq!(reply["reason"], "event_required", "{reply}");
}

#[tokio::test]
async fn owner_dispositions_and_file_count_approvals_remain_human_only_while_evaluating() {
    for answer_type in [
        json!({"kind": "create_prerequisite_task", "name": "", "brief": "", "file_count_bypass": {"files": 33, "limit": 30}}),
        json!({"kind": "multiple_choice", "choices": ["Archive", "Resume"], "options": [{"label": "Archive", "disposition": "archive"}, {"label": "Resume", "disposition": "resume"}]}),
    ] {
        let (state, _dir, item) = fixture();
        question(&state, &item, answer_type);
        let before = snapshot(&state);
        let reply = request(
            &state,
            resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
        )
        .await;
        assert_eq!(reply["reason"], "human_only", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
}

#[tokio::test]
async fn notes_require_session_secret_and_digest_never_returns_it() {
    let (state, _dir, _) = fixture();
    for (token, body) in [("forged", "text".to_owned()), ("spawn-secret", "x".repeat(8193))] {
        let before = snapshot(&state);
        let reply = request(
            &state,
            json!({"type": "write_gatekeeper_notes", "event_id": "gk_test", "spawn_token": token, "body": body}),
        )
        .await;
        assert_eq!(reply["reason"], "scope", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
    assert_eq!(request(&state, json!({"type": "write_gatekeeper_notes", "event_id": "gk_test", "spawn_token": "spawn-secret", "body": "Background observations"})).await["type"], "gatekeeper_notes_written");
    let digest = request(&state, json!({"type": "get_gatekeeper_digest", "limit": 200})).await;
    assert_eq!(digest["digest"]["notes"], "Background observations");
    assert!(!digest.to_string().contains("spawn-secret"));
}

#[tokio::test]
async fn complete_on_yes_only_targets_an_unrun_linked_chore() {
    let (state, _dir, item) = fixture();
    let card =
        json!({"text": "Replace the build credential?", "answer_type": {"kind": "yes_no"}, "explanation": EXPLANATION});
    let before = snapshot(&state);
    let reply = request(
        &state,
        resolution(
            json!({"outcome": "raise_card", "on_item": item.id, "question": card, "complete_item_on_yes": true}),
        ),
    )
    .await;
    assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
    assert_eq!(snapshot(&state), before);
    request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Replace build credential", "autostart": false}})).await;
    let created = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap()[0]
        .target_id
        .clone();
    request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": created}}),
    )
    .await;
    let reply = request(
        &state,
        resolution(
            json!({"outcome": "raise_card", "on_item": created, "question": card, "complete_item_on_yes": true}),
        ),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let cards = state.work_db.list_operator_questions(&created).unwrap();
    assert!(cards[0].complete_item_on_yes);
    state
        .work_db
        .answer_operator_question(
            &cards[0].question.id,
            boss_protocol::OperatorAnswer::YesNo { value: true },
        )
        .unwrap();
    let work = state.work_db.get_work_item(&created).unwrap();
    let WorkItem::Chore(work) = work else {
        panic!("expected prerequisite chore")
    };
    assert_eq!(work.status, boss_protocol::TaskStatus::Done);
}

#[tokio::test]
async fn active_event_does_not_open_human_only_or_unaudited_routes() {
    let (state, _dir, item) = fixture();
    let requests = super::background_confinement::forbidden(&item.product_id, "project", &item.id);
    for payload in requests {
        // These ordinary routes are explicitly admitted by the active event.
        if (payload["type"] == "request_execution"
            && payload.get("force").is_none()
            && payload.get("bypass_dispatch_pause").is_none())
            || (payload["type"] == "update_work_item" && payload["patch"].get("description").is_some())
        {
            continue;
        }
        let before = snapshot(&state);
        let reply = request(&state, payload.clone()).await;
        assert!(
            matches!(
                reply["type"].as_str(),
                Some("worker_tier_denied" | "gatekeeper_rejected")
            ),
            "{payload}: {reply}"
        );
        assert_eq!(snapshot(&state), before);
    }
}

#[tokio::test]
async fn audit_failure_rolls_back_the_mutation_and_context() {
    let (state, _dir, item) = fixture();
    state.work_db.connect().unwrap().execute_batch("CREATE TRIGGER fail_gatekeeper_audit BEFORE INSERT ON gatekeeper_actions BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;").unwrap();
    let before = snapshot(&state);
    let reply = request(
        &state,
        json!({"type": "update_work_item", "id": item.id, "patch": {"description": "Must roll back"}}),
    )
    .await;
    assert_eq!(reply["type"], "work_error", "{reply}");
    assert_eq!(snapshot(&state), before);
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_gatekeeper_audit")
        .unwrap();
    assert_eq!(
        request(
            &state,
            json!({"type": "update_work_item", "id": item.id, "patch": {"description": "May commit"}})
        )
        .await["type"],
        "work_item_updated"
    );
}

#[tokio::test]
async fn concurrent_creations_share_one_atomic_cap() {
    let (state, _dir, item) = fixture();
    let first =
        json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "First", "autostart": false}});
    let second =
        json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Second", "autostart": false}});
    let (a, b) = tokio::join!(request(&state, first), request(&state, second));
    let replies = [a, b];
    assert_eq!(
        replies.iter().filter(|r| r["type"] == "work_item_created").count(),
        1,
        "{replies:?}"
    );
    assert_eq!(
        replies.iter().filter(|r| r["reason"] == "creation_limit").count(),
        1,
        "{replies:?}"
    );
    assert_eq!(
        state
            .work_db
            .list_gatekeeper_actions_for_event("gk_test")
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_shared_prerequisite_handles_a_bare_blocker_without_creating_more_work() {
    let (state, _dir, item) = fixture();
    assert_eq!(
        request(&state, resolution(json!({"outcome": "answer"}))).await["reason"],
        "invalid_resolution"
    );
    let shared = create_test_chore_manual(&state.work_db, item.product_id, "Shared fix");
    assert_eq!(
        request(
            &state,
            json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": shared.id}})
        )
        .await["type"],
        "dependency_added"
    );
    let reply = request(&state, resolution(json!({"outcome": "answer"}))).await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    assert_eq!(reply["detail"]["event"]["disposition"], "answered");
    let WorkItem::Chore(asking) = state.work_db.get_work_item(&item.id).unwrap() else {
        panic!("chore")
    };
    assert_eq!(asking.blocked_reason.as_deref(), Some("dependency"));
}

#[tokio::test]
async fn ordinary_answers_and_brief_repairs_resolve_the_pending_gate() {
    for decision in [
        json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}}),
        json!({"outcome": "push_back", "feedback": "Use the existing cached build result."}),
        json!({"outcome": "re_brief", "description": "The evidence is now included in the brief."}),
    ] {
        let (state, _dir, item) = fixture();
        question(&state, &item, json!({"kind": "yes_no"}));
        let reply = request(&state, resolution(decision)).await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
        assert_eq!(reply["detail"]["event"]["state"], "resolved");
        let WorkItem::Chore(asking) = state.work_db.get_work_item(&item.id).unwrap() else {
            panic!("chore")
        };
        assert_ne!(asking.blocked_reason.as_deref(), Some("awaiting_gatekeeper"));
        assert_eq!(asking.last_status_actor, "bg_coordinator");
        assert_eq!(
            state
                .work_db
                .list_gatekeeper_actions_for_event("gk_test")
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn answer_created_prerequisites_are_counted_and_a_second_creation_rolls_back() {
    for create_first in [false, true] {
        let (state, _dir, item) = fixture();
        question(
            &state,
            &item,
            json!({"kind": "create_prerequisite_task", "name": "Repair shared build", "brief": "Fix the broken build macro"}),
        );
        if create_first {
            request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Already filed", "autostart": false}})).await;
        }
        let before = snapshot(&state);
        let reply = request(
            &state,
            resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
        )
        .await;
        if create_first {
            assert_eq!(reply["reason"], "creation_limit", "{reply}");
            assert_eq!(snapshot(&state), before);
        } else {
            assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
            let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
            assert_eq!(actions.len(), 2);
            assert!(
                actions
                    .iter()
                    .any(|a| a.action_kind == boss_protocol::GatekeeperActionKind::CreatePrerequisite)
            );
        }
    }
}

#[tokio::test]
async fn ordinary_workers_cannot_use_gatekeeper_routes_even_with_tier_flag_disabled() {
    let (state, _dir, _) = fixture();
    state
        .worker_registry
        .register(std::process::id() as libc::pid_t, "worker");
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    for payload in [
        json!({"type": "get_gatekeeper_digest"}),
        json!({"type": "get_gatekeeper_event", "event_id": "gk_test"}),
        json!({"type": "write_gatekeeper_notes", "event_id": "gk_test", "spawn_token": "spawn-secret", "body": "forged"}),
        resolution(json!({"outcome": "re_brief", "description": "forged"})),
    ] {
        let before = snapshot(&state);
        let reply = request(&state, payload).await;
        assert_eq!(reply["reason"], "human_only", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
}

#[tokio::test]
async fn loop_cap_requires_a_human_card_and_keeps_the_pending_question() {
    let (state, _dir, item) = fixture();
    question(&state, &item, json!({"kind": "yes_no"}));
    for id in ["gk_previous_a", "gk_previous_b"] {
        state.work_db.connect().unwrap().execute("INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id,
            trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, disposition, created_at, resolved_at)
            SELECT ?1, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at,
            task_description_sha256, 'resolved', 're_briefed', created_at - 1, created_at - 1 FROM gatekeeper_events WHERE id = 'gk_test'", [id]).unwrap();
    }
    let before = snapshot(&state);
    for value in [
        json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}}),
        json!({"outcome": "push_back", "feedback": "Retry again"}),
        json!({"outcome": "re_brief", "description": "Retry again"}),
    ] {
        let reply = request(&state, resolution(value)).await;
        assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
    assert_eq!(
        request(
            &state,
            resolution(
                json!({"outcome": "forward", "text": "Replace the build credential?", "explanation": EXPLANATION})
            )
        )
        .await["type"],
        "gatekeeper_event"
    );
}

#[tokio::test]
async fn moving_an_unbound_card_to_a_new_prerequisite_preserves_the_original_evidence() {
    let (state, _dir, item) = fixture();
    let original = question(&state, &item, json!({"kind": "yes_no"}));
    request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Shared credential repair", "autostart": false}})).await;
    let created = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap()[0]
        .target_id
        .clone();
    request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": created}}),
    )
    .await;
    let reply = request(&state, resolution(json!({"outcome": "raise_card", "on_item": created,
        "question": {"text": "Replace the build credential?", "explanation": EXPLANATION, "answer_type": {"kind": "yes_no"}}, "complete_item_on_yes": true}))).await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let (status, evidence): (String, String) = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, original_question_json FROM operator_questions WHERE id = 'oq_test'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "withdrawn");
    assert_eq!(evidence, original);
    assert_eq!(state.work_db.list_operator_questions(&created).unwrap().len(), 1);
}

#[tokio::test]
async fn live_blocker_stays_pending_until_feedback_delivery_is_confirmed() {
    let (state, _dir, _) = fixture();
    state.work_db.connect().unwrap().execute_batch("UPDATE gatekeeper_events SET trigger_kind = 'live_blocked';
        INSERT INTO work_attention_items (id, execution_id, kind, status, title, body_markdown, created_at)
        SELECT 'atn_signal', execution_id, 'worker_blocked', 'open', 'Blocked', 'Need evidence', created_at FROM gatekeeper_events WHERE id = 'gk_test';").unwrap();
    let before = snapshot(&state);
    let reply = request(
        &state,
        resolution(json!({"outcome": "push_back", "feedback": "Use the included evidence"})),
    )
    .await;
    assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
    assert_eq!(snapshot(&state), before);
    let event = state.work_db.get_gatekeeper_event("gk_test").unwrap().unwrap();
    state
        .work_db
        .resolve_worker_signal_attentions_for_execution(&event.execution_id)
        .unwrap();
    assert_eq!(
        request(
            &state,
            resolution(json!({"outcome": "push_back", "feedback": "Use the included evidence"}))
        )
        .await["type"],
        "gatekeeper_event"
    );
}

#[tokio::test]
async fn ordinary_restart_is_audited_and_queues_behind_dispatch_pause() {
    let (state, _dir, item) = fixture();
    state.execution_coordinator.pause_dispatch(
        1,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("Keep workers paused during this decision").unwrap(),
    );
    request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Repair build", "autostart": false}})).await;
    let created = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap()[0]
        .target_id
        .clone();
    request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": created}}),
    )
    .await;
    request(
        &state,
        json!({"type": "update_work_item", "id": created, "patch": {"autostart": true}}),
    )
    .await;
    let reply = request(
        &state,
        json!({"type": "request_execution", "work_item_id": created, "audit_actor": "human", "explicit_start": true}),
    )
    .await;
    assert_eq!(reply["type"], "execution_requested", "{reply}");
    assert_eq!(reply["execution"]["status"], "ready", "{reply}");
    assert_eq!(reply["execution"]["operator_forced_admission"], false);
    assert!(state.execution_coordinator.is_dispatch_paused());
    let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
    assert_eq!(
        actions.last().unwrap().action_kind,
        boss_protocol::GatekeeperActionKind::RestartWorker
    );
    let execution_id = reply["execution"]["id"].as_str().unwrap();
    let reply = request(
        &state,
        json!({"type": "cancel_execution", "execution_id": execution_id, "queued_only": true}),
    )
    .await;
    assert_eq!(reply["type"], "execution_cancelled", "{reply}");
    assert_eq!(
        state
            .work_db
            .list_gatekeeper_actions_for_event("gk_test")
            .unwrap()
            .last()
            .unwrap()
            .action_kind,
        boss_protocol::GatekeeperActionKind::StopWorker
    );
}

#[tokio::test]
async fn bound_owner_actions_cannot_be_answered_or_replaced_and_survive_forwarding() {
    let (state, _dir, item) = fixture();
    question(&state, &item, json!({"kind": "yes_no"}));
    let action = boss_protocol::AnswerAction::parse(&format!("yes=start {}", item.id)).unwrap();
    let payload = json!({"outcome": "blocked", "summary": "Needs owner", "answer_actions": [action]}).to_string();
    state.work_db.connect().unwrap().execute("INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, created_at)
        SELECT 'proposal_bound', execution_id, work_item_id, 'run_done', ?1, 'bound', created_at FROM gatekeeper_events WHERE id = 'gk_test'", [&payload]).unwrap();
    state
        .work_db
        .connect()
        .unwrap()
        .execute_batch(
            "UPDATE gatekeeper_events SET proposal_id = 'proposal_bound' WHERE id = 'gk_test';
        UPDATE operator_questions SET proposal_id = 'proposal_bound' WHERE id = 'oq_test';",
        )
        .unwrap();
    for decision in [
        json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}}),
        json!({"outcome": "re_brief", "description": "Drop the owner action"}),
        json!({"outcome": "raise_card", "on_item": item.id, "question": {"text": "Replace the build credential?", "answer_type": {"kind": "yes_no"}, "explanation": EXPLANATION}}),
    ] {
        let before = snapshot(&state);
        let reply = request(&state, resolution(decision)).await;
        assert_eq!(reply["reason"], "human_only", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
    let reply = request(
        &state,
        resolution(json!({"outcome": "forward", "text": "Replace the build credential?", "explanation": EXPLANATION})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let stored: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT payload_json FROM worker_proposals WHERE id = 'proposal_bound'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, payload);
}
