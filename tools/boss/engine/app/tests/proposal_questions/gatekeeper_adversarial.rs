//! Real socket peers exercise authentication, atomic audit and scope rollback.
use super::*;
use boss_engine_app_fixtures::background_confinement::{child_requests, snapshot};
use boss_protocol::{GatekeeperDisposition, GatekeeperEventState, Task, WorkItemPatch};
use boss_work_db::WorkDbTestCreators;
use boss_work_db::WriteAttribution;
use boss_work_db::gatekeeper_guard::GatekeeperBinding;
use rusqlite::params;
use serde_json::{Value, json};

fn fixture() -> (Arc<ServerState>, tempfile::TempDir, Task) {
    fixture_with_server(test_server_state())
}

fn fixture_with_server(
    (state, dir): (Arc<ServerState>, tempfile::TempDir),
) -> (Arc<ServerState>, tempfile::TempDir, Task) {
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

fn placeholder_outcome(decision: &str) -> Value {
    json!({
        "situation": "A worker requested help.",
        "decision": decision,
        "reason": "The recorded evidence supports this resolution.",
        "actions": ["Applied the resolution."]
    })
}

fn resolution(value: Value) -> Value {
    json!({
        "type": "resolve_gatekeeper_event",
        "event_id": "gk_test",
        "outcome": placeholder_outcome("Reviewed the worker evidence"),
        "resolution": value
    })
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
async fn resolving_a_withdrawn_event_without_a_binding_reports_the_withdrawal_reason() {
    let (state, _dir, _) = fixture();
    state.bind_gatekeeper_event(None);
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE gatekeeper_events SET state = 'resolved', disposition = 'question_withdrawn',
             decision_summary = 'question withdrawn: task_not_parkable', resolved_at = strftime('%s', 'now')
             WHERE id = 'gk_test'",
            [],
        )
        .unwrap();
    let reply = request(
        &state,
        resolution(json!({"outcome": "push_back", "feedback": "Retry the worker"})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "event_required", "{reply}");
    assert_eq!(reply["event_id"], "gk_test", "{reply}");
    assert_eq!(reply["message"], "question withdrawn: task_not_parkable", "{reply}");
}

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
    // Creating with autostart=true (or omitted) clamps autostart to false per
    // design section 4; autostart=true still requires a blocks prerequisite edge.
    let reply = request(&state, json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "One prerequisite", "autostart": true}})).await;
    assert_eq!(reply["type"], "work_item_created", "{reply}");
    assert_eq!(reply["item"]["autostart"], false, "{reply}");
    let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
    let created = actions[0].target_id.clone();
    let WorkItem::Chore(created_chore) = state.work_db.get_work_item(&created).unwrap() else {
        panic!("expected chore");
    };
    assert!(!created_chore.autostart);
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
        resolution(json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Archive"}})),
    )
    .await;
    assert_eq!(reply["reason"], "event_required", "{reply}");
}

#[tokio::test]
async fn owner_dispositions_and_file_count_approvals_remain_human_only_while_evaluating() {
    for (answer_type, answer) in [
        (
            json!({"kind": "create_prerequisite_task", "name": "", "brief": "", "file_count_bypass": {"files": 33, "limit": 30}}),
            json!({"kind": "yes_no", "value": true}),
        ),
        (
            json!({"kind": "multiple_choice", "choices": ["Archive", "Resume"], "options": [{"label": "Archive", "disposition": "archive"}, {"label": "Resume", "disposition": "resume"}]}),
            json!({"kind": "multiple_choice", "value": "Archive"}),
        ),
    ] {
        let (state, _dir, item) = fixture();
        question(&state, &item, answer_type);
        let before = snapshot(&state);
        let reply = request(&state, resolution(json!({"outcome": "answer", "answer": answer}))).await;
        assert_eq!(reply["reason"], "human_only", "{reply}");
        assert_eq!(snapshot(&state), before);
    }
}

fn verbs_exhausted_card() -> Value {
    json!({
        "kind": "multiple_choice",
        "choices": ["Rebase and fix findings", "Hold this work", "Drop this review pass"],
        "options": [
            {"label": "Rebase and fix findings", "disposition": "resume"},
            {"label": "Hold this work", "disposition": "park"},
            {"label": "Drop this review pass", "disposition": "archive"}
        ]
    })
}

fn explanation_for(answer_type: &Value) -> String {
    let choices = answer_type["choices"]
        .as_array()
        .expect("multiple-choice card lists choices");
    let mut body = String::from("Context:\nThe work needs a decision.\n");
    for choice in choices {
        let label = choice.as_str().expect("choice label");
        body.push_str(label);
        body.push_str(":\nTake this option.\n");
    }
    body.push_str("Recommendation:\n");
    body.push_str(choices[0].as_str().expect("first choice"));
    body.push_str(" to continue the work.");
    body
}

