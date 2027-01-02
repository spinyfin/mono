//! Exercises Bedrock adaptive concurrency step-up through the real OpenCode ACP
//! provisioning and launch path (`OpencodeBedrockDriver::provision_workspace`
//! -> `<opencode_home>/sessions` durable symlink -> `acp_worker_launch` ->
//! `AcpWorkerRegistry` -> `sweep_bedrock_throttle` -> `WorkDb` -> `bossctl`).

use boss_engine_driver::opencode::{OpencodeBedrockDriver, OpencodeProvisionOptions, OpencodeRuntimeState, home};
use boss_engine_driver::{AgentDriver, DriverRuntimeState};
use boss_engine_live_worker_state::LiveSpawnRouting;
use boss_protocol::DRIVER_SLUG_BEDROCK;
use boss_work_db::ExecutionLaunchRecord;

use super::*;

/// Production 2026-12-24 first two non-overlapping runs:
/// - 17:50-18:11: 100 responses (89 admitted, 11 HTTP 429)
/// - 18:19-18:31: 43 responses (40 admitted, 3 HTTP 429)
///
/// Together they cross 30 active minutes and >= 100 admitted requests at < 15%
/// HTTP 429 share (~10%), so the limit must step up from 1 to 2 during run 2.
const PROD_RUN_1: RecordedRun = RecordedRun {
    span: (at(17, 50), at(18, 11)),
    admitted: 89,
    throttled_before: &[5, 13, 21, 29, 37, 45, 53, 61, 69, 77, 85],
};
const PROD_RUN_2: RecordedRun = RecordedRun {
    span: (at(18, 19), at(18, 31)),
    admitted: 40,
    throttled_before: &[10, 22, 34],
};

struct ProvisionedOpencodeRun {
    execution_id: String,
    plugin_sidecar: PathBuf,
    state: OpencodeRuntimeState,
    options: OpencodeProvisionOptions,
    _host: FakeAcpHost,
}

impl Drop for ProvisionedOpencodeRun {
    fn drop(&mut self) {
        let _homes = boss_engine_driver::test_support::opencode_homes_override(&self.options.homes_root);
        let _ = home::teardown(&self.state);
        let _ = home::reclaim(&self.state.opencode_home);
    }
}

impl ProvisionedOpencodeRun {
    async fn start(
        replay: &mut Replay,
        driver: &OpencodeBedrockDriver,
        options: &OpencodeProvisionOptions,
        workspace: &Path,
    ) -> Self {
        Self::start_with_state_transform(replay, driver, options, workspace, |state| state).await
    }

