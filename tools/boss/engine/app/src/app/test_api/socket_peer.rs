//! Socket peer fixtures shared by confinement and proposal suites.
use super::super::ServerState;
use super::proposal_prelude::*;
use serde_json::{Value, json};

/// Send from a real child, using the same kernel peer lookup as the listener.
pub(in crate::app) async fn child_requests(state: Arc<ServerState>, requests: &[Value]) -> Vec<Value> {
    child_requests_with_identity(state, requests, true).await
}

pub(in crate::app) async fn child_requests_with_identity(
    state: Arc<ServerState>,
    requests: &[Value],
    identity: bool,
) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("peer.sock");
    let input = dir.path().join("requests.jsonl");
    let lines: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(i, payload)| {
            // Reject malformed fixtures before they can masquerade as a denial.
            serde_json::from_value::<FrontendRequest>(payload.clone()).unwrap();
            json!({"request_id": format!("req-{i}"), "payload": payload,
            "actor": "human", "peer_class": "background_coordinator"})
            .to_string()
        })
        .collect();
    std::fs::write(&input, lines.join("\n")).unwrap();
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let child = tokio::process::Command::new(std::env::var("SOCKET_PEER_TEST_BINARY").unwrap())
        .arg(&socket)
        .arg(&input)
        .env("BOSS_RUN_ID", "forged")
        .env("BOSS_STATUS_ACTOR", "human")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let child_pid = child.id().unwrap() as libc::pid_t;
    let (stream, _) = listener.accept().await.unwrap();
    let verified_pid = peer_pid(&stream).unwrap();
    assert_eq!(verified_pid, child_pid);
    let connection = tokio::spawn(super::super::frontend_connection::handle_frontend_connection(
        stream,
        state,
        identity.then_some(verified_pid),
    ));
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    connection.await.unwrap().unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Compare all durable rows, including audit, questions, dependency and config
/// tables, rather than merely checking the principal task after a refusal.
pub(in crate::app) fn snapshot(state: &ServerState) -> Vec<String> {
    let conn = state.work_db.connect().unwrap();
    let mut names = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = names
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut result = Vec::new();
    for table in tables {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\"")))
            .unwrap();
        let columns = statement.column_count();
        let rows = statement
            .query_map([], |row| {
                Ok((0..columns)
                    .map(|index| format!("{:?}", row.get_ref(index).unwrap()))
                    .collect::<Vec<_>>())
            })
            .unwrap();
        for row in rows {
            result.push(format!("{table}: {:?}", row.unwrap()));
        }
    }
    result.sort();
    result
}

pub fn forbidden(product: &str, project: &str, item: &str) -> Vec<Value> {
    let chore = json!({"product_id": product, "name": "Injected", "priority": "critical"});
    let task = json!({"product_id": product, "project_id": project, "name": "Injected", "priority": "critical"});
    vec![
        json!({"type": "merge_when_ready", "work_item_id": item}),
        json!({"type": "set_feature_flag", "name": "background_coordinator", "enabled": true, "source": "human"}),
        json!({"type": "unset_feature_flag", "name": "background_coordinator"}),
        json!({"type": "set_driver_traffic_split", "split": {"claude": 0, "codex": 100, "grok": 0, "agy": 0}}),
        json!({"type": "set_codex_sol_percentage", "percentage": 100}),
        json!({"type": "set_dispatch_paused", "paused": false}),
        json!({"type": "request_execution", "work_item_id": item, "force": true, "audit_actor": "human"}),
        json!({"type": "request_execution", "work_item_id": item, "bypass_dispatch_pause": true}),
        json!({"type": "request_execution", "work_item_id": item}),
        json!({"type": "shutdown", "token": "forged"}),
        json!({"type": "unpopulate_project", "project_id": project, "run_id": "planner"}),
        json!({"type": "create_project", "input": {"product_id": product, "name": "Injected"}}),
        json!({"type": "create_chore", "input": chore}),
        json!({"type": "create_chore", "product_id": product, "name": "Ordinary", "autostart": true, "force_duplicate": true}),
        json!({"type": "create_investigation", "input": chore}),
        json!({"type": "create_revision", "input": {"parent_task_id": item, "description": "Injected", "priority": "critical"}}),
        json!({"type": "resolve_critical_priority_request", "id": "critical-request", "confirm": true}),
        json!({"type": "create_task", "input": task}),
        json!({"type": "create_many_chores", "input": {"items": [chore]}}),
        json!({"type": "create_many_tasks", "input": {"items": [task]}}),
        json!({"type": "update_work_item", "id": item, "patch": {"priority": "critical", "status_actor": "human"}}),
        json!({"type": "update_work_item", "id": item, "patch": {"description": "Injected"}}),
        json!({"type": "register_app_session"}),
        json!({"type": "recreate_coordinator", "expected_spawn_token": "forged", "force_without_handoff": true}),
        json!({"type": "coordinator_chat", "op": "fetch", "after_seq": 0}),
        json!({"type": "set_coordinator_handoff", "body": "Injected", "authorization": "forged"}),
        json!({"type": "get_coordinator_handoff", "redeliver": true}),
        json!({"type": "answer_operator_question", "id": "oq_human", "answer": {"kind": "yes_no", "value": true}}),
        json!({"type": "answer_operator_question", "id": "oq_bypass", "answer": {"kind": "yes_no", "value": true}}),
        json!({"type": "answer_operator_question", "id": "oq_disposition", "answer": {"kind": "multiple_choice", "value": "Archive"}}),
    ].into_iter().map(|mut request| {
        if let Some(Value::Object(input)) = request.as_object_mut().unwrap().remove("input") {
            request.as_object_mut().unwrap().extend(input);
        }
        request
    }).collect()
}