async fn refuse_then_forward(state: &Arc<ServerState>, item: &Task, answer_type: Value, choice: &str) {
    let original = question(state, item, answer_type.clone());
    let before = snapshot(state);
    let reply = request(
        state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": choice}})),
    )
    .await;
    assert_eq!(reply["reason"], "human_only", "{choice}: {reply}");
    assert_eq!(snapshot(state), before, "{choice}");
    let explanation = explanation_for(&answer_type);
    let reply = request(
        state,
        resolution(json!({"outcome": "forward", "text": "Proceed?", "explanation": explanation})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{choice}: {reply}");
    assert_eq!(
        reply["detail"]["event"]["disposition"], "forwarded",
        "{choice}: {reply}"
    );
    let stored = state.work_db.list_operator_questions(&item.id).unwrap();
    assert_eq!(
        stored[0].status,
        boss_protocol::OperatorQuestionStatus::Open,
        "{choice}"
    );
    let stored_json: Value = serde_json::from_str(
        &state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT question_json FROM operator_questions WHERE id = 'oq_test'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stored_json["answer_type"], answer_type, "{choice}");
    let original_json: Value = serde_json::from_str(&original).unwrap();
    assert_eq!(
        stored_json["answer_type"]["options"], original_json["answer_type"]["options"],
        "{choice}"
    );
}

#[tokio::test]
async fn resume_type_answer_is_accepted_and_the_work_re_dispatches() {
    let (state, _dir, item) = fixture();
    question(&state, &item, verbs_exhausted_card());
    let asking = state
        .work_db
        .get_gatekeeper_event("gk_test")
        .unwrap()
        .unwrap()
        .execution_id;
    // Verbs-exhausted cards are raised by a progression run. Resume must
    // re-dispatch an ordinary worker instead of restoring the stuck
    // progression state.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
            [&asking],
        )
        .unwrap();
    let reply = request(
        &state,
        resolution(
            json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Rebase and fix findings"}}),
        ),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");
    let stored = state.work_db.list_operator_questions(&item.id).unwrap();
    assert_eq!(stored[0].status, boss_protocol::OperatorQuestionStatus::Answered);
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&item.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(updated.status, boss_protocol::TaskStatus::Todo);
    assert!(updated.autostart);
    let execs = state.work_db.list_executions(Some(&item.id)).unwrap();
    assert!(
        execs
            .iter()
            .any(|execution| { execution.id != asking && !execution.status.is_terminal() }),
        "resume-type answer must queue a continuation: {execs:?}"
    );
}

#[tokio::test]
async fn park_archive_and_discard_answers_stay_human_only() {
    for (mut answer_type, choice) in [
        (verbs_exhausted_card(), "Hold this work"),
        (verbs_exhausted_card(), "Drop this review pass"),
        (
            json!({
                "kind": "multiple_choice",
                "choices": ["Keep going", "Drop this revision"],
                "options": [
                    {"label": "Keep going", "disposition": "resume"},
                    {"label": "Drop this revision", "disposition": "archive_revision", "target": "task_discard"}
                ]
            }),
            "Drop this revision",
        ),
        (
            json!({
                "kind": "multiple_choice",
                "choices": ["Remove the wait", "Keep waiting"],
                "options": [
                    {"label": "Remove the wait", "disposition": "remove_dependency", "target": "task_prereq"},
                    {"label": "Keep waiting", "disposition": "resume"}
                ]
            }),
            "Remove the wait",
        ),
    ] {
        let (state, _dir, item) = fixture();
        wire_real_targets(&state, &item, &mut answer_type);
        refuse_then_forward(&state, &item, answer_type, choice).await;
    }
}

/// Forwarding refuses an option the engine could not perform, so give each
/// targeted option a real target: a revision of the asking item's chain, or a
/// work item it waits on.
fn wire_real_targets(state: &ServerState, item: &Task, answer_type: &mut Value) {
    for option in answer_type["options"]
        .as_array_mut()
        .expect("multiple-choice card lists options")
    {
        if option.get("target").is_none() {
            continue;
        }
        let other = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Target");
        let conn = state.work_db.connect().unwrap();
        match option["disposition"].as_str() {
            Some("archive_revision") => conn.execute(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
                params![other.id, item.id],
            ),
            _ => conn.execute(
                "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
                 VALUES (?1, ?2, 'blocks', '1')",
                params![item.id, other.id],
            ),
        }
        .unwrap();
        option["target"] = json!(other.id);
    }
}

#[tokio::test]
async fn restart_answer_clears_dispatch_failed_stamps() {
    let (state, _dir, item) = fixture();
    question(
        &state,
        &item,
        json!({
            "kind": "multiple_choice",
            "choices": ["Start it again", "Hold this work"],
            "options": [
                {"label": "Start it again", "disposition": "restart"},
                {"label": "Hold this work", "disposition": "park"}
            ]
        }),
    );
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET dispatch_failed_reason = 'cube_workspace_lease_failed',
             dispatch_failed_error = 'spawn failed', dispatch_failed_at = '1' WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Start it again"}})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&item.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(updated.last_status_actor, "bg_coordinator");
    assert!(updated.dispatch_failed_reason.is_none(), "{updated:?}");
    assert!(updated.dispatch_failed_error.is_none(), "{updated:?}");
    assert!(updated.dispatch_failed_at.is_none(), "{updated:?}");
    assert_eq!(updated.status, boss_protocol::TaskStatus::Todo);
    assert!(updated.autostart);
    let execs = state.work_db.list_executions(Some(&item.id)).unwrap();
    assert!(
        execs.iter().any(|execution| !execution.status.is_terminal()),
        "restart must queue a continuation: {execs:?}"
    );
}

#[tokio::test]
async fn retry_ci_answer_resets_ci_attempts() {
    let (state, _dir, item) = fixture();
    question(
        &state,
        &item,
        json!({
            "kind": "multiple_choice",
            "choices": ["Retry CI", "Hold this work"],
            "options": [
                {"label": "Retry CI", "disposition": "retry_ci"},
                {"label": "Hold this work", "disposition": "park"}
            ]
        }),
    );
    let conn = state.work_db.connect().unwrap();
    conn.execute("UPDATE tasks SET ci_attempts_used = 3 WHERE id = ?1", [&item.id])
        .unwrap();
    conn.execute(
        "INSERT INTO task_blocked_signals(work_item_id, reason, created_at) VALUES (?1, 'ci_failure_exhausted', '1')",
        [&item.id],
    )
    .unwrap();
    drop(conn);
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Retry CI"}})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&item.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(updated.ci_attempts_used, 0, "{updated:?}");
    let open_signals: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_blocked_signals WHERE work_item_id = ?1 AND reason = 'ci_failure_exhausted'
             AND cleared_at IS NULL",
            [&item.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(open_signals, 0, "CI exhaustion must be cleared");
}

#[tokio::test]
async fn resume_type_answer_on_a_failed_revision_queues_a_new_execution() {
    let (state, _dir) = test_server_state();
    let product = create_test_product(&state.work_db);
    let parent = create_test_chore_manual(&state.work_db, product.id, "PR owner");
    state
        .work_db
        .update_task(
            &parent.id,
            WorkItemPatch::builder()
                .status("in_review")
                .pr_url("https://github.com/spinyfin/mono/pull/4749")
                .build(),
            "engine",
        )
        .unwrap();
    let revision = state
        .work_db
        .create_revision_with_attribution(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .description("Review revision")
                .autostart(false)
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
            WriteAttribution {
                actor: "engine",
                provenance: None,
            },
        )
        .unwrap();
    let asking = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Failed)
                .build(),
        )
        .unwrap()
        .id;
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND id != ?2",
            params![revision.id, asking],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper',
             dispatch_failed_reason = 'cube_workspace_lease_failed',
             dispatch_failed_error = 'spawn failed', dispatch_failed_at = '1' WHERE id = ?1",
            [&revision.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, coordinator_spawn_token, created_at, started_at)
             VALUES ('gk_test', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', 'spawn-secret', strftime('%s', 'now'), strftime('%s', 'now'))",
            params![
                revision.id,
                revision.product_id,
                asking,
                revision.updated_at,
                boss_work_db::gatekeeper::task_description_sha256(&revision.description)
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_attention_items (id, execution_id, kind, status, title, body_markdown, created_at)
             VALUES ('atn_park', ?1, 'run_done_declared_blocked', 'open', 'Parked', 'Held after spawn failure', '1')",
            [&asking],
        )
        .unwrap();
    }
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_test".into(),
        spawn_token: "spawn-secret".into(),
    }));
    question(&state, &revision, verbs_exhausted_card());
    let reply = request(
        &state,
        resolution(
            json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Rebase and fix findings"}}),
        ),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");
    let WorkItem::Task(updated) = state.work_db.get_work_item(&revision.id).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(updated.status, boss_protocol::TaskStatus::Todo);
    assert!(updated.autostart);
    assert_eq!(updated.last_status_actor, "bg_coordinator");
    let open_park: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM work_attention_items WHERE id = 'atn_park' AND status = 'open'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        open_park, 1,
        "background admission does not resolve deliberate-park attention"
    );
    let execs = state.work_db.list_executions(Some(&revision.id)).unwrap();
    assert!(
        execs.iter().any(|execution| {
            execution.id != asking
                && execution.kind == boss_protocol::ExecutionKind::RevisionImplementation
                && !execution.status.is_terminal()
        }),
        "resume-type answer must queue a revision continuation: {execs:?}"
    );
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
    assert_eq!(digest["digest"]["notes"], "");
    let action = &digest["digest"]["events"][0]["actions"][0];
    let detail: serde_json::Value = serde_json::from_str(action["detail_json"].as_str().unwrap()).unwrap();
    assert_eq!(detail["body"], "Background observations");
    assert_eq!(detail["scope"], "event");
    assert!(!digest.to_string().contains("spawn-secret"));
}