    async fn start_with_state_transform(
        replay: &mut Replay,
        driver: &OpencodeBedrockDriver,
        options: &OpencodeProvisionOptions,
        workspace: &Path,
        transform: impl FnOnce(DriverRuntimeState) -> DriverRuntimeState,
    ) -> Self {
        replay.runs += 1;
        let server = &replay.server;
        let db = &server.work_db;
        let product = boss_engine_runtime::test_support::create_product(db);
        let chore = boss_engine_runtime::test_support::create_active_chore(db, &product, "opencode bedrock run");
        let execution_id =
            boss_engine_runtime::test_support::create_spawned_execution(db, &chore, i64::from(current_pid()));
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution_id)
                .driver(DRIVER_SLUG_BEDROCK)
                .model("global.amazon.ergo-1.0")
                .build(),
        )
        .unwrap();

        let runtime_state = driver
            .provision_workspace(workspace, "brief", &execution_id)
            .await
            .expect("OpenCode workspace provisioning should succeed")
            .expect("OpenCode provisioning records runtime state");
        let state = OpencodeRuntimeState::from_driver_runtime_state(&runtime_state).unwrap();
        let sessions_link = state.opencode_home.join("sessions");
        assert!(
            std::fs::symlink_metadata(&sessions_link)
                .expect("provisioned sessions link")
                .file_type()
                .is_symlink(),
            "production OpenCode provisioning links <home>/sessions to the durable transcript directory"
        );

        let stored_runtime_state = transform(runtime_state);
        db.set_driver_runtime_state(&execution_id, Some(&stored_runtime_state))
            .unwrap();

        let host_dir = tempfile::tempdir().expect("host scratch dir");
        let host = FakeAcpHost::start_at(
            host_dir,
            state.socket_path.clone(),
            state.journal_path.clone(),
            sessions_link.join("usage.jsonl"),
            "1.19.6",
            vec![ScriptedTurn::held("end_turn").ignoring_cancel()],
        )
        .await;

        let slot = replay.runs;
        server.worker_registry.register_run_slot(&execution_id, slot);
        server.live_worker_states.register_spawn_with_capabilities(
            slot,
            &execution_id,
            "global.amazon.ergo-1.0",
            current_pid(),
            None,
            true,
            LiveSpawnRouting::new_with_hosting(Some("main".to_owned()), "chore_implementation", true),
        );

        let execution = db.get_execution(&execution_id).unwrap();
        let mut launch = driver
            .acp_worker_launch(execution.driver_runtime_state.as_ref(), &execution_id, workspace)
            .expect("driver must produce an ACP launch descriptor");
        launch.peer_pid = Some(current_pid());
        server
            .start_acp_worker_session(&execution_id, launch, "brief".to_owned())
            .await
            .expect("OpenCode ACP session should start");
        host.wait_for_prompt_count(1).await;

        // `boss-bedrock-plugin.mjs` appends to `$OPENCODE_BOSS_HOME/throttle-events.jsonl`,
        // which is `<opencode_home>/sessions/throttle-events.jsonl` (through the symlink).
        let plugin_sidecar = sessions_link.join("throttle-events.jsonl");
        Self {
            execution_id,
            plugin_sidecar,
            state,
            options: options.clone(),
            _host: host,
        }
    }
}

async fn run_bossctl(socket: &Path, args: &[&str]) -> String {
    let socket_arg = socket.to_str().expect("utf-8 socket path");
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").expect("BOSSCTL_TEST_BINARY"))
            .arg("--socket-path")
            .arg(socket_arg)
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .expect("spawn bossctl")
    })
    .await
    .expect("bossctl timed out");
    assert!(
        output.status.success(),
        "bossctl {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 bossctl stdout")
}

fn spawn_frontend(server_state: Arc<ServerState>, socket: &Path) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(socket).expect("bind test frontend socket");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = server_state.clone();
            tokio::spawn(boss_engine_utils::heap_future::on_heap(move || {
                crate::app::handle_frontend_connection(stream, state, None)
            }));
        }
    })
}

