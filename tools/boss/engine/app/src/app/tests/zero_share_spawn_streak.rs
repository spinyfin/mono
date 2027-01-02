use super::*;
use boss_engine_runtime::pre_start_streak::{PRE_START_FAILURE_STREAK_ISSUE_KIND, StreakKey};
use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product};
use boss_protocol::{
    ConditionKind, ConditionScope, CreateExecutionInput, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX,
    DriverTrafficLevel, DriverTrafficSplit, ExecutionKind, ExecutionStatus, FinishExecutionRunInput, FrontendEvent,
    TOPIC_DRIVER_TRAFFIC_SPLIT, TOPIC_ENGINE_HEALTH,
};

fn dispatch(state: &Arc<ServerState>, sink: Arc<SessionSink>, request_id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink)
        .session_id("caller")
        .request_id(request_id)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn next_event(sink: &SessionSink, request_id: Option<&str>) -> FrontendEvent {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(10), sink.next())
        .await
        .expect("timed out waiting for frontend event")
        .expect("session sink closed");
    assert_eq!(envelope.request_id.as_deref(), request_id);
    envelope.payload
}

async fn next_pushed_health(sink: &SessionSink) -> boss_protocol::EngineHealthReport {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let envelope = sink.next().await.expect("health sink closed");
            if envelope.request_id.is_none()
                && let FrontendEvent::EngineHealthResult { report } = envelope.payload
            {
                return report;
            }
        }
    })
    .await
    .expect("timed out waiting for pushed EngineHealthResult")
}

/// Record a durable failed pre-start execution + run in `WorkDb` (with real
/// `execution_driver_decisions`) and feed `PreStartStreakTracker`, matching
/// `ExecutionCoordinator::run_execution`.
fn record_real_pre_start_failure(
    state: &Arc<ServerState>,
    work_item_id: &str,
    kind: ExecutionKind,
    driver: &str,
    error_text: &str,
    at_epoch_s: i64,
    workspace_dir: &std::path::Path,
) -> String {
    let execution = state
        .work_db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(kind.clone())
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (_, run) = state
        .work_db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            workspace_dir.to_str().unwrap(),
        )
        .unwrap();
    state.execution_coordinator.pre_start_streaks().record_failure(
        StreakKey::for_execution(Some(driver), &kind),
        &execution.id,
        error_text,
        at_epoch_s,
    );
    state
        .work_db
        .finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .error_text(error_text)
                .launch_failed(true)
                .increment_pre_start_failure_count(true)
                .record_last_error(true)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .bounce_dispatch_failed_to_backlog_for_kind(work_item_id, "pane_spawn_failed", error_text, Some(kind))
        .unwrap();
    execution.id
}

fn spawn_isolated_frontend(
    listener: tokio::net::UnixListener,
    server_state: Arc<ServerState>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let server_state = server_state.clone();
            tokio::spawn(boss_engine_utils::heap_future::on_heap(move || {
                crate::app::handle_frontend_connection(stream, server_state, None)
            }));
        }
    })
}

/// Frontend socket plus the client API beside it (`<stem>.grpc.sock`), matching
/// a real isolated engine so `bossctl conditions` can use GetConditions.
async fn spawn_isolated_engine(
    socket: &std::path::Path,
    server_state: Arc<ServerState>,
) -> (tokio::task::JoinHandle<()>, boss_client_grpc::RunningServer) {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let frontend = spawn_isolated_frontend(listener, server_state.clone());
    let isolation = crate::app::isolation::IsolationPaths::derive(&socket.to_string_lossy());
    let client_api = crate::app::server::client_grpc::start(server_state, socket, &isolation)
        .await
        .expect("isolated client API");
    (frontend, client_api)
}

fn write_capture_fixture(name: &str, state: &Arc<ServerState>) {
    let Ok(output_dir) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") else {
        return;
    };
    let mut report = crate::app::handler_helpers::build_engine_health_report(state);
    // Keep only streak/pause issues in UI capture fixtures so hermetic test
    // environment notices (missing API key, sandboxed tmux/cube) do not add
    // unrelated warnings to the rendered component scene.
    report.anthropic_api_key_present = true;
    report.issues.retain(|issue| {
        !matches!(
            issue.kind.as_str(),
            "tmux_unavailable" | "cube_unresolved" | "missing_anthropic_api_key"
        )
    });
    let payload = serde_json::json!({
        "traffic": state.traffic_split_event(),
        "report": report,
    });
    std::fs::write(
        std::path::Path::new(&output_dir).join(format!("spawn-streak-{name}.json")),
        serde_json::to_vec_pretty(&payload).unwrap(),
    )
    .unwrap();
}