#[tokio::test]
async fn complete_on_yes_completes_an_unrun_linked_chore() {
    let (state, _dir, item) = fixture();
    let card =
        json!({"text": "Replace the build credential?", "answer_type": {"kind": "yes_no"}, "explanation": EXPLANATION});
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

#[tokio::test]
async fn resolutions_queue_continuations_and_unblock_to_ready_when_prerequisite_completes() {
    // 1. PushBack and ReBrief queue a ready continuation preserving preferred_workspace_id.
    for outcome in [
        json!({"outcome": "push_back", "feedback": "Check the generated schema file"}),
        json!({"outcome": "re_brief", "description": "Updated brief with concrete steps"}),
    ] {
        let (state, _dir, item) = fixture();
        state.execution_coordinator.pause_dispatch(
            1,
            boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
            boss_protocol::PauseReason::new("Inspect queued continuation deterministically").unwrap(),
        );
        let asking_exec = state
            .work_db
            .get_gatekeeper_event("gk_test")
            .unwrap()
            .unwrap()
            .execution_id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET preferred_workspace_id = 'ws-sticky' WHERE id = ?1",
                [&asking_exec],
            )
            .unwrap();
        let reply = request(&state, resolution(outcome)).await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
        let executions = state.work_db.list_executions(Some(&item.id)).unwrap();
        let continuation = executions
            .iter()
            .find(|e| e.id != asking_exec)
            .expect("ready continuation must be queued");
        assert_eq!(continuation.status, boss_protocol::ExecutionStatus::Ready);
        assert_eq!(continuation.preferred_workspace_id.as_deref(), Some("ws-sticky"));
        assert!(
            !state
                .work_db
                .execution_has_operator_forced_admission(&continuation.id)
                .unwrap()
        );
    }

    // 2. Answer(None) and RaiseCard on a prerequisite queue a waiting_dependency
    // continuation that promotes to ready when the prerequisite finishes.
    for use_raise_card in [false, true] {
        let (state, _dir, item) = fixture();
        state.execution_coordinator.pause_dispatch(
            1,
            boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
            boss_protocol::PauseReason::new("Inspect queued continuation deterministically").unwrap(),
        );
        let asking_exec = state
            .work_db
            .get_gatekeeper_event("gk_test")
            .unwrap()
            .unwrap()
            .execution_id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET preferred_workspace_id = 'ws-prereq' WHERE id = ?1",
                [&asking_exec],
            )
            .unwrap();
        request(
            &state,
            json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Shared blocker", "autostart": false}}),
        )
        .await;
        let prereq = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap()[0]
            .target_id
            .clone();
        request(
            &state,
            json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": prereq}}),
        )
        .await;
        let res = if use_raise_card {
            json!({"outcome": "raise_card", "on_item": prereq,
                "question": {"text": "Replace the build credential?", "explanation": EXPLANATION, "answer_type": {"kind": "yes_no"}},
                "complete_item_on_yes": true})
        } else {
            json!({"outcome": "answer"})
        };
        let reply = request(&state, resolution(res)).await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
        let WorkItem::Chore(task) = state.work_db.get_work_item(&item.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(task.blocked_reason.as_deref(), Some("dependency"));
        let executions = state.work_db.list_executions(Some(&item.id)).unwrap();
        let waiting = executions
            .iter()
            .find(|e| e.id != asking_exec)
            .expect("waiting_dependency continuation must be queued");
        assert_eq!(waiting.status, boss_protocol::ExecutionStatus::WaitingDependency);
        assert_eq!(waiting.preferred_workspace_id.as_deref(), Some("ws-prereq"));

        // Complete the prerequisite and confirm the continuation promotes to ready.
        if use_raise_card {
            let qid = state.work_db.list_operator_questions(&prereq).unwrap()[0]
                .question
                .id
                .clone();
            state
                .work_db
                .answer_operator_question(&qid, boss_protocol::OperatorAnswer::YesNo { value: true })
                .unwrap();
        } else {
            state
                .work_db
                .update_task(&prereq, WorkItemPatch::builder().status("done").build(), "human")
                .unwrap();
        }
        let WorkItem::Chore(unblocked) = state.work_db.get_work_item(&item.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(unblocked.status, boss_protocol::TaskStatus::Todo);
        let promoted = state.work_db.get_execution(&waiting.id).unwrap();
        assert!(
            matches!(
                promoted.status,
                boss_protocol::ExecutionStatus::Ready
                    | boss_protocol::ExecutionStatus::Claimed
                    | boss_protocol::ExecutionStatus::Running
            ),
            "continuation must become dispatchable after prerequisite completes, got {:?}",
            promoted.status
        );
    }
}

#[tokio::test]
async fn background_answer_does_not_inherit_operator_forced_admission_past_dispatch_pause() {
    let (state, _dir, item) = fixture();
    let asking_exec = state
        .work_db
        .get_gatekeeper_event("gk_test")
        .unwrap()
        .unwrap()
        .execution_id;
    state.work_db.mark_execution_force_launched(&asking_exec).unwrap();
    state.execution_coordinator.pause_dispatch(
        1,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("Paused by human").unwrap(),
    );
    question(&state, &item, json!({"kind": "yes_no"}));
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    assert!(state.execution_coordinator.is_dispatch_paused());
    let executions = state.work_db.list_executions(Some(&item.id)).unwrap();
    let continuation = executions
        .iter()
        .find(|e| e.id != asking_exec)
        .expect("ready continuation must be queued");
    assert_eq!(continuation.status, boss_protocol::ExecutionStatus::Ready);
    assert!(
        !state
            .work_db
            .execution_has_operator_forced_admission(&continuation.id)
            .unwrap(),
        "background answer must not stamp operator_forced_admission"
    );
    assert!(
        !state.work_db.execution_force_launched(&continuation.id).unwrap(),
        "background answer must not inherit force_launched privilege"
    );

    // Gated variant: link a prerequisite first, then answer — the waiting_dependency
    // continuation must also carry neither operator_forced_admission nor force_launched lineage.
    let (state, _dir, item) = fixture();
    let asking_exec = state
        .work_db
        .get_gatekeeper_event("gk_test")
        .unwrap()
        .unwrap()
        .execution_id;
    state.work_db.mark_execution_force_launched(&asking_exec).unwrap();
    state.execution_coordinator.pause_dispatch(
        1,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("Paused by human").unwrap(),
    );
    let prereq = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Gating prereq");
    let link_reply = request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": prereq.id}}),
    )
    .await;
    assert_eq!(link_reply["type"], "dependency_added", "{link_reply}");
    question(&state, &item, json!({"kind": "yes_no"}));
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let executions = state.work_db.list_executions(Some(&item.id)).unwrap();
    let gated_continuation = executions
        .iter()
        .find(|e| e.id != asking_exec)
        .expect("waiting_dependency continuation must be queued");
    assert_eq!(
        gated_continuation.status,
        boss_protocol::ExecutionStatus::WaitingDependency
    );
    assert!(
        !state
            .work_db
            .execution_has_operator_forced_admission(&gated_continuation.id)
            .unwrap(),
        "gated background answer must not stamp operator_forced_admission"
    );
    assert!(
        !state.work_db.execution_force_launched(&gated_continuation.id).unwrap(),
        "gated background answer must not inherit force_launched lineage"
    );
}