fn test_opencode_driver(root: &Path) -> (OpencodeBedrockDriver, OpencodeProvisionOptions, PathBuf) {
    let workspace = root.join("workspace");
    let host_home = root.join("host-home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&host_home).unwrap();
    let token_file = root.join("bedrock-token");
    std::fs::write(&token_file, "TEST_BEDROCK_TOKEN\n").unwrap();
    let options = OpencodeProvisionOptions::builder()
        .homes_root(root.join("opencode-homes"))
        .transcripts_root(root.join("transcripts"))
        .host_home(host_home)
        .token_file(token_file)
        .build();
    let driver = OpencodeBedrockDriver::with_provision_options(options.clone());
    (driver, options, workspace)
}

async fn play_opencode_run(
    replay: &mut Replay,
    driver: &OpencodeBedrockDriver,
    options: &OpencodeProvisionOptions,
    workspace: &Path,
    socket: &Path,
    recorded: &RecordedRun,
    assert_mid_run_bossctl_progress: bool,
) {
    let (start, end) = recorded.span;
    replay.clock.set_to(start);
    let run = ProvisionedOpencodeRun::start(replay, driver, options, workspace).await;
    let mut pending = VecDeque::from(recorded.responses());
    let mut saw_mid_run_progress = false;

    for now in (start..=end).step_by(SWEEP_STEP_S as usize) {
        {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&run.plugin_sidecar)
                .unwrap();
            while let Some((ts_ms, status)) = pending.pop_front_if(|(ts_ms, _)| *ts_ms <= now * 1000) {
                let (streak, backoff_ms) = if status == 429 { (1, 2000) } else { (0, 0) };
                writeln!(
                    file,
                    r#"{{"ts_ms":{ts_ms},"call_id":"c","status":{status},"streak":{streak},"backoff_ms":{backoff_ms}}}"#
                )
                .unwrap();
            }
        }
        replay.sweep(now).await;

        if assert_mid_run_bossctl_progress && !saw_mid_run_progress && now >= start + 120 {
            let raw_json = run_bossctl(socket, &["dispatch", "bedrock-concurrency", "--json"]).await;
            let parsed: serde_json::Value = serde_json::from_str(raw_json.trim()).unwrap();
            assert_eq!(parsed["limit"], 1, "still probing at limit 1: {parsed}");
            assert_eq!(parsed["occupancy"], 1, "live worker counted in occupancy: {parsed}");
            let active_secs = parsed["probe_active_secs"].as_u64().unwrap();
            let admitted = parsed["probe_admitted_requests"].as_u64().unwrap();
            assert!(
                active_secs > 0 && admitted > 0,
                "bossctl --json must show non-zero progress while the OpenCode worker makes requests, got {parsed}"
            );
            let text = run_bossctl(socket, &["dispatch", "bedrock-concurrency"]).await;
            assert!(
                text.contains("Next increase, to 2:"),
                "plain bossctl dispatch bedrock-concurrency must render growing step-up progress, got:\n{text}"
            );
            saw_mid_run_progress = true;
        }
    }

    if assert_mid_run_bossctl_progress {
        assert!(saw_mid_run_progress, "expected mid-run bossctl progress check to run");
    }

    replay
        .server
        .work_db
        .complete_pane_parked_execution(&run.execution_id, "completed", None)
        .unwrap()
        .unwrap();
    assert!(replay.server.acp_workers.remove(&run.execution_id).is_some());
    replay.sweep(end + SWEEP_STEP_S).await;
}

#[tokio::test]
async fn opencode_acp_path_grows_bossctl_progress_and_steps_limit_up_to_two() {
    let logs = boss_engine_runtime::test_support::log_capture::install();
    let mut replay = Replay::new();
    let (driver, options, workspace) = test_opencode_driver(replay.dir.path());
    let socket = replay.dir.path().join("frontend.sock");
    let frontend = spawn_frontend(replay.server.clone(), &socket);
    let _grpc = crate::app::server::client_grpc::start_for_test(replay.server.clone(), &socket).await;

    play_opencode_run(&mut replay, &driver, &options, &workspace, &socket, &PROD_RUN_1, true).await;
    let between: serde_json::Value = serde_json::from_str(
        run_bossctl(&socket, &["dispatch", "bedrock-concurrency", "--json"])
            .await
            .trim(),
    )
    .unwrap();
    assert_eq!(between["limit"], 1, "21 active minutes is below 30m: {between}");
    assert_eq!(between["probe_admitted_requests"], 89, "{between}");
    assert_eq!(between["probe_throttled_attempts"], 11, "{between}");
    assert!(between["probe_active_secs"].as_u64().unwrap() >= 20 * 60, "{between}");

    play_opencode_run(&mut replay, &driver, &options, &workspace, &socket, &PROD_RUN_2, false).await;
    replay.assert_raised_between(at(18, 25), at(18, 32));

    let after: serde_json::Value = serde_json::from_str(
        run_bossctl(&socket, &["dispatch", "bedrock-concurrency", "--json"])
            .await
            .trim(),
    )
    .unwrap();
    assert_eq!(after["limit"], 2, "{after}");
    assert_eq!(after["max_workers"], 2, "{after}");

    let captured = String::from_utf8_lossy(&logs.lock()).into_owned();
    assert!(
        captured.lines().any(|line| {
            line.contains("INFO")
                && line.contains("Bedrock step-up window completed")
                && line.contains("raised the limit")
        }),
        "expected completed step-up window INFO log, got:\n{captured}"
    );

    frontend.abort();
}