async fn run_isolated_bossctl(socket: &std::path::Path, args: &[&str]) -> std::process::Output {
    let sock = socket.to_str().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap())
            .arg("--socket-path")
            .arg(sock)
            .args(args)
            .env("BOSS_SOCKET_PATH", sock)
            .env_remove("BOSS_EVENTS_SOCKET")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap()
    })
    .await
    .expect("isolated bossctl invocation timed out")
}

#[tokio::test]
async fn switching_driver_traffic_to_off_withdraws_standard_banner_generically_and_persists_across_reconnect_and_restart()
 {
    for (target_driver, initial_split, off_split) in [
        (
            DRIVER_SLUG_BEDROCK,
            DriverTrafficSplit {
                claude: 50,
                bedrock: 50,
                ..DriverTrafficSplit::new(0, 0, 0, 0)
            },
            DriverTrafficSplit::new(0, 100, 0, 0),
        ),
        (
            DRIVER_SLUG_CODEX,
            DriverTrafficSplit::new(0, 50, 50, 0),
            DriverTrafficSplit::new(0, 100, 0, 0),
        ),
    ] {
        let (state, dir) = test_server_state();
        let db_path = dir.path().join("state.db");
        state.work_db.set_driver_traffic_split(initial_split).unwrap();
        let product = create_test_product(&state.work_db).id;
        let item_a = create_test_chore_manual(&state.work_db, &product, "Item A").id;
        let item_b = create_test_chore_manual(&state.work_db, &product, "Item B").id;

        let health_sub = make_session_sink();
        state
            .topic_broker
            .register_session("health-sub", health_sub.clone())
            .await;
        state
            .topic_broker
            .subscribe(
                "health-sub",
                &[TOPIC_ENGINE_HEALTH.to_owned(), TOPIC_DRIVER_TRAFFIC_SPLIT.to_owned()],
            )
            .await;

        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let first_exec = record_real_pre_start_failure(
            &state,
            &item_a,
            ExecutionKind::TaskImplementation,
            target_driver,
            "worker exited before handshake",
            now - 180,
            dir.path(),
        );
        let second_exec = record_real_pre_start_failure(
            &state,
            &item_b,
            ExecutionKind::ChoreImplementation,
            target_driver,
            "worker exited before handshake",
            now - 30,
            dir.path(),
        );

        // Verify banner + conditions are active before switching traffic Off.
        let before_report = crate::app::handler_helpers::build_engine_health_report(&state);
        assert!(
            before_report
                .issues
                .iter()
                .any(|i| i.kind == PRE_START_FAILURE_STREAK_ISSUE_KIND && i.title.contains(target_driver)),
            "{before_report:?}"
        );
        assert!(
            before_report.conditions.iter().any(|c| {
                c.kind == ConditionKind::DriverSpawnFailureStreak
                    && c.scope == ConditionScope::Driver(target_driver.to_owned())
                    && c.evidence.contains("standard: 2 consecutive pre-start failures")
            }),
            "{before_report:?}"
        );

        // Switch traffic share to Off via RPC; connected subscriber promptly receives withdrawal.
        let caller = make_session_sink();
        crate::app::engine_meta::handle_set_driver_traffic_split(
            dispatch(&state, caller.clone(), "off-split"),
            boss_protocol::rpc::SetDriverTrafficSplit { split: off_split },
        )
        .await;
        match next_event(&caller, Some("off-split")).await {
            FrontendEvent::DriverTrafficSplitResult { split, .. } => assert_eq!(split, off_split),
            other => panic!("unexpected response: {other:?}"),
        }

        let pushed = next_pushed_health(&health_sub).await;
        assert!(
            pushed
                .issues
                .iter()
                .all(|i| i.kind != PRE_START_FAILURE_STREAK_ISSUE_KIND),
            "connected client must promptly withdraw banner: {pushed:?}"
        );
        assert!(pushed.spawn_failure_streaks.is_empty(), "{pushed:?}");
        assert!(
            pushed
                .conditions
                .iter()
                .all(|c| c.kind != ConditionKind::DriverSpawnFailureStreak),
            "{pushed:?}"
        );

        // Simulated reconnect: fresh session calling GetConditions + GetEngineHealth sees cleared state.
        let reconnected = make_session_sink();
        crate::app::conditions::handle_get_conditions(
            dispatch(&state, reconnected.clone(), "reconnect-conds"),
            boss_protocol::rpc::GetConditions,
        )
        .await;
        match next_event(&reconnected, Some("reconnect-conds")).await {
            FrontendEvent::ConditionsResult { enabled, conditions } => {
                assert!(enabled);
                assert!(
                    conditions
                        .iter()
                        .all(|c| c.kind != ConditionKind::DriverSpawnFailureStreak),
                    "{conditions:?}"
                );
            }
            other => panic!("unexpected GetConditions reply: {other:?}"),
        }

        // Durable failure history remains completely intact (no synthetic success).
        for exec_id in [&first_exec, &second_exec] {
            let stored = state.work_db.get_execution(exec_id).unwrap();
            assert_eq!(stored.status, ExecutionStatus::Failed);
            assert_eq!(stored.pre_start_failure_count, 1);
            assert!(stored.launch_failed);
            assert_eq!(stored.last_error.as_deref(), Some("worker exited before handshake"));
        }

        // Simulated engine restart against the same state.db keeps traffic Off and banner absent.
        drop(state);
        let cfg = Arc::new(RuntimeConfig::from_parts(
            boss_engine_runtime::config::WorkConfig::builder()
                .cwd(dir.path().to_path_buf())
                .db_path(db_path)
                .build(),
            None,
        ));
        let restarted =
            ServerState::new_arc_with_app_pid_and_merge_probe(cfg, None, None, ServerStateOverrides::default())
                .unwrap();
        assert_eq!(restarted.work_db.get_driver_traffic_split().unwrap(), off_split);
        let restarted_report = crate::app::handler_helpers::build_engine_health_report(&restarted);
        assert!(
            restarted_report
                .issues
                .iter()
                .all(|i| i.kind != PRE_START_FAILURE_STREAK_ISSUE_KIND),
            "{restarted_report:?}"
        );
        assert!(
            crate::app::conditions::build_current_conditions(&restarted)
                .iter()
                .all(|c| c.kind != ConditionKind::DriverSpawnFailureStreak)
        );
    }
}