#[tokio::test]
async fn answer_prerequisite_link_and_same_name_dedup_are_link_only_and_respect_operator_edits() {
    // Explicit link and same-name dedup must not enable autostart or start an existing task.
    for is_explicit_link in [true, false] {
        let (state, _dir, item) = fixture();
        let existing = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Existing backlog fix");
        assert!(!existing.autostart);
        let answer_type = if is_explicit_link {
            json!({"kind": "link_prerequisite_task", "work_item_id": existing.id, "name": existing.name})
        } else {
            json!({"kind": "create_prerequisite_task", "name": "Existing backlog fix", "brief": "Fix it"})
        };
        question(&state, &item, answer_type);
        let reply = request(
            &state,
            resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
        let WorkItem::Chore(refreshed) = state.work_db.get_work_item(&existing.id).unwrap() else {
            panic!("expected chore");
        };
        assert!(
            !refreshed.autostart,
            "existing out-of-scope prerequisite must remain autostart=false"
        );
        assert!(
            state.work_db.list_executions(Some(&existing.id)).unwrap().is_empty(),
            "existing out-of-scope prerequisite must not be started"
        );
        let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
        assert!(
            actions
                .iter()
                .any(|a| a.action_kind == boss_protocol::GatekeeperActionKind::AddDependency
                    && a.target_id == existing.id),
            "existing prerequisite link must be recorded in gatekeeper_actions: {actions:?}"
        );
    }

    // A human edit to the existing prerequisite after event creation supersedes the event.
    for is_explicit_link in [true, false] {
        let (state, _dir, item) = fixture();
        let existing = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Shared backlog fix");
        let answer_type = if is_explicit_link {
            json!({"kind": "link_prerequisite_task", "work_item_id": existing.id, "name": existing.name})
        } else {
            json!({"kind": "create_prerequisite_task", "name": "Shared backlog fix", "brief": "Fix it"})
        };
        question(&state, &item, answer_type);
        state
            .work_db
            .update_task(
                &existing.id,
                WorkItemPatch::builder()
                    .description("Human edited prerequisite")
                    .build(),
                "human",
            )
            .unwrap();
        let reply = request(
            &state,
            resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_superseded_by_operator", "{reply}");
        assert!(
            state
                .work_db
                .list_dependencies(boss_protocol::ListDependenciesInput {
                    work_item: item.id.clone(),
                    direction: None,
                })
                .unwrap()
                .prerequisites
                .is_empty(),
            "superseded answer must not add dependency edges"
        );
        let detail = state.work_db.gatekeeper_event_detail("gk_test").unwrap();
        assert_eq!(detail.event.state, GatekeeperEventState::Resolved);
        assert_eq!(
            detail.event.disposition,
            Some(GatekeeperDisposition::SupersededByOperator)
        );
        let questions = state.work_db.list_operator_questions(&item.id).unwrap();
        assert!(
            questions
                .iter()
                .any(|q| q.status == boss_protocol::OperatorQuestionStatus::Open),
            "superseded event must promote the pending question to a visible open card: {questions:?}"
        );
        let WorkItem::Chore(refreshed_item) = state.work_db.get_work_item(&item.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(
            refreshed_item.blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        let follow_up = request(
            &state,
            json!({"type": "update_work_item", "id": item.id, "patch": {"description": "Stale turn write"}}),
        )
        .await;
        assert_eq!(
            follow_up["type"], "gatekeeper_superseded_by_operator",
            "stale binding must be refused after implicit-target supersession: {follow_up}"
        );
    }
}

#[tokio::test]
async fn answer_create_prerequisite_in_project_orders_new_prerequisite_ahead_of_asker() {
    let (state, _dir) = test_server_state();
    state.execution_coordinator.pause_dispatch(
        1,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("Hold dispatch so Ready state is observable").unwrap(),
    );
    let product = create_test_product(&state.work_db);
    let project = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Ordered Project")
                .no_design_task(true)
                .build(),
        )
        .unwrap();
    let asker = state
        .work_db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Asker project task")
                .description("Needs a new prerequisite first")
                .build(),
        )
        .unwrap();
    let asking_exec = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&asker.id)
                .kind(boss_protocol::ExecutionKind::TaskImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
            [&asker.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, coordinator_spawn_token, created_at, started_at)
             VALUES ('gk_test', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', 'spawn-secret', strftime('%s', 'now'), strftime('%s', 'now'))",
            params![
                asker.id,
                asker.product_id,
                asking_exec.id,
                asker.updated_at,
                boss_work_db::gatekeeper::task_description_sha256(&asker.description)
            ],
        )
        .unwrap();
    }
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_test".into(),
        spawn_token: "spawn-secret".into(),
    }));
    question(
        &state,
        &asker,
        json!({"kind": "create_prerequisite_task", "name": "Brand new project prereq", "brief": "Ship prerequisite first"}),
    );

    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");

    let deps = state
        .work_db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: asker.id.clone(),
            direction: None,
        })
        .unwrap();
    assert_eq!(deps.prerequisites.len(), 1, "expected one newly created prerequisite");
    let prereq_id = deps.prerequisites[0].prerequisite_id.clone();

    let WorkItem::Task(prereq_task) = state.work_db.get_work_item(&prereq_id).unwrap() else {
        panic!("expected project task prerequisite");
    };
    let WorkItem::Task(asker_task) = state.work_db.get_work_item(&asker.id).unwrap() else {
        panic!("expected project task asker");
    };
    assert!(
        prereq_task.ordinal < asker_task.ordinal,
        "newly created project prerequisite must be ordered ahead of asker: prereq={:?} asker={:?}",
        prereq_task.ordinal,
        asker_task.ordinal
    );
    assert_eq!(asker_task.status, boss_protocol::TaskStatus::Blocked);
    assert_eq!(asker_task.blocked_reason.as_deref(), Some("dependency"));

    state.work_db.reconcile_product_executions(&product.id).unwrap();
    let prereq_execs = state.work_db.list_executions(Some(&prereq_id)).unwrap();
    assert!(
        prereq_execs
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready),
        "newly created prerequisite must be ready after project reconcile: {prereq_execs:?}"
    );
    let asker_execs = state.work_db.list_executions(Some(&asker.id)).unwrap();
    assert!(
        asker_execs
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::WaitingDependency),
        "asker must remain gated while prerequisite is incomplete: {asker_execs:?}"
    );

    state
        .work_db
        .update_task(&prereq_id, WorkItemPatch::builder().status("done").build(), "human")
        .unwrap();
    state.work_db.reconcile_product_executions(&product.id).unwrap();

    let WorkItem::Task(released_asker) = state.work_db.get_work_item(&asker.id).unwrap() else {
        panic!("expected project task asker");
    };
    assert_eq!(released_asker.status, boss_protocol::TaskStatus::Todo);
    assert_eq!(released_asker.blocked_reason, None);
    let released_execs = state.work_db.list_executions(Some(&asker.id)).unwrap();
    assert!(
        released_execs
            .iter()
            .any(|e| e.status == boss_protocol::ExecutionStatus::Ready),
        "asker must be released to ready once prerequisite completes: {released_execs:?}"
    );
}

