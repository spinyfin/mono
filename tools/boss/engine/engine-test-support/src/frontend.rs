//! Shared socket confinement and coordinator database fixtures.
use boss_protocol::FrontendRequest;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

pub async fn child_requests<F, Fut>(requests: &[Value], identity: bool, handle: F) -> Vec<Value>
where
    F: FnOnce(tokio::net::UnixStream, Option<i32>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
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
    let child_pid = child.id().unwrap() as i32;
    let (stream, _) = listener.accept().await.unwrap();
    let verified_pid = boss_engine_runtime::events_socket::peer_pid(&stream).unwrap();
    assert_eq!(verified_pid, child_pid);
    let connection = tokio::spawn(handle(stream, identity.then_some(verified_pid)));
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    connection.await.unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Compare all durable rows, including audit, questions, dependency and config
/// tables, rather than merely checking the principal task after a refusal.
///
/// Shadow routing writes from a background thread, so pending writes are
/// settled first: without that, a row queued by fixture setup can land between
/// two snapshots and read as a write made by the request under test.
pub fn snapshot(db: &boss_work_db::WorkDb) -> Vec<String> {
    db.flush_route_shadow();
    let conn = db.connect().unwrap();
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
        json!({"type": "coordinator_threads", "op": "list"}),
        json!({"type": "coordinator_threads", "op": "show", "selector": "thr_1"}),
        json!({"type": "coordinator_threads", "op": "close", "thread_id": "thr_1"}),
        json!({"type": "set_coordinator_handoff", "body": "Injected", "authorization": "forged"}),
        json!({"type": "get_coordinator_handoff", "redeliver": true}),
        json!({"type": "answer_operator_question", "id": "oq_human", "answer": {"kind": "yes_no", "value": true}}),
        json!({"type": "answer_operator_question", "id": "oq_bypass", "answer": {"kind": "yes_no", "value": true}}),
        json!({"type": "answer_operator_question", "id": "oq_disposition", "answer": {"kind": "multiple_choice", "value": "Archive"}}),
        // Converted non-gatekeeper mutating requests whose background access is
        // now declared via `background = false` on define_rpcs!.
        json!({"type": "accept_candidate", "id": "cand_1"}),
        json!({"type": "comments_create", "input": {
            "artifact_id": "art_1",
            "anchor": {"exact": "text"},
            "artifact_kind": "doc",
            "author": "human",
            "body": "Injected",
            "doc_version": "v1"
        }}),
        json!({"type": "run_automation", "automation_id": "auto_1", "force": true}),
        json!({"type": "create_decision", "input": {
            "product_id": product,
            "body": "Injected",
            "created_by": "human",
            "kind": "decided",
            "title": "Injected"
        }}),
        json!({"type": "trunk_set_token", "token": "forged"}),
        json!({"type": "git_hub_auth_disconnect"}),
        json!({"type": "sync_product_external_tracker", "product_id": product}),
        json!({"type": "trigger_pr_review", "pr_number": 1}),
        json!({"type": "clear_predecessor", "work_item_id": item}),
    ].into_iter().map(|mut request| {
        if let Some(Value::Object(input)) = request.as_object_mut().unwrap().remove("input") {
            request.as_object_mut().unwrap().extend(input);
        }
        request
    }).collect()
}

pub fn seed_thread(db: &boss_work_db::WorkDb) -> boss_protocol::CoordinatorThreadSummary {
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Thread product")
                .build(),
        )
        .unwrap();
    db.save_coordinator_thread(
        &boss_protocol::CoordinatorThreadSummary::builder()
            .id("thr_test")
            .primary_product_id(product.id)
            .title("Cache rollout")
            .title_source("manual")
            .creation_trigger(boss_protocol::CoordinatorThreadCreationTrigger::Manual)
            .created_at(1)
            .updated_at(1)
            .last_activity_at(1)
            .build(),
    )
    .unwrap()
}

pub async fn thread_socket_request(
    reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    id: &str,
    payload: serde_json::Value,
) -> (serde_json::Value, Vec<serde_json::Value>) {
    let request = serde_json::json!({"request_id": id, "payload": payload});
    writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut pushes = Vec::new();
        loop {
            let frame: serde_json::Value = serde_json::from_str(&reader.next_line().await.unwrap().unwrap()).unwrap();
            if frame["request_id"] == id {
                return (frame["payload"].clone(), pushes);
            }
            pushes.push(frame["payload"].clone());
        }
    })
    .await
    .unwrap_or_else(|error| panic!("thread RPC {id} response: {error}"))
}

pub fn handoff_config() -> (
    std::sync::Arc<boss_engine_runtime::config::RuntimeConfig>,
    tempfile::TempDir,
) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = std::sync::Arc::new(boss_engine_runtime::config::RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    (cfg, temp)
}

pub fn seed_handoff(db: &boss_work_db::WorkDb) {
    db.record_coordinator_tmux_spawn_intent("boss-coordinator", "test-token", "opus", None)
        .unwrap();
}