#[tokio::test]
async fn isolated_nonprod_socket_bossctl_level_off_withdraws_bedrock_condition_and_covers_reenable_recovery() {
    let (state, dir) = test_server_state();
    let socket = dir.path().join("isolated-nonprod.sock");
    let (server, _client_api) = spawn_isolated_engine(&socket, state.clone()).await;

    let out = run_isolated_bossctl(&socket, &["dispatch", "traffic-split", "--level", "claude=normal"]).await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = run_isolated_bossctl(&socket, &["dispatch", "traffic-split", "--level", "bedrock=a_little"]).await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let product = create_test_product(&state.work_db).id;
    let item_a = create_test_chore_manual(&state.work_db, &product, "Bedrock A").id;
    let item_b = create_test_chore_manual(&state.work_db, &product, "Bedrock B").id;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    record_real_pre_start_failure(
        &state,
        &item_a,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "opencode acp exited before initial session handshake",
        now - 240,
        dir.path(),
    );
    let latest = record_real_pre_start_failure(
        &state,
        &item_b,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "opencode acp exited before initial session handshake",
        now - 60,
        dir.path(),
    );

    // 1. Enabled failure: `bossctl conditions --json` reports driver_spawn_failure_streak for bedrock.
    write_capture_fixture("bedrock-active", &state);
    let conds_out = run_isolated_bossctl(&socket, &["conditions", "--json"]).await;
    assert!(
        conds_out.status.success(),
        "{}",
        String::from_utf8_lossy(&conds_out.stderr)
    );
    let conds_json: serde_json::Value = serde_json::from_slice(&conds_out.stdout).unwrap();
    assert_eq!(conds_json["conditions"].as_array().unwrap().len(), 1, "{conds_json}");
    assert_eq!(conds_json["conditions"][0]["kind"], "driver_spawn_failure_streak");
    assert_eq!(
        conds_json["conditions"][0]["scope"],
        serde_json::json!({"kind": "driver", "target": "bedrock"})
    );
    assert!(
        conds_json["conditions"][0]["evidence"]
            .as_str()
            .unwrap()
            .contains(&format!("standard: 2 consecutive pre-start failures (latest {latest})")),
        "{conds_json}"
    );

    // Prior behavior (kill switch off): setting `bedrock=off` leaves the banner and condition active.
    state
        .feature_flags
        .set(boss_feature_flags::ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG, false)
        .unwrap();
    let legacy_off_out = run_isolated_bossctl(&socket, &["dispatch", "traffic-split", "--level", "bedrock=off"]).await;
    assert!(
        legacy_off_out.status.success(),
        "{}",
        String::from_utf8_lossy(&legacy_off_out.stderr)
    );
    write_capture_fixture("before-bedrock-off", &state);
    let legacy_conds_out = run_isolated_bossctl(&socket, &["conditions", "--json"]).await;
    let legacy_conds_json: serde_json::Value = serde_json::from_slice(&legacy_conds_out.stdout).unwrap();
    assert_eq!(legacy_conds_json["conditions"].as_array().unwrap().len(), 1);

    // Restore default-on kill switch and `bedrock=a_little`, then exercise deliberate Off.
    let back_on_out =
        run_isolated_bossctl(&socket, &["dispatch", "traffic-split", "--level", "bedrock=a_little"]).await;
    assert!(back_on_out.status.success());
    state
        .feature_flags
        .unset(boss_feature_flags::ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG)
        .unwrap();

    // 2. Deliberate Off via CLI (`--level bedrock=off`) over nonproduction socket with BOSS_EVENTS_SOCKET unset.
    let off_out = run_isolated_bossctl(&socket, &["dispatch", "traffic-split", "--level", "bedrock=off"]).await;
    assert!(off_out.status.success(), "{}", String::from_utf8_lossy(&off_out.stderr));

    let after_off_out = run_isolated_bossctl(&socket, &["conditions", "--json"]).await;
    write_capture_fixture("after-bedrock-off", &state);
    assert!(after_off_out.status.success());
    let after_off_json: serde_json::Value = serde_json::from_slice(&after_off_out.stdout).unwrap();
    assert!(
        after_off_json["conditions"].as_array().unwrap().is_empty(),
        "condition must clear after setting bedrock=off: {after_off_json}"
    );

    // 3. Re-enable (`--level bedrock=a_little`): old streak must NOT resurrect on re-enable.
    let reenable_out =
        run_isolated_bossctl(&socket, &["dispatch", "traffic-split", "--level", "bedrock=a_little"]).await;
    assert!(
        reenable_out.status.success(),
        "{}",
        String::from_utf8_lossy(&reenable_out.stderr)
    );
    let reenabled_conds = run_isolated_bossctl(&socket, &["conditions", "--json"]).await;
    let reenabled_json: serde_json::Value = serde_json::from_slice(&reenabled_conds.stdout).unwrap();
    assert!(
        reenabled_json["conditions"].as_array().unwrap().is_empty(),
        "re-enabling traffic must not resurrect pre-off banner: {reenabled_json}"
    );

    // 4. Detection after re-enable: 1 failure stays below threshold; 2nd raises a fresh streak; success recovers!
    let post_1 = record_real_pre_start_failure(
        &state,
        &item_a,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "post-reenable failure 1",
        now + 10,
        dir.path(),
    );
    assert!(
        crate::app::conditions::build_current_conditions(&state).is_empty(),
        "single failure after re-enable must remain below threshold (exec {post_1})"
    );
    let post_2 = record_real_pre_start_failure(
        &state,
        &item_b,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "post-reenable failure 2",
        now + 20,
        dir.path(),
    );
    let reraised = crate::app::handler_helpers::build_engine_health_report(&state);
    assert_eq!(reraised.spawn_failure_streaks.len(), 1);
    assert_eq!(reraised.spawn_failure_streaks[0].consecutive_failures, 2);
    assert_eq!(reraised.spawn_failure_streaks[0].first_failure_epoch_s, now + 10);
    assert_eq!(reraised.spawn_failure_streaks[0].latest_execution_id, post_2);

    // Successful spawn clears the fresh streak cleanly.
    let bedrock_standard = StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation);
    assert!(
        state
            .execution_coordinator
            .pre_start_streaks()
            .record_success(&bedrock_standard)
            .is_some()
    );
    let recovered_out = run_isolated_bossctl(&socket, &["conditions", "--json"]).await;
    let recovered_json: serde_json::Value = serde_json::from_slice(&recovered_out.stdout).unwrap();
    assert!(recovered_json["conditions"].as_array().unwrap().is_empty());
    assert!(
        crate::app::handler_helpers::build_engine_health_report(&state)
            .issues
            .iter()
            .all(|i| i.kind != PRE_START_FAILURE_STREAK_ISSUE_KIND)
    );

    server.abort();
}