#[tokio::test]
async fn gatekeeper_creation_refuses_forbidden_input_fields_with_no_writes() {
    let (state, _dir, item) = fixture();
    let sibling = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Sibling");
    let project = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&item.product_id)
                .name("Project")
                .build(),
        )
        .unwrap();
    let forbidden_chore_fields: Vec<Value> = vec![
        json!({"force_duplicate": true}),
        json!({"human_driven": true}),
        json!({"deferred": true}),
        json!({"depends_on": [sibling.id]}),
        json!({"repo_remote_url": "https://github.com/example/other.git"}),
        json!({"driver": "codex"}),
        json!({"model_override": "claude-opus-4"}),
        json!({"reasoning": "investigation"}),
        json!({"priority": "low"}),
    ];
    for extra in &forbidden_chore_fields {
        let mut chore_input = json!({"product_id": item.product_id, "name": "Bad chore", "autostart": false});
        chore_input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let before = snapshot(&state);
        let reply = request(&state, json!({"type": "create_chore", "input": chore_input})).await;
        assert_eq!(reply["type"], "gatekeeper_rejected", "{extra}: {reply}");
        assert_eq!(reply["reason"], "scope", "{extra}: {reply}");
        assert_eq!(snapshot(&state), before, "{extra}");

        let mut task_input =
            json!({"product_id": item.product_id, "project_id": project.id, "name": "Bad task", "autostart": false});
        task_input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let before = snapshot(&state);
        let reply = request(&state, json!({"type": "create_task", "input": task_input})).await;
        assert_eq!(reply["type"], "gatekeeper_rejected", "{extra}: {reply}");
        assert_eq!(reply["reason"], "scope", "{extra}: {reply}");
        assert_eq!(snapshot(&state), before, "{extra}");
    }
    for extra in [
        json!({"force_duplicate": true}),
        json!({"depends_on": [sibling.id]}),
        json!({"driver": "codex"}),
        json!({"model_override": "claude-opus-4"}),
        json!({"reasoning": "investigation"}),
        json!({"priority": "low"}),
        json!({"ci_fix": true}),
    ] {
        let mut rev_input = json!({"parent_task_id": item.id, "description": "Bad rev", "autostart": false});
        rev_input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let before = snapshot(&state);
        let reply = request(&state, json!({"type": "create_revision", "input": rev_input})).await;
        assert_eq!(reply["type"], "gatekeeper_rejected", "{extra}: {reply}");
        assert_eq!(reply["reason"], "scope", "{extra}: {reply}");
        assert_eq!(snapshot(&state), before, "{extra}");
    }
}

