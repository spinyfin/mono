//! The publisher exposes the engine's existing experiment decision so a
//! crate that only sees the publisher trait (the merge poller) can ask whether
//! a family is treated. It must agree with the store's own resolution.

use super::*;
use boss_feature_flags::{
    ExperimentLane, TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG,
    test_support::{self, experiment},
};

const LOCAL_EXPERIMENT: &str = "local_publisher";
const LOCAL_SPLIT: &str = "local_publisher_ab_split";

fn publisher_for(state: &Arc<ServerState>) -> BrokerExecutionPublisher {
    BrokerExecutionPublisher::builder()
        .work_db(state.work_db.clone())
        .event_bus(state.event_bus.clone())
        .topic_broker(state.topic_broker.clone())
        .work_revision(state.work_revision.clone())
        .metrics(state.metrics.clone())
        .build()
}

fn store_decision(state: &Arc<ServerState>, key: &str, family: &str) -> bool {
    state
        .feature_flags
        .resolve_experiment_arms(|k| boss_work_db::experiment_bucket(family, k))
        .is_treated(key)
}

/// A family id whose bucket for `key` is below (`treated`) or at/above the
/// 50% split threshold.
fn family_in_arm(key: &str, treated: bool) -> String {
    (0..1000)
        .map(|n| format!("task_family_{n}"))
        .find(|family| (boss_work_db::experiment_bucket(family, key) < 50) == treated)
        .expect("some family lands in each arm")
}

#[test]
fn an_unwired_publisher_and_the_noop_publisher_report_control() {
    let (state, _dir) = test_server_state();
    let publisher = publisher_for(&state);
    assert!(!publisher.experiment_treated(LOCAL_EXPERIMENT, "task_a"));
    assert!(!boss_engine_dispatch::coordinator::NoopExecutionPublisher.experiment_treated("anything", "task_a"));
}

#[test]
fn a_wired_publisher_defaults_off_and_matches_the_store_for_treated_control_and_master_off() {
    let (state, _dir) = test_server_state_with_flag_registries(
        test_support::splitting_experiment_flags(LOCAL_EXPERIMENT, LOCAL_SPLIT),
        vec![experiment(LOCAL_EXPERIMENT, None)],
    );
    let publisher = publisher_for(&state);
    publisher.set_feature_flags(state.feature_flags.clone());
    let key = LOCAL_EXPERIMENT;
    let treated = family_in_arm(key, true);
    let control = family_in_arm(key, false);

    // Shipped inert.
    assert!(!publisher.experiment_treated(key, &treated));

    state.feature_flags.set(key, true).unwrap();
    assert!(publisher.experiment_treated(key, &treated));
    assert!(!publisher.experiment_treated(key, &control));
    for family in [&treated, &control] {
        assert_eq!(
            publisher.experiment_treated(key, family),
            store_decision(&state, key, family)
        );
    }

    // With the split off every family is treated.
    state.feature_flags.set(LOCAL_SPLIT, false).unwrap();
    assert!(publisher.experiment_treated(key, &control));

    // The master switch stops it for everyone.
    state.feature_flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
    assert!(!publisher.experiment_treated(key, &treated));
    assert!(!publisher.experiment_treated(key, &control));
    assert_eq!(
        publisher.experiment_treated(key, &treated),
        store_decision(&state, key, &treated)
    );
}

#[test]
fn a_family_whose_lane_is_held_by_another_experiment_is_not_treated() {
    const HOLDER: &str = "local_holder";
    const HELD: &str = "local_held";
    let mut flags = test_support::splitting_experiment_flags(HOLDER, "local_holder_ab_split");
    flags.extend([
        test_support::experiment_switch(HELD),
        test_support::experiment_split("local_held_ab_split"),
    ]);
    let (state, _dir) = test_server_state_with_flag_registries(
        flags,
        vec![
            experiment(HOLDER, Some(ExperimentLane::WorkerPrompt)),
            experiment(HELD, Some(ExperimentLane::WorkerPrompt)),
        ],
    );
    let publisher = publisher_for(&state);
    publisher.set_feature_flags(state.feature_flags.clone());
    state.feature_flags.set(HOLDER, true).unwrap();
    state.feature_flags.set(HELD, true).unwrap();
    let held = HELD;
    for n in 0..50 {
        let family = format!("task_family_{n}");
        assert!(!publisher.experiment_treated(held, &family), "{family}");
        assert_eq!(
            publisher.experiment_treated(held, &family),
            store_decision(&state, held, &family)
        );
    }
    // The holder itself still runs for families in its treatment bucket.
    let holder_treated = family_in_arm(HOLDER, true);
    assert!(publisher.experiment_treated(HOLDER, &holder_treated));
}