#[tokio::test]
async fn preserves_unrelated_alerts_and_independently_enabled_paths_on_traffic_off() {
    let (state, dir) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit {
            claude: 40,
            codex: 30,
            bedrock: 30,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })
        .unwrap();

    let product = create_test_product(&state.work_db).id;
    let unpinned_codex_item = create_test_chore_manual(&state.work_db, &product, "Codex unpinned").id;
    let pinned_bedrock_item = create_test_chore_manual(&state.work_db, &product, "Bedrock pinned").id;
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = ?2, autostart = 1 WHERE id = ?1",
            rusqlite::params![pinned_bedrock_item, DRIVER_SLUG_BEDROCK],
        )
        .unwrap();

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    // 1. Codex standard (traffic-allocated) + Codex review-guide (independently enabled on codex).
    for i in 0..2 {
        record_real_pre_start_failure(
            &state,
            &unpinned_codex_item,
            ExecutionKind::TaskImplementation,
            DRIVER_SLUG_CODEX,
            "codex standard spawn failed",
            now - 100 + i,
            dir.path(),
        );
        state.execution_coordinator.pre_start_streaks().record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_CODEX), &ExecutionKind::PrReviewGuide),
            &format!("exec_codex_guide_{i}"),
            "codex guide spawn failed",
            now - 90 + i,
        );
    }
    // 2. Bedrock standard via explicit task pin (`REASON_EXPLICIT`).
    for i in 0..2 {
        record_real_pre_start_failure(
            &state,
            &pinned_bedrock_item,
            ExecutionKind::TaskImplementation,
            DRIVER_SLUG_BEDROCK,
            "pinned bedrock spawn failed",
            now - 80 + i,
            dir.path(),
        );
    }
    // 3. Claude standard (remains funded) + global dispatch pause (unrelated alert).
    for i in 0..2 {
        state.execution_coordinator.pre_start_streaks().record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_CLAUDE), &ExecutionKind::TaskImplementation),
            &format!("exec_claude_std_{i}"),
            "claude standard spawn failed",
            now - 70 + i,
        );
    }
    state.execution_coordinator.pause_dispatch(
        now.max(1) as u64,
        boss_engine_dispatch::coordinator::DispatchPauseOrigin::Operator,
        boss_protocol::PauseReason::new("maintenance check").unwrap(),
    );

    // Switch BOTH codex and bedrock traffic shares to 0% (claude = 100%).
    let caller = make_session_sink();
    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch(&state, caller.clone(), "preserve-independent"),
        boss_protocol::rpc::SetDriverTrafficSplit {
            split: DriverTrafficSplit::new(0, 100, 0, 0),
        },
    )
    .await;
    let _ = next_event(&caller, Some("preserve-independent")).await;

    let report = crate::app::handler_helpers::build_engine_health_report(&state);
    let active_pairs: Vec<(&str, &str)> = report
        .spawn_failure_streaks
        .iter()
        .map(|s| (s.driver.as_str(), s.worker_kind.as_str()))
        .collect();
    // Codex standard withdrew; pinned Bedrock standard, Codex review-guide, and funded Claude standard remain!
    assert_eq!(
        active_pairs,
        vec![
            ("bedrock", "standard"),
            ("claude", "standard"),
            ("codex", "review-guide")
        ],
        "{report:?}"
    );
    assert!(
        report.issues.iter().any(|i| i.kind == "dispatch_paused"),
        "unrelated dispatch_paused alert must remain: {report:?}"
    );

    let codex_cond = report
        .conditions
        .iter()
        .find(|c| {
            c.kind == ConditionKind::DriverSpawnFailureStreak
                && c.scope == ConditionScope::Driver(DRIVER_SLUG_CODEX.to_owned())
        })
        .expect("codex review-guide condition must remain");
    assert!(codex_cond.evidence.contains("review-guide:"));
    assert!(!codex_cond.evidence.contains("standard:"));

    // Also capture a clean levels-configured independent-path fixture (`codex=off` with
    // `codex standard` withdrawn while `codex review-guide` remains active).
    let (guide_fixture_state, guide_fixture_dir) = test_server_state();
    guide_fixture_state
        .work_db
        .set_driver_traffic_level(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::Normal)
        .unwrap();
    guide_fixture_state
        .work_db
        .set_driver_traffic_level(DRIVER_SLUG_CODEX, DriverTrafficLevel::ALittle)
        .unwrap();
    let guide_product = create_test_product(&guide_fixture_state.work_db).id;
    let guide_item = create_test_chore_manual(&guide_fixture_state.work_db, &guide_product, "Codex item").id;
    for i in 0..2 {
        record_real_pre_start_failure(
            &guide_fixture_state,
            &guide_item,
            ExecutionKind::TaskImplementation,
            DRIVER_SLUG_CODEX,
            "codex standard spawn failed",
            now - 120 + i * 60,
            guide_fixture_dir.path(),
        );
        guide_fixture_state
            .execution_coordinator
            .pre_start_streaks()
            .record_failure(
                StreakKey::for_execution(Some(DRIVER_SLUG_CODEX), &ExecutionKind::PrReviewGuide),
                &format!("exec_guide_{}", i + 1),
                "codex hook-trust gate refused the spawn: hooks/list returned no hook entries",
                now - 180 + i * 60,
            );
    }
    let guide_caller = make_session_sink();
    crate::app::engine_meta::handle_set_driver_traffic_level(
        dispatch(&guide_fixture_state, guide_caller.clone(), "codex-off-guide"),
        boss_protocol::rpc::SetDriverTrafficLevel {
            driver: DRIVER_SLUG_CODEX.to_owned(),
            level: DriverTrafficLevel::Off,
        },
    )
    .await;
    let _ = next_event(&guide_caller, Some("codex-off-guide")).await;
    write_capture_fixture("after-codex-off-guide-preserved", &guide_fixture_state);

    // Route trial (`bedrock_opencode_trial_5pct`) also preserves unpinned Bedrock standard when switched Off.
    let (trial_state, trial_dir) = test_server_state();
    trial_state
        .feature_flags
        .set(boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, true)
        .unwrap();
    trial_state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit {
            claude: 80,
            bedrock: 20,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })
        .unwrap();
    let trial_product = create_test_product(&trial_state.work_db).id;
    let trial_item = create_test_chore_manual(&trial_state.work_db, &trial_product, "Trial item").id;
    for i in 0..2 {
        record_real_pre_start_failure(
            &trial_state,
            &trial_item,
            ExecutionKind::TaskImplementation,
            DRIVER_SLUG_BEDROCK,
            "trial bedrock failure",
            now - 50 + i,
            trial_dir.path(),
        );
    }
    let trial_caller = make_session_sink();
    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch(&trial_state, trial_caller.clone(), "trial-off"),
        boss_protocol::rpc::SetDriverTrafficSplit {
            split: DriverTrafficSplit::new(0, 100, 0, 0),
        },
    )
    .await;
    let _ = next_event(&trial_caller, Some("trial-off")).await;
    assert_eq!(
        crate::app::handler_helpers::build_engine_health_report(&trial_state)
            .spawn_failure_streaks
            .len(),
        1,
        "active route trial keeps bedrock standard dispatch enabled even at 0% traffic share"
    );

    // Product default_driver pin also preserves standard streak when traffic share is switched Off.
    let (prod_pin_state, _) = test_server_state();
    prod_pin_state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit {
            claude: 80,
            bedrock: 20,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })
        .unwrap();
    let pinned_product = create_test_product(&prod_pin_state.work_db);
    prod_pin_state
        .work_db
        .set_product_default_driver(&pinned_product.id, Some(DRIVER_SLUG_BEDROCK))
        .unwrap();
    for i in 0..2 {
        prod_pin_state.execution_coordinator.pre_start_streaks().record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation),
            &format!("exec_prod_pin_{i}"),
            "product-pinned failure",
            now - 40 + i,
        );
    }
    let prod_caller = make_session_sink();
    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch(&prod_pin_state, prod_caller.clone(), "prod-pin-off"),
        boss_protocol::rpc::SetDriverTrafficSplit {
            split: DriverTrafficSplit::new(0, 100, 0, 0),
        },
    )
    .await;
    let _ = next_event(&prod_caller, Some("prod-pin-off")).await;
    assert_eq!(
        crate::app::handler_helpers::build_engine_health_report(&prod_pin_state)
            .spawn_failure_streaks
            .len(),
        1,
        "active product default_driver keeps standard path enabled at 0% traffic share"
    );
}