#[tokio::test]
async fn background_creation_and_update_accept_only_high_priority() {
    let key = boss_work_db::flags::COORDINATOR_CRITICAL_SUGGESTIONS_KEY;
    let priority_of = |state: &Arc<ServerState>, id: &str| -> String {
        state
            .work_db
            .connect()
            .unwrap()
            .query_row("SELECT priority FROM tasks WHERE id = ?1", [id], |row| row.get(0))
            .unwrap()
    };

    // A chore may be filed directly at high.
    let (state, _dir, item) = fixture();
    let reply = request(
        &state,
        json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "High chore", "autostart": false, "priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "work_item_created", "{reply}");
    let chore_id = reply["item"]["id"].as_str().unwrap();
    assert_eq!(priority_of(&state, chore_id), "high");

    // A task may be filed directly at high.
    let (state, _dir, item) = fixture();
    let project = state
        .work_db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&item.product_id)
                .name("Project")
                .build(),
        )
        .unwrap();
    let reply = request(
        &state,
        json!({"type": "create_task", "input": {"product_id": item.product_id, "project_id": project.id, "name": "High task", "autostart": false, "priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "work_item_created", "{reply}");
    let task_id = reply["item"]["id"].as_str().unwrap();
    assert_eq!(priority_of(&state, task_id), "high");

    // A scoped update may raise the event's own item to high.
    let (state, _dir, item) = fixture();
    let reply = request(
        &state,
        json!({"type": "update_work_item", "id": item.id, "patch": {"priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "work_item_updated", "{reply}");
    assert_eq!(priority_of(&state, &item.id), "high");

    // A scoped update may not demote an owner-confirmed critical item.
    let (state, _dir, item) = fixture();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET priority = 'critical', critical_set_by = 'human' WHERE id = ?1",
            [&item.id],
        )
        .unwrap();
    }
    let reply = request(
        &state,
        json!({"type": "update_work_item", "id": item.id, "patch": {"priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "scope", "{reply}");
    let (priority, critical_set_by): (String, Option<String>) = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT priority, critical_set_by FROM tasks WHERE id = ?1",
            [&item.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(priority, "critical");
    assert_eq!(critical_set_by.as_deref(), Some("human"));

    // Raising a chain root may not cascade over an owner-confirmed critical revision.
    let (state, _dir, item) = fixture();
    let revision = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Critical revision");
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, priority = 'critical', critical_set_by = 'human' WHERE id = ?1",
            params![revision.id, item.id],
        )
        .unwrap();
    let reply = request(
        &state,
        json!({"type": "update_work_item", "id": item.id, "patch": {"priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "scope", "{reply}");
    assert_eq!(priority_of(&state, &item.id), "medium");
    let (priority, critical_set_by): (String, Option<String>) = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT priority, critical_set_by FROM tasks WHERE id = ?1",
            [&revision.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(priority, "critical");
    assert_eq!(critical_set_by.as_deref(), Some("human"));

    // With the switch off, today's blanket refusal is restored.
    let (state, _dir, item) = fixture();
    state.work_db.set_metadata(key, "false").unwrap();
    let reply = request(
        &state,
        json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "High chore", "autostart": false, "priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "scope", "{reply}");
    let reply = request(
        &state,
        json!({"type": "update_work_item", "id": item.id, "patch": {"priority": "high"}}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "scope", "{reply}");
    assert_eq!(priority_of(&state, &item.id), "medium");
}

#[tokio::test]
async fn human_dependency_and_question_writes_supersede_evaluating_events() {
    // Adding a dependency outside the gatekeeper transaction supersedes the event.
    let (state, _dir, item) = fixture();
    let other = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Other");
    state
        .work_db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: item.id.clone(),
            prerequisite: other.id.clone(),
            relation: Some("blocks".into()),
        })
        .unwrap();
    let reply = request(
        &state,
        resolution(json!({"outcome": "push_back", "feedback": "Try again"})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_superseded_by_operator", "{reply}");

    // Removing a dependency outside the gatekeeper transaction supersedes the event.
    let (state, _dir, item) = fixture();
    let other = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Other");
    request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": other.id}}),
    )
    .await;
    state
        .work_db
        .remove_dependency(boss_protocol::RemoveDependencyInput {
            dependent: item.id.clone(),
            prerequisite: other.id.clone(),
            relation: Some("blocks".into()),
            reason: None,
        })
        .unwrap();
    let reply = request(
        &state,
        resolution(json!({"outcome": "push_back", "feedback": "Try again"})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_superseded_by_operator", "{reply}");

    // A human answering the pending question supersedes the event.
    let (state, _dir, item) = fixture();
    question(&state, &item, json!({"kind": "yes_no"}));
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE operator_questions SET status = 'answered', answered_by = 'human' WHERE id = 'oq_test'",
            [],
        )
        .unwrap();
    let reply = request(
        &state,
        resolution(json!({"outcome": "push_back", "feedback": "Try again"})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_superseded_by_operator", "{reply}");
}

#[tokio::test]
async fn engine_minted_revision_edge_does_not_supersede_evaluating_event() {
    let (state, _dir) = test_server_state();
    let product = create_test_product(&state.work_db);
    let root = create_test_chore_manual(&state.work_db, product.id.clone(), "Chain root");
    state
        .work_db
        .update_task(
            &root.id,
            WorkItemPatch::builder()
                .status("in_review")
                .pr_url("https://github.com/spinyfin/mono/pull/9999")
                .build(),
            "engine",
        )
        .unwrap();
    let pr_checker = boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open);
    let rev1 = state
        .work_db
        .create_revision_with_attribution(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .description("First revision")
                .build(),
            &pr_checker,
            WriteAttribution {
                actor: "engine",
                provenance: None,
            },
        )
        .unwrap();
    let exec = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&rev1.id)
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
            [&rev1.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, coordinator_spawn_token, created_at, started_at)
             VALUES ('gk_test', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', 'spawn-secret', strftime('%s', 'now'), strftime('%s', 'now'))",
            params![
                rev1.id,
                rev1.product_id,
                exec.id,
                rev1.updated_at,
                boss_work_db::gatekeeper::task_description_sha256(&rev1.description)
            ],
        )
        .unwrap();
    }
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_test".into(),
        spawn_token: "spawn-secret".into(),
    }));

    // Engine mints a follow-up CI/review revision on the same chain, auto-gating it behind rev1.
    let rev2 = state
        .work_db
        .create_revision_with_attribution(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&root.id)
                .description("Second engine-minted revision")
                .build(),
            &pr_checker,
            WriteAttribution {
                actor: "engine",
                provenance: None,
            },
        )
        .unwrap();
    let rev2_deps = state
        .work_db
        .list_dependencies(boss_protocol::ListDependenciesInput {
            work_item: rev2.id.clone(),
            direction: None,
        })
        .unwrap();
    assert!(
        rev2_deps.prerequisites.iter().any(|e| e.prerequisite_id == rev1.id),
        "second revision must auto-gate behind the asking revision: {rev2_deps:?}"
    );
    let detail = state.work_db.gatekeeper_event_detail("gk_test").unwrap();
    assert_eq!(
        detail.event.state,
        GatekeeperEventState::Evaluating,
        "engine-minted revision edge must not supersede evaluating event: {:?}",
        detail.event
    );
    assert_eq!(detail.event.disposition, None);

    // By contrast, a human dependency edit on rev1 DOES supersede the evaluating event.
    let other = create_test_chore_manual(&state.work_db, product.id, "Human prereq");
    state
        .work_db
        .add_dependency(boss_protocol::AddDependencyInput {
            dependent: rev1.id.clone(),
            prerequisite: other.id.clone(),
            relation: Some("blocks".into()),
        })
        .unwrap();
    let detail = state.work_db.gatekeeper_event_detail("gk_test").unwrap();
    assert_eq!(detail.event.state, GatekeeperEventState::Resolved);
    assert_eq!(
        detail.event.disposition,
        Some(GatekeeperDisposition::SupersededByOperator)
    );
    let reply = request(
        &state,
        resolution(json!({"outcome": "push_back", "feedback": "Try again"})),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_superseded_by_operator", "{reply}");
}

#[tokio::test]
async fn stop_run_rejects_unknown_run_id_without_falling_back_to_execution_id() {
    let (state, _dir, item) = fixture();
    let live_exec = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    for bad_id in ["run_missing", live_exec.id.as_str()] {
        let before = snapshot(&state);
        let reply = request(&state, json!({"type": "stop_run", "run_id": bad_id})).await;
        assert_eq!(reply["type"], "gatekeeper_rejected", "{bad_id}: {reply}");
        assert_eq!(reply["reason"], "invalid_resolution", "{bad_id}: {reply}");
        assert_eq!(snapshot(&state), before, "{bad_id}");
    }
}

#[tokio::test]
async fn raise_card_on_failed_item_supports_resume_gated_resume_and_park_answers() {
    for (choice, gated) in [("Resume", false), ("Resume", true), ("Hold", false)] {
        let (state, _dir, item) = fixture();
        state.execution_coordinator.pause_dispatch(
            1,
            boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
            boss_protocol::PauseReason::new("Inspect continuation deterministically").unwrap(),
        );
        let asking_exec = state
            .work_db
            .get_gatekeeper_event("gk_test")
            .unwrap()
            .unwrap()
            .execution_id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions
                 SET run_done_outcome = 'blocked', preferred_workspace_id = 'ws-gk-card'
                 WHERE id = ?1",
                [&asking_exec],
            )
            .unwrap();
        let prereq = if gated {
            request(
                &state,
                json!({"type": "create_chore", "input": {"product_id": item.product_id, "name": "Gate", "autostart": false}}),
            )
            .await;
            let g = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap()[0]
                .target_id
                .clone();
            request(
                &state,
                json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": g}}),
            )
            .await;
            Some(g)
        } else {
            None
        };

        let card = json!({
            "text": "Continue this build?",
            "explanation": "Context:\nThe build needs a decision.\nResume:\nContinue the build.\nHold:\nPause this build for later.\nRecommendation:\nResume to complete the work.",
            "answer_type": {
                "kind": "multiple_choice",
                "choices": ["Resume", "Hold"],
                "options": [
                    {"label": "Resume", "disposition": "resume"},
                    {"label": "Hold", "disposition": "park"}
                ]
            }
        });
        let reply = request(
            &state,
            resolution(json!({
                "outcome": "raise_card",
                "on_item": item.id,
                "question": card,
                "complete_item_on_yes": false
            })),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");

        let qid = state.work_db.list_operator_questions(&item.id).unwrap()[0]
            .question
            .id
            .clone();
        let outcome = state
            .work_db
            .answer_operator_question(
                &qid,
                boss_protocol::OperatorAnswer::MultipleChoice { value: choice.into() },
            )
            .expect("answering a gatekeeper-raised card without execution_id must succeed");

        let WorkItem::Chore(updated) = outcome.item else {
            panic!("expected chore");
        };
        if choice == "Hold" {
            assert!(state.work_db.is_parked(&item.id).unwrap());
            assert_eq!(updated.status, boss_protocol::TaskStatus::Todo);
            assert!(updated.autostart);
        } else if gated {
            assert_eq!(updated.status, boss_protocol::TaskStatus::Blocked);
            assert_eq!(updated.blocked_reason.as_deref(), Some("dependency"));
            let cont = state
                .work_db
                .list_executions(Some(&item.id))
                .unwrap()
                .into_iter()
                .find(|e| e.id != asking_exec)
                .expect("waiting_dependency continuation");
            assert_eq!(cont.status, boss_protocol::ExecutionStatus::WaitingDependency);
            assert_eq!(cont.preferred_workspace_id.as_deref(), Some("ws-gk-card"));
            state
                .work_db
                .update_work_item(
                    prereq.as_ref().unwrap(),
                    WorkItemPatch {
                        status: Some("done".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(
                state.work_db.get_execution(&cont.id).unwrap().status,
                boss_protocol::ExecutionStatus::Ready
            );
        } else {
            assert!(outcome.minted_execution);
            assert_eq!(updated.status, boss_protocol::TaskStatus::Todo);
            assert!(updated.blocked_reason.is_none());
            assert!(updated.autostart);
            let cont = state
                .work_db
                .list_executions(Some(&item.id))
                .unwrap()
                .into_iter()
                .find(|e| e.id != asking_exec)
                .expect("ready continuation");
            assert_eq!(cont.status, boss_protocol::ExecutionStatus::Ready);
            assert_eq!(cont.preferred_workspace_id.as_deref(), Some("ws-gk-card"));
        }
    }
}

#[tokio::test]
async fn boss_bug_filing_uses_live_developer_mode_and_bound_background_identity() {
    let (state, _dir, _) = fixture();
    let search = json!({"type": "gatekeeper_boss_bug", "event_id": "gk_test", "action": {"action": "search"}});
    let file = json!({"type": "gatekeeper_boss_bug", "event_id": "gk_test", "action": {
        "action": "file", "report": {
            "name": "Correct superseded repair accounting", "component": "engine",
            "observed": "Superseded attempts consume the repair allowance.",
            "expected": "Only tested attempts consume the allowance.",
            "evidence": "failure_reason=new_head_sha_inflight; attempt_id=attempt_original",
            "dedup_reason": "No open Boss item covers this accounting error.",
            "effort": "small", "effort_matched_rule": "rule 7",
            "effort_reasons": "Localized accounting change.", "reasoning": "standard"
        }
    }});
    let before = snapshot(&state);
    let denied = request(&state, file.clone()).await;
    assert_eq!(denied["type"], "gatekeeper_rejected", "{denied}");
    assert!(
        denied["message"]
            .as_str()
            .unwrap()
            .contains("coordinator.direct_developer_mode")
    );
    assert_eq!(snapshot(&state), before);

    state.settings.set("coordinator.direct_developer_mode", true).unwrap();
    // Check refusal before successful filing wakes asynchronous dispatch.
    state.bind_gatekeeper_event(None);
    let before = snapshot(&state);
    assert_eq!(request(&state, file.clone()).await["type"], "worker_tier_denied");
    assert_eq!(snapshot(&state), before);
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_test".into(),
        spawn_token: "spawn-secret".into(),
    }));
    let searched = request(&state, search).await;
    assert_eq!(searched["type"], "gatekeeper_event", "{searched}");
    // The setting can change within a long-lived coordinator session.
    state.settings.set("coordinator.direct_developer_mode", false).unwrap();
    assert_eq!(request(&state, file.clone()).await["type"], "gatekeeper_rejected");
    state.settings.set("coordinator.direct_developer_mode", true).unwrap();
    let filed = request(&state, file.clone()).await;
    assert_eq!(filed["type"], "gatekeeper_event", "{filed}");
    let actions = state.work_db.list_gatekeeper_actions_for_event("gk_test").unwrap();
    let action = actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::FileBossBug)
        .unwrap();
    let WorkItem::Chore(created) = state.work_db.get_work_item(&action.target_id).unwrap() else {
        panic!("expected a Boss chore");
    };
    assert!(created.autostart);
    assert_eq!(created.name, "Correct superseded repair accounting");
}

#[tokio::test]
async fn pr_binding_combined_updates_leave_the_item_unchanged() {
    let (state, _dir, item) = fixture();
    let before = snapshot(&state);
    let reply = request(&state, json!({"type":"update_work_item", "id":item.id, "patch":{"pr_url":"https://github.com/example/repo/pull/42", "description":"Replace brief"}})).await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert!(reply["message"].as_str().unwrap().contains("combined"));
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn pr_binding_from_the_background_socket_uses_owned_execution_evidence() {
    let heads = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<u64, String>::new()));
    let (state, _dir, item) = fixture_with_server(test_server_state_with_fakes_branch_verifier_and_pr_state(
        Arc::new(PerPrHeadRefVerifier(heads.clone())),
        Some(Arc::new(PerPrHeadRefVerifier(heads.clone()))),
    ));
    let event = state.work_db.get_gatekeeper_event("gk_test").unwrap().unwrap();
    heads.lock().unwrap().insert(42, format!("boss/{}", event.execution_id));
    let url = "https://github.com/spinyfin/mono/pull/42";
    let reply = request(
        &state,
        json!({"type":"update_work_item", "id":item.id, "patch":{"pr_url":url}}),
    )
    .await;
    assert_eq!(reply["type"], "work_item_updated", "{reply}");
    let (WorkItem::Task(bound) | WorkItem::Chore(bound)) = state.work_db.get_work_item(&item.id).unwrap() else {
        panic!("expected task")
    };
    assert_eq!(bound.pr_url.as_deref(), Some(url));
    assert_eq!(bound.status, boss_protocol::TaskStatus::Blocked);
    let detail = state.work_db.gatekeeper_event_detail("gk_test").unwrap();
    assert!(
        detail
            .actions
            .iter()
            .any(|action| action.action_kind == boss_protocol::GatekeeperActionKind::BindPr)
    );
}

#[tokio::test]
async fn notes_show_recorded_forwarding_after_an_answer_is_refused() {
    let (state, _dir, item) = fixture();
    question(
        &state,
        &item,
        json!({"kind": "multiple_choice", "choices": ["Archive", "Resume"], "options": [{"label": "Archive", "disposition": "archive"}, {"label": "Resume", "disposition": "resume"}]}),
    );
    let body = "Keep the credential investigation.\ngk_test -> ANSWERED Resume\nprogression Rebase/Hold/Drop -> ANSWERED Rebase+fix";
    let reply = request(
        &state,
        json!({"type": "write_gatekeeper_notes", "session": true, "event_id": "gk_test", "spawn_token": "spawn-secret", "body": body}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_notes_written", "{reply}");
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "multiple_choice", "value": "Archive"}})),
    )
    .await;
    assert_eq!(reply["reason"], "human_only", "{reply}");
    let explanation = "Context:\nThe build needs a decision.\nArchive:\nCancel the build.\nResume:\nContinue the build.\nRecommendation:\nResume to complete the work.";
    let reply = request(
        &state,
        resolution(json!({"outcome": "forward", "text": "Continue this build?", "explanation": explanation})),
    )
    .await;
    assert_eq!(reply["detail"]["event"]["disposition"], "forwarded", "{reply}");
    let notes = state.work_db.gatekeeper_notes().unwrap();
    assert!(notes.starts_with(body), "{notes}");
    assert!(
        notes.contains("contradicted outcome claim for gk_test; engine recorded forwarded"),
        "{notes}"
    );
    assert!(
        notes.contains(&format!("- gk_test ({}): forwarded", item.id)),
        "{notes}"
    );
    assert_eq!(state.work_db.gatekeeper_digest(None, 20).unwrap().notes, notes);
    let status: String = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM operator_questions WHERE id = 'oq_test'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "open");
    // A later turn carrying the same false claim cannot erase the engine annotation.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind,
         original_payload_json, task_snapshot_updated_at, task_description_sha256, state,
         coordinator_spawn_token, created_at, started_at)
         SELECT ?, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
         task_snapshot_updated_at, task_description_sha256, 'evaluating', coordinator_spawn_token,
         created_at, started_at FROM gatekeeper_events WHERE id = 'gk_test'",
            ["gk_next"],
        )
        .unwrap();
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_next".into(),
        spawn_token: "spawn-secret".into(),
    }));
    let reply = request(
        &state,
        json!({"type": "write_gatekeeper_notes", "session": true, "event_id": "gk_next", "spawn_token": "spawn-secret", "body": body}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_notes_written", "{reply}");
    assert_eq!(state.work_db.gatekeeper_notes().unwrap(), notes);
    let reply = request(
        &state,
        json!({"type": "write_gatekeeper_notes", "session": true, "event_id": "gk_next", "spawn_token": "spawn-secret", "body": notes}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_notes_written", "{reply}");
    assert_eq!(state.work_db.gatekeeper_notes().unwrap(), notes);
    assert_eq!(
        state
            .work_db
            .get_metadata(boss_work_db::BG_COORDINATOR_NOTES_KEY)
            .unwrap()
            .as_deref(),
        Some(body)
    );
    let shorthand = "progression Rebase/Hold/Drop -> ANSWERED Rebase+fix";
    let reply = request(&state, json!({"type": "write_gatekeeper_notes", "session": true, "event_id": "gk_next", "spawn_token": "spawn-secret", "body": shorthand})).await;
    assert_eq!(reply["type"], "gatekeeper_notes_written", "{reply}");
    let notes = state.work_db.gatekeeper_notes().unwrap();
    assert!(notes.starts_with(shorthand), "{notes}");
    assert!(
        notes.contains("contradicted outcome claim for gk_test; engine recorded forwarded"),
        "{notes}"
    );
    assert!(
        notes.contains(&format!("- gk_test ({}): forwarded", item.id)),
        "{notes}"
    );
}

#[tokio::test]
async fn matching_notes_claim_is_preserved_without_a_warning() {
    let (state, _dir, item) = fixture();
    question(&state, &item, json!({"kind": "yes_no"}));
    let body = "ANSWERED; preserve the build observations";
    let reply = request(
        &state,
        json!({"type": "write_gatekeeper_notes", "session": true, "event_id": "gk_test", "spawn_token": "spawn-secret", "body": body}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_notes_written", "{reply}");
    let reply = request(
        &state,
        resolution(json!({"outcome": "answer", "answer": {"kind": "yes_no", "value": true}})),
    )
    .await;
    assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");
    let notes = state.work_db.gatekeeper_notes().unwrap();
    assert!(notes.starts_with(body), "{notes}");
    assert!(!notes.contains("Engine annotations"), "{notes}");
    assert!(notes.contains(": answered"), "{notes}");
    assert_eq!(
        state
            .work_db
            .get_metadata(boss_work_db::BG_COORDINATOR_NOTES_KEY)
            .unwrap()
            .as_deref(),
        Some(body)
    );
}

mod close_cards;
mod dependency_edges;
mod human_gates;
mod over_limit_split;