async fn rpc_round_trip(
    server_state: Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    request: &serde_json::Value,
) -> serde_json::Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (engine_side, client_side) = tokio::net::UnixStream::pair().unwrap();
    let conn = tokio::spawn(handle_frontend_connection(engine_side, server_state, peer_pid));
    let (read_half, mut write_half) = client_side.into_split();
    let mut reader = BufReader::new(read_half);

    let mut hello = String::new();
    reader.read_line(&mut hello).await.unwrap();

    write_half.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();

    let mut response = String::new();
    reader.read_line(&mut response).await.unwrap();

    drop(write_half);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), conn).await;
    serde_json::from_str(&response).expect("response must be JSON")
}

#[tokio::test]
async fn execution_rpcs_live_states_and_launch_prompt_handler_serve_recorded_experiments() {
    use boss_work_db::{ExecutionLaunchRecord, LaunchEvidenceInput, TreatmentApplication, TreatmentApplications};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let task = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Experiments RPC");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/o/r/pull/42' WHERE id = ?1",
            [&task.id],
        )
        .unwrap();
    let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, &task.id);
    let arms_json = r#"{"terse_worker_output_instructions":"treatment"}"#;
    db.record_execution_launch(
        &ExecutionLaunchRecord::builder()
            .execution_id(&execution.id)
            .driver("claude")
            .model("claude-opus-4-7")
            .experiment_arms(arms_json)
            .build(),
    )
    .unwrap();
    let mut applications = TreatmentApplications::new();
    applications.insert(
        TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.into(),
        TreatmentApplication::applied(Some("instructions")),
    );
    // Historical payloads must remain readable after retirement, including
    // completed launches whose recorded application was true.
    let directive = "**Do not narrate between tool calls.**";
    let payloads = [boss_protocol::LaunchInstructionPayload {
        channel: "--append-system-prompt".into(),
        payload: directive.into(),
    }];
    let directives = [boss_protocol::LaunchExperimentDirective {
        experiment: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.into(),
        version: Some("v2".into()),
        directive: directive.into(),
        channel: "--append-system-prompt".into(),
    }];
    let launch_id = db
        .record_launch_evidence(
            &LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver("claude")
                .model("claude-opus-4-7")
                .prompt("recorded launch prompt body")
                .arms(arms_json)
                .applications(&applications)
                .transport("local")
                .instruction_payload(directive)
                .instruction_payloads(&payloads)
                .experiment_directives(&directives)
                .build(),
        )
        .unwrap();

    let assert_populated_experiments = |experiments: &serde_json::Value, context: &str| {
        assert_eq!(
            experiments["arms"][TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT], "treatment",
            "{context}: {experiments}"
        );
        assert_eq!(experiments["launch"]["launch_id"], launch_id, "{context}");
        assert_eq!(
            experiments["launch"]["applications"][TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT]["applied"], true,
            "{context}"
        );
        assert_eq!(experiments["family"]["root_id"], task.id, "{context}");
        assert_eq!(experiments["family"]["report_eligible"], true, "{context}");
        assert_eq!(
            experiments["family"]["experiments"][TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT]["status"], "enrolled",
            "{context}"
        );
        assert_eq!(
            experiments["family"]["experiments"][TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT]["counted_arm"],
            "treatment",
            "{context}"
        );
        assert_eq!(experiments["family"]["unlisted_status"], "not_enrolled", "{context}");
    };

    // 1. GetExecution
    let get_resp = rpc_round_trip(
        state.clone(),
        None,
        &serde_json::json!({
            "request_id": "get-exec",
            "payload": { "type": "get_execution", "id": execution.id }
        }),
    )
    .await;
    assert_eq!(get_resp["payload"]["type"], "execution_result", "{get_resp}");
    assert_populated_experiments(&get_resp["payload"]["execution"]["experiments"], "GetExecution");

    // 2. ListExecutions (scoped and unscoped)
    for (label, work_item_id) in [("scoped", Some(task.id.as_str())), ("unscoped", None)] {
        let list_resp = rpc_round_trip(
            state.clone(),
            None,
            &serde_json::json!({
                "request_id": format!("list-{label}"),
                "payload": {
                    "type": "list_executions",
                    "work_item_id": work_item_id,
                    "include_revision_chain": false
                }
            }),
        )
        .await;
        assert_eq!(list_resp["payload"]["type"], "executions_list", "{label}: {list_resp}");
        let executions = list_resp["payload"]["executions"].as_array().unwrap();
        assert_eq!(executions.len(), 1, "{label}");
        assert_populated_experiments(&executions[0]["experiments"], &format!("ListExecutions({label})"));
    }

    // 3. ListWorkerLiveStates RPC and live push: register one bound slot whose
    // `run_id` differs from `execution_id`, and one unbound/adopted slot whose
    // `execution_id` is `None` and `run_id` is the execution id.
    state.live_worker_states.register_spawn(
        1,
        "run_distinct_from_exec".to_owned(),
        "claude-opus-4-7",
        0,
        Some(boss_protocol::WorkItemBinding {
            work_item_id: task.id.clone(),
            work_item_name: "Experiments RPC".to_owned(),
            execution_id: execution.id.clone(),
        }),
    );
    state
        .live_worker_states
        .register_spawn(2, execution.id.clone(), "claude-opus-4-7", 0, None);

    let live_resp = rpc_round_trip(
        state.clone(),
        None,
        &serde_json::json!({
            "request_id": "live-states",
            "payload": { "type": "list_worker_live_states" }
        }),
    )
    .await;
    assert_eq!(live_resp["payload"]["type"], "worker_live_states_list", "{live_resp}");
    let live_states = live_resp["payload"]["states"].as_array().unwrap();
    assert_eq!(live_states.len(), 2);
    for slot_state in live_states {
        assert_populated_experiments(&slot_state["experiments"], "ListWorkerLiveStates");
    }

    // Subscribe to `TOPIC_WORKER_LIVE_STATES` and verify the live broadcast push
    // carries the same populated experiments on both slots.
    let (engine_side, client_side) = tokio::net::UnixStream::pair().unwrap();
    let conn = tokio::spawn(handle_frontend_connection(engine_side, state.clone(), None));
    let (read_half, mut write_half) = client_side.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap(); // Hello
    let subscribe = serde_json::json!({
        "request_id": "sub-live",
        "payload": { "type": "subscribe", "topics": [TOPIC_WORKER_LIVE_STATES] }
    });
    write_half.write_all(format!("{subscribe}\n").as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let subscribed: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(subscribed["payload"]["type"], "subscribed");

    state.broadcast_live_worker_states().await;
    line.clear();
    tokio::time::timeout(std::time::Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("live push deadline")
        .unwrap();
    let pushed: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(pushed["request_id"].is_null());
    assert_eq!(pushed["payload"]["type"], "worker_live_states_list", "{pushed}");
    let pushed_states = pushed["payload"]["states"].as_array().unwrap();
    assert_eq!(pushed_states.len(), 2);
    for slot_state in pushed_states {
        assert_populated_experiments(&slot_state["experiments"], "live push");
    }
    drop(write_half);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), conn).await;

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    // 4. Completed historical launches keep their exact payload and attribution.

    let prompt_resp = rpc_round_trip(
        state.clone(),
        None,
        &serde_json::json!({
            "request_id": "prompt-ok",
            "payload": {
                "type": "get_execution_launch_prompt",
                "execution_id": execution.id,
                "launch_id": null
            }
        }),
    )
    .await;
    assert_eq!(
        prompt_resp["payload"]["type"], "execution_launch_prompt",
        "{prompt_resp}"
    );
    assert_eq!(prompt_resp["payload"]["state"], "recorded");
    assert_eq!(prompt_resp["payload"]["prompt"], "recorded launch prompt body");
    assert_eq!(prompt_resp["payload"]["launch"]["launch_id"], launch_id);
    assert_eq!(
        prompt_resp["payload"]["launch"]["applications"][TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT]["applied"],
        true
    );

    assert_eq!(prompt_resp["payload"]["launch"]["instruction_payload"], directive);
    assert_eq!(
        prompt_resp["payload"]["launch"]["instruction_payloads"],
        serde_json::to_value(&payloads).unwrap()
    );
    assert_eq!(
        prompt_resp["payload"]["launch"]["experiment_directives"],
        serde_json::to_value(&directives).unwrap()
    );
    let missing_resp = rpc_round_trip(
        state.clone(),
        None,
        &serde_json::json!({
            "request_id": "prompt-missing",
            "payload": {
                "type": "get_execution_launch_prompt",
                "execution_id": "exec_unknown",
                "launch_id": null
            }
        }),
    )
    .await;
    assert_eq!(missing_resp["payload"]["type"], "work_error", "{missing_resp}");

    // 5. Worker-tier connection is denied GetExecutionLaunchPrompt and receives
    // sanitized experiments on GetExecution.
    let self_pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(self_pid, execution.id.clone());
    state.feature_flags.set("worker_rpc_tier", true).unwrap();

    let denied_prompt = rpc_round_trip(
        state.clone(),
        Some(self_pid),
        &serde_json::json!({
            "request_id": "worker-prompt",
            "payload": {
                "type": "get_execution_launch_prompt",
                "execution_id": execution.id,
                "launch_id": null
            }
        }),
    )
    .await;
    assert_eq!(
        denied_prompt["payload"]["type"], "worker_tier_denied",
        "{denied_prompt}"
    );
    assert_eq!(denied_prompt["payload"]["denial"]["verb"], "GetExecutionLaunchPrompt");
    assert_eq!(denied_prompt["payload"]["denial"]["reason"], "runtime_isolation");

    let worker_get = rpc_round_trip(
        state.clone(),
        Some(self_pid),
        &serde_json::json!({
            "request_id": "worker-get",
            "payload": { "type": "get_execution", "id": execution.id }
        }),
    )
    .await;
    assert_eq!(worker_get["payload"]["type"], "execution_result", "{worker_get}");
    assert!(worker_get["payload"]["execution"]["experiments"]["arms"].is_null());
    assert!(worker_get["payload"]["execution"]["experiments"]["launch"].is_null());
    assert!(worker_get["payload"]["execution"]["experiments"]["family"].is_null());
}