#[tokio::test]
async fn temporary_unavailability_preview_and_rejected_edits_do_not_withdraw_banner_and_kill_switch_restores_prior_behavior()
 {
    let (state, dir) = test_server_state();
    let split = DriverTrafficSplit {
        claude: 50,
        bedrock: 50,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    state.work_db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&state.work_db).id;
    let item = create_test_chore_manual(&state.work_db, &product, "Bedrock item").id;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    for i in 0..2 {
        record_real_pre_start_failure(
            &state,
            &item,
            ExecutionKind::TaskImplementation,
            DRIVER_SLUG_BEDROCK,
            "opencode startup failure",
            now - 120 + i,
            dir.path(),
        );
    }

    // 1. Temporary unavailability (quota exhaustion drops effective share to 0% while configured stays 50%).
    let signal = boss_engine_driver::ProviderLimitSignal {
        kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
        provider_message: "429: quota exhausted".into(),
        reset_epoch_s: Some(now + 3600),
        retry_after_secs: None,
    };
    state
        .work_db
        .record_driver_exhaustion(DRIVER_SLUG_BEDROCK, "exec_quota", &signal, now)
        .unwrap();
    state.publish_driver_availability_if_changed().await;
    let avail = state.work_db.driver_availability().unwrap();
    assert_eq!(avail.configured.bedrock, 50);
    assert_eq!(avail.effective.unwrap().bedrock, 0);
    assert_eq!(
        crate::app::handler_helpers::build_engine_health_report(&state)
            .spawn_failure_streaks
            .len(),
        1,
        "temporary quota unavailability must NOT withdraw the startup failure banner"
    );

    // 2. Hover preview (`PreviewDriverTrafficLevel { level: Off }`) must NOT withdraw the banner.
    let caller = make_session_sink();
    crate::app::engine_meta::handle_preview_driver_traffic_level(
        dispatch(&state, caller.clone(), "preview-off"),
        boss_protocol::rpc::PreviewDriverTrafficLevel {
            driver: DRIVER_SLUG_BEDROCK.to_owned(),
            level: DriverTrafficLevel::Off,
        },
    )
    .await;
    let _ = next_event(&caller, Some("preview-off")).await;
    assert_eq!(
        crate::app::handler_helpers::build_engine_health_report(&state)
            .spawn_failure_streaks
            .len(),
        1,
        "hover preview of Off must not withdraw the banner"
    );

    // 3. Invalid / rejected split (all drivers 0%) must NOT withdraw the banner.
    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch(&state, caller.clone(), "bad-split"),
        boss_protocol::rpc::SetDriverTrafficSplit {
            split: DriverTrafficSplit::new(0, 0, 0, 0),
        },
    )
    .await;
    match next_event(&caller, Some("bad-split")).await {
        FrontendEvent::WorkError { .. } => {}
        other => panic!("expected WorkError for invalid split, got {other:?}"),
    }
    assert_eq!(
        crate::app::handler_helpers::build_engine_health_report(&state)
            .spawn_failure_streaks
            .len(),
        1
    );

    // 4. Runtime kill switch OFF restores prior behavior (explicit Off retains the banner & condition).
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch(&state, caller.clone(), "kill-switch-off"),
        boss_protocol::rpc::SetFeatureFlag {
            name: boss_feature_flags::ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG.to_owned(),
            enabled: false,
            source: None,
        },
    )
    .await;
    let _ = next_event(&caller, Some("kill-switch-off")).await;

    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch(&state, caller.clone(), "off-with-kill-switch-disabled"),
        boss_protocol::rpc::SetDriverTrafficSplit {
            split: DriverTrafficSplit::new(0, 100, 0, 0),
        },
    )
    .await;
    let _ = next_event(&caller, Some("off-with-kill-switch-disabled")).await;

    let legacy_report = crate::app::handler_helpers::build_engine_health_report(&state);
    assert_eq!(
        legacy_report.spawn_failure_streaks.len(),
        1,
        "disabling the runtime kill switch must restore prior behavior"
    );
    assert!(
        legacy_report
            .conditions
            .iter()
            .any(|c| c.kind == ConditionKind::DriverSpawnFailureStreak)
    );

    // 5. Re-enabling the runtime kill switch reconciles the 0%-share driver and broadcasts withdrawal!
    let health_sub = make_session_sink();
    state
        .topic_broker
        .register_session("health-sub", health_sub.clone())
        .await;
    state
        .topic_broker
        .subscribe("health-sub", &[TOPIC_ENGINE_HEALTH.to_owned()])
        .await;

    crate::app::engine_meta::handle_unset_feature_flag(
        dispatch(&state, caller.clone(), "kill-switch-default-on"),
        boss_protocol::rpc::UnsetFeatureFlag {
            name: boss_feature_flags::ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG.to_owned(),
            source: None,
        },
    )
    .await;
    let _ = next_event(&caller, Some("kill-switch-default-on")).await;

    let reconciled = next_pushed_health(&health_sub).await;
    assert!(reconciled.spawn_failure_streaks.is_empty(), "{reconciled:?}");
    assert!(
        reconciled
            .conditions
            .iter()
            .all(|c| c.kind != ConditionKind::DriverSpawnFailureStreak),
        "{reconciled:?}"
    );
}