#[tokio::test]
async fn readopted_opencode_run_with_prefix_symlink_usage_path_still_steps_up() {
    let mut replay = Replay::new();
    let (driver, options, workspace) = test_opencode_driver(replay.dir.path());
    let start = at(17, 50);
    let end = start + 31 * 60;
    let restart_at = start + 10 * 60;
    replay.clock.set_to(start);

    // Simulate an execution persisted by build 1.0.1627 whose stored runtime state
    // recorded `<opencode_home>/sessions/usage.jsonl` (the symlink alias).
    let run = ProvisionedOpencodeRun::start_with_state_transform(&mut replay, &driver, &options, &workspace, |raw| {
        let mut value = raw.as_value().clone();
        let home = PathBuf::from(value["opencode_home"].as_str().unwrap());
        value["usage_jsonl_path"] = serde_json::json!(home.join("sessions/usage.jsonl"));
        DriverRuntimeState::new(value)
    })
    .await;

    let single_window = RecordedRun {
        span: (start, end),
        admitted: 105,
        throttled_before: &[10, 25, 45, 70, 90],
    };
    let mut pending = VecDeque::from(single_window.responses());
    let write_until = |now: i64, pending: &mut VecDeque<(i64, u16)>| {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&run.plugin_sidecar)
            .unwrap();
        while let Some((ts_ms, status)) = pending.pop_front_if(|(ts_ms, _)| *ts_ms <= now * 1000) {
            let (streak, backoff_ms) = if status == 429 { (1, 2000) } else { (0, 0) };
            writeln!(
                file,
                r#"{{"ts_ms":{ts_ms},"call_id":"c","status":{status},"streak":{streak},"backoff_ms":{backoff_ms}}}"#
            )
            .unwrap();
        }
    };

    for now in (start..restart_at).step_by(SWEEP_STEP_S as usize) {
        write_until(now, &mut pending);
        replay.sweep(now).await;
    }

    // Restart the engine and re-adopt the surviving worker from its persisted DB row.
    replay.server = Replay::engine(&replay.dir);
    replay.clock.set_to(restart_at);
    let execution = replay.server.work_db.get_execution(&run.execution_id).unwrap();
    let launch = driver
        .acp_worker_launch(execution.driver_runtime_state.as_ref(), &run.execution_id, &workspace)
        .expect("re-adopted ACP launch");
    replay
        .server
        .readopt_acp_worker_session(&run.execution_id, launch, Some(current_pid()))
        .await
        .expect("takeover should succeed");

    for now in (restart_at..=end).step_by(SWEEP_STEP_S as usize) {
        write_until(now, &mut pending);
        replay.sweep(now).await;
    }
    assert_eq!(replay.limit(), 2);
}

#[tokio::test]
async fn zero_progress_while_opencode_worker_makes_requests_logs_once_per_run() {
    let logs = boss_engine_runtime::test_support::log_capture::install();
    let mut replay = Replay::new();
    replay
        .server
        .feature_flags
        .set(boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG, false)
        .unwrap();
    let (driver, options, workspace) = test_opencode_driver(replay.dir.path());
    let start = at(21, 30);
    replay.clock.set_to(start);
    let run = ProvisionedOpencodeRun::start(&mut replay, &driver, &options, &workspace).await;

    for offset_s in (0..=360).step_by(SWEEP_STEP_S as usize) {
        let now = start + offset_s;
        if offset_s % 30 == 0 {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&run.plugin_sidecar)
                .unwrap();
            writeln!(
                file,
                r#"{{"ts_ms":{},"call_id":"c","status":200,"streak":0,"backoff_ms":0}}"#,
                now * 1000
            )
            .unwrap();
        }
        replay.sweep(now).await;
    }

    let captured = String::from_utf8_lossy(&logs.lock()).into_owned();
    let matching: Vec<_> = captured
        .lines()
        .filter(|line| {
            line.contains(&run.execution_id)
                && line.contains("Bedrock worker recorded zero step-up progress after making requests")
        })
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "zero-progress warning must fire exactly once for the run, got: {matching:?}"
    );
    assert!(matching[0].contains("WARN"), "{matching:?}");
}