#[tokio::test]
async fn get_and_list_executions_degrade_gracefully_when_experiments_read_fails() {
    let (state, _dir) = test_server_state();
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let task = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Degraded experiments");
    let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, &task.id);

    // Force `work_db.execution_experiments` to return `Err` while `get_execution`
    // and `list_executions` still succeed.
    db.connect()
        .unwrap()
        .execute_batch("DROP TABLE worker_launch_evidence;")
        .unwrap();

    let get_resp = rpc_round_trip(
        state.clone(),
        None,
        &serde_json::json!({
            "request_id": "get-degraded",
            "payload": { "type": "get_execution", "id": execution.id }
        }),
    )
    .await;
    assert_eq!(get_resp["payload"]["type"], "execution_result", "{get_resp}");
    assert_eq!(get_resp["payload"]["execution"]["id"], execution.id);
    assert!(get_resp["payload"]["execution"]["experiments"]["arms"].is_null());

    let list_resp = rpc_round_trip(
        state.clone(),
        None,
        &serde_json::json!({
            "request_id": "list-degraded",
            "payload": {
                "type": "list_executions",
                "work_item_id": task.id,
                "include_revision_chain": false
            }
        }),
    )
    .await;
    assert_eq!(list_resp["payload"]["type"], "executions_list", "{list_resp}");
    let executions = list_resp["payload"]["executions"].as_array().unwrap();
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0]["id"], execution.id);
    assert!(executions[0]["experiments"]["arms"].is_null());
}