#[tokio::test]
async fn clearing_pin_or_finishing_pinned_task_withdraws_banner_on_off_preserving_history() {
    let (state, dir) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit {
            claude: 50,
            bedrock: 50,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        })
        .unwrap();
    let product = create_test_product(&state.work_db).id;
    let pinned_item = create_test_chore_manual(&state.work_db, &product, "Pinned bedrock item").id;
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = ?2, autostart = 1 WHERE id = ?1",
            rusqlite::params![pinned_item, DRIVER_SLUG_BEDROCK],
        )
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let exec_1 = record_real_pre_start_failure(
        &state,
        &pinned_item,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "pinned failure 1",
        now - 20,
        dir.path(),
    );
    let exec_2 = record_real_pre_start_failure(
        &state,
        &pinned_item,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "pinned failure 2",
        now - 10,
        dir.path(),
    );

    // Finish the task / clear the pin so no live explicit path remains.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = NULL, status = 'done' WHERE id = ?1",
            [&pinned_item],
        )
        .unwrap();

    let caller = make_session_sink();
    crate::app::engine_meta::handle_set_driver_traffic_split(
        dispatch(&state, caller.clone(), "off-after-pin-cleared"),
        boss_protocol::rpc::SetDriverTrafficSplit {
            split: DriverTrafficSplit::new(0, 100, 0, 0),
        },
    )
    .await;
    let _ = next_event(&caller, Some("off-after-pin-cleared")).await;

    let report = crate::app::handler_helpers::build_engine_health_report(&state);
    assert!(
        report.spawn_failure_streaks.is_empty(),
        "historical REASON_EXPLICIT must not block withdrawal after pin is cleared: {report:?}"
    );
    for exec_id in [&exec_1, &exec_2] {
        let stored = state.work_db.get_execution(exec_id).unwrap();
        assert_eq!(stored.status, ExecutionStatus::Failed);
        assert_eq!(stored.pre_start_failure_count, 1);
    }
}

#[tokio::test]
async fn in_flight_failure_after_off_is_reconciled_and_concurrent_reenable_is_not_withdrawn() {
    let (state, dir) = test_server_state();
    // 1. Start with bedrock already Off and verify the broadcaster reconciles an in-flight failure.
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    let product = create_test_product(&state.work_db).id;
    let item = create_test_chore_manual(&state.work_db, &product, "In-flight item").id;
    let health_sub = make_session_sink();
    state
        .topic_broker
        .register_session("health-sub", health_sub.clone())
        .await;
    state
        .topic_broker
        .subscribe("health-sub", &[TOPIC_ENGINE_HEALTH.to_owned()])
        .await;
    let broadcaster = state.spawn_spawn_streak_health_broadcaster();
    // Wait for initial startup broadcast.
    let _ = next_pushed_health(&health_sub).await;

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    record_real_pre_start_failure(
        &state,
        &item,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "in-flight failure 1",
        now - 10,
        dir.path(),
    );
    record_real_pre_start_failure(
        &state,
        &item,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "in-flight failure 2",
        now - 5,
        dir.path(),
    );

    let pushed = next_pushed_health(&health_sub).await;
    assert!(
        pushed.spawn_failure_streaks.is_empty(),
        "broadcaster must reconcile in-flight failure arriving while driver traffic is Off: {pushed:?}"
    );
    broadcaster.abort();

    // 2. If persisted split is no longer 0% (concurrent re-enable), withdrawal must NOT clear the streak.
    let funded_split = DriverTrafficSplit {
        claude: 50,
        bedrock: 50,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    };
    state.work_db.set_driver_traffic_split(funded_split).unwrap();
    record_real_pre_start_failure(
        &state,
        &item,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "funded failure 1",
        now + 10,
        dir.path(),
    );
    record_real_pre_start_failure(
        &state,
        &item,
        ExecutionKind::TaskImplementation,
        DRIVER_SLUG_BEDROCK,
        "funded failure 2",
        now + 20,
        dir.path(),
    );
    // A driver with a non-zero persisted share (bedrock=50) keeps its streak.
    let withdrew = state.withdraw_disabled_traffic_pre_start_streaks();
    assert!(
        !withdrew,
        "must not withdraw when persisted split re-enabled the driver"
    );
    assert_eq!(state.execution_coordinator.pre_start_streaks().active_alerts().len(), 1);
}

#[path = "zero_share_spawn_streak_lifecycle.rs"]
mod lifecycle;
