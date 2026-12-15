//! Real CLI, kernel peer attribution and production engine RPC/DB/finalization.
//! Only external GitHub, workspace and pane collaborators are deterministic.
use super::*;
use boss_engine_runtime::worker_setup::{WorkerSetupInput, write_workspace_files};

const URL: &str = "https://github.com/spinyfin/mono/pull/42";

struct SocketServer(tokio::task::JoinHandle<()>);

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn listen(state: Arc<ServerState>, path: &std::path::Path) -> SocketServer {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    SocketServer(tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let peer = peer_pid(&stream).unwrap();
            let state = state.clone();
            tokio::spawn(async move {
                handle_frontend_connection(stream, state, Some(peer)).await.unwrap();
            });
        }
    }))
}

async fn cli(socket: &std::path::Path, execution: &str, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(std::fs::canonicalize(std::env::var("BOSS_PROTOCOL_TEST_BINARY").unwrap()).unwrap())
        .env_clear()
        .env("HOME", std::env::var_os("HOME").unwrap())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("BOSS_RUN_ID", execution)
        .args(["--json", "--no-engine-autostart", "--no-retry", "--socket-path"])
        .arg(socket)
        .arg("propose")
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .unwrap()
}

fn accepted(output: &std::process::Output) -> Value {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["proposal"]["state"], "applied", "{value}");
    value
}

fn fixture(slug: &str) -> (WorkerFixture, Arc<SettableHeadRefVerifier>) {
    let verifier = Arc::new(SettableHeadRefVerifier::default());
    let fx = WorkerFixture::with_state(test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        branch_verifier: Some(verifier.clone()),
        merge_probe: Some(Arc::new(boss_engine_completion::tests::FixedStateProbe(
            boss_observation_contracts::PrLifecycleState::Open(boss_observation_contracts::OpenPrStatus::clean()),
        ))),
        pr_detector: Some(Arc::new(FixedPrDetector(boss_engine_completion::PrStatus::None))),
        pr_state_checker: Some(Arc::new(
            boss_work_db::FakePrStateChecker::always(boss_work_db::PrOpenState::Open)
                .with_base(boss_work_db::PrBaseVerdict::DefaultBranch),
        )),
        workspace_diff_verifier: Some(Arc::new(EmptyProposalWorkspace)),
        ..Default::default()
    }));
    let db = &fx.server_state.work_db;
    db.start_execution_run(
        &fx.execution_id,
        "worker",
        "repo",
        "lease",
        "workspace",
        fx._dir.path().to_str().unwrap(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver = ?2 WHERE id = ?1",
            rusqlite::params![fx.work_item_id, slug],
        )
        .unwrap();
    prepare_workspace_teardown(&fx.server_state, &fx.execution_id);
    verifier.set_head_ref(&format!("boss/{}", fx.execution_id));
    (fx, verifier)
}

async fn await_terminal(state: &ServerState, execution: &str) -> boss_protocol::ExecutionStatus {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let status = state.work_db.get_execution(execution).unwrap().status;
        if status.is_terminal() {
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "declaration never finalized {execution}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn make_revision(fx: &mut WorkerFixture) {
    let db = &fx.server_state.work_db;
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
        [&fx.execution_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
        rusqlite::params![fx.work_item_id, URL],
    )
    .unwrap();
    drop(conn);
    let revision = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&fx.work_item_id)
                .description("Apply the reviewed correction")
                .autostart(false)
                .build(),
            &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        )
        .unwrap();
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .pr_url(URL)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &execution.id,
        "worker",
        "repo",
        "lease",
        "workspace",
        fx._dir.path().to_str().unwrap(),
    )
    .unwrap();
    db.set_execution_pr_head_before(&execution.id, "before").unwrap();
    fx.execution_id = execution.id;
    fx.work_item_id = revision.id;
    fx.server_state
        .worker_registry
        .register(fx.peer_pid, fx.execution_id.clone());
    prepare_workspace_teardown(&fx.server_state, &fx.execution_id);
}

/// Seed Kiro's pre-render integrity inputs without launching a provider CLI.
/// The real writer still attests the resulting rules against this manifest.
fn prepare_kiro_rules(workspace: &std::path::Path, run: &str) {
    use boss_engine_driver::kiro::{environment, home, integrity, profile};
    let kiro = home::kiro_home_for_run(run).unwrap();
    let control = home::control_dir_for_run(run).unwrap();
    let hook = control.join(integrity::HOOK_SCRIPT_FILENAME);
    let model = boss_engine_driver::kiro::KIRO_SONNET_MODEL;
    for (path, text) in [
        (
            kiro.join("agents/boss-worker.json"),
            profile::render_agent_profile_json(&hook, model).unwrap(),
        ),
        (
            kiro.join("settings/cli.json"),
            r#"{"app.disableAutoupdates":true}"#.to_owned(),
        ),
        (hook, "# Unexecuted hook fixture\n".to_owned()),
        (
            control.join("kiro-exec.py"),
            "# Unexecuted launcher fixture\n".to_owned(),
        ),
        (
            control.join(integrity::INTEGRITY_CHECK_SCRIPT_FILENAME),
            integrity::render_integrity_check_script(),
        ),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        boss_engine_driver::initial_prompt::write_private(&path, text.as_bytes()).unwrap();
    }
    integrity::write_integrity_artifacts(
        &integrity::KiroIntegrityArtifactsInput::builder()
            .run_id(run)
            .worker_kind(boss_engine_driver::WorkerKind::Standard)
            .workspace_path(workspace)
            .kiro_home(&kiro)
            .process_home(&home::process_home_for_run(run).unwrap())
            .control_dir(&control)
            .dump_dir(&control.join("dump"))
            .tmp_dir(&control.join("tmp"))
            .binary_identity(&environment::KiroBinaryIdentity {
                executable_path: control.join("unexecuted-kiro"),
                cli_version: environment::ADMITTED_KIRO_CLI_VERSION.to_owned(),
                sha256: "unexecuted".to_owned(),
                size_bytes: 0,
            })
            .handshake_token("fixture")
            .expected_model(model)
            .build(),
    )
    .unwrap();
}

/// The registry supplies actual preambles and rules, not a hand-maintained driver list.
/// Each driver's CLI report must leave a live worker; only done can authorize completion.
#[tokio::test]
async fn registered_drivers_submit_primary_revision_no_change_and_blocked_over_a_private_socket() {
    let registry = boss_engine_driver::DriverRegistry::default();
    for slug in registry.slugs() {
        for flow in ["primary", "revision", "no-changes-needed", "blocked"] {
            let outcome = if matches!(flow, "primary" | "revision") {
                "delivered"
            } else {
                flow
            };
            let (mut fx, _verifier) = fixture(slug);
            if flow == "revision" {
                make_revision(&mut fx);
            }
            let state = &fx.server_state;
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET driver = ?2 WHERE id = ?1",
                    rusqlite::params![fx.work_item_id, slug],
                )
                .unwrap();
            assert_eq!(
                state
                    .work_db
                    .get_execution_driver_slug(&fx.execution_id)
                    .unwrap()
                    .as_deref(),
                Some(slug)
            );
            // Stale persisted overrides must not disable either half of the new protocol.
            state.feature_flags.set("worker_proposals", false).unwrap();
            state.feature_flags.set("pr_created_proposals_seam", false).unwrap();
            state.feature_flags.set("run_done_proposals_seam", false).unwrap();
            let driver = registry.require(slug).unwrap();
            for slim in [false, true] {
                // Kiro rules are immutable after attestation, so each brief is a fresh preparation.
                let rules_run = format!("{}-{slim}", fx.execution_id);
                if slug == "kiro" {
                    prepare_kiro_rules(fx._dir.path(), &rules_run);
                }
                let input = WorkerSetupInput::builder()
                    .run_id(&rules_run)
                    .lease_id("lease")
                    .workspace_path(fx._dir.path().to_path_buf())
                    .events_socket_path(fx._dir.path().join("events.sock"))
                    .boss_event_path(fx._dir.path().join("boss-event"))
                    .execution_kind(if flow == "revision" {
                        "revision_implementation"
                    } else {
                        "chore_implementation"
                    })
                    .worker_terminal_protocol(if state.feature_flags.worker_terminal_policy().normal_instructions {
                        boss_execution_runner::worker_setup::WorkerTerminalProtocol::Normal
                    } else {
                        boss_execution_runner::worker_setup::WorkerTerminalProtocol::Legacy
                    })
                    .slim_worker_brief(slim)
                    .build();
                let written = write_workspace_files(&input, driver.as_ref()).unwrap();
                let rules = std::fs::read_to_string(written.claude_md_path).unwrap();
                assert!(
                    rules.contains("propose pr-created --url <PR URL>"),
                    "{slug} slim={slim}"
                );
                assert!(rules.contains("propose done --outcome delivered"));
                assert!(!rules.contains("$BOSS_PR_URL_OUTPUT"));
                if slug == "codex" {
                    assert!(rules.contains("write_stdin") && rules.contains("exit_code"));
                }
            }
            let socket = fx._dir.path().join("engine.sock");
            let _server = listen(state.clone(), &socket);
            if outcome == "delivered" {
                let bad = cli(&socket, &fx.execution_id, &["pr-created", "--url", "not-a-pr"]).await;
                assert!(!bad.status.success());
                assert!(String::from_utf8_lossy(&bad.stderr).contains("url"));
                assert!(state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live());
                let first = accepted(&cli(&socket, &fx.execution_id, &["pr-created", "--url", URL]).await);
                let replay = accepted(&cli(&socket, &fx.execution_id, &["pr-created", "--url", URL]).await);
                assert_eq!(first["proposal"]["id"], replay["proposal"]["id"]);
                assert!(state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live());
                assert_eq!(
                    state.work_db.execution_run_done_outcome(&fx.execution_id).unwrap(),
                    None
                );
            }
            accepted(
                &cli(
                    &socket,
                    &fx.execution_id,
                    &["done", "--outcome", outcome, "--summary", "Verified protocol behavior"],
                )
                .await,
            );
            // No-change consumes the driver's command-evidence boundary, as in production.
            if outcome == "no-changes-needed" {
                state.completion_handler.on_stop(&fx.execution_id).await;
            }
            let status = await_terminal(state, &fx.execution_id).await;
            assert_eq!(
                status,
                if outcome == "blocked" {
                    boss_protocol::ExecutionStatus::Failed
                } else {
                    boss_protocol::ExecutionStatus::Completed
                },
                "{slug} {flow}: {:?}",
                state.work_db.get_execution(&fx.execution_id).unwrap()
            );
            if outcome != "delivered" {
                assert!(
                    state
                        .work_db
                        .list_worker_proposals_for_execution(&fx.execution_id, ProposalKind::PrCreated)
                        .unwrap()
                        .is_empty()
                );
            }
            println!("terminal protocol accepted: driver={slug} flow={flow} status={status:?}");
        }
    }
}

#[tokio::test]
async fn mixed_flags_keep_rejections_actionable_and_restore_legacy_terminal_behavior() {
    for normal in [false, true] {
        for master in [false, true] {
            for pr in [false, true] {
                for done in [false, true] {
                    let (fx, _) = fixture("codex");
                    let state = &fx.server_state;
                    state.feature_flags.set("worker_terminal_protocol", normal).unwrap();
                    state.feature_flags.set("worker_proposals", master).unwrap();
                    state.feature_flags.set("pr_created_proposals_seam", pr).unwrap();
                    state.feature_flags.set("run_done_proposals_seam", done).unwrap();
                    let socket = fx._dir.path().join("engine.sock");
                    let _server = listen(state.clone(), &socket);
                    accepted(&cli(&socket, &fx.execution_id, &["pr-created", "--url", URL]).await);
                    let conflict = cli(
                        &socket,
                        &fx.execution_id,
                        &["pr-created", "--url", "https://github.com/spinyfin/mono/pull/43"],
                    )
                    .await;
                    // PR-created prints the durable application verdict; receipt alone
                    // (or the process exit code) is never proof of acceptance.
                    let conflict: Value = serde_json::from_slice(&conflict.stdout).unwrap();
                    assert_eq!(
                        conflict["proposal"]["state"],
                        if normal || (master && pr) {
                            "rejected"
                        } else {
                            "applied"
                        }
                    );
                    if normal || (master && pr) {
                        assert!(
                            conflict["proposal"]["decision_reason"]
                                .as_str()
                                .is_some_and(|s| !s.is_empty())
                        );
                    }
                    assert!(state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live());
                    assert_eq!(
                        state.work_db.execution_run_done_outcome(&fx.execution_id).unwrap(),
                        None
                    );
                    accepted(
                        &cli(
                            &socket,
                            &fx.execution_id,
                            &[
                                "done",
                                "--outcome",
                                "blocked",
                                "--summary",
                                "PR conflict needs correction",
                            ],
                        )
                        .await,
                    );
                    if normal || (master && done) {
                        assert_eq!(
                            await_terminal(state, &fx.execution_id).await,
                            boss_protocol::ExecutionStatus::Failed
                        );
                    } else {
                        state.completion_handler.sweep_pending_finalizes(i64::MAX).await;
                        assert!(state.work_db.get_execution(&fx.execution_id).unwrap().status.is_live());
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn rollback_keeps_done_durable_and_restored_policy_applies_it_once() {
    let (fx, _) = fixture("codex");
    let WorkerFixture {
        server_state: state,
        _dir: dir,
        execution_id,
        work_item_id: _,
        peer_pid,
    } = fx;
    state.feature_flags.set("worker_terminal_protocol", false).unwrap();
    state.feature_flags.set("worker_proposals", false).unwrap();
    state.feature_flags.set("run_done_proposals_seam", false).unwrap();
    let socket = dir.path().join("engine.sock");
    let server = listen(state.clone(), &socket);
    let args = [
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Missing external credential",
    ];
    let first = accepted(&cli(&socket, &execution_id, &args).await);
    assert!(state.work_db.get_execution(&execution_id).unwrap().status.is_live());
    state.feature_flags.set("worker_terminal_protocol", true).unwrap();
    let path = state.work_db.path().to_path_buf();
    drop(server);
    drop(state);
    std::fs::remove_file(&socket).unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(path.clone())
            .tmux_socket_path(dir.path().join("tmux.sock"))
            .build(),
        None,
    ));
    let state = ServerState::new_arc_with_credentials(
        cfg,
        None,
        None,
        ServerStateOverrides {
            work_db: Some(WorkDb::open_existing(path).unwrap()),
            cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
            execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
            ..Default::default()
        },
        test_credentials(),
    )
    .unwrap();
    assert!(!state.feature_flags.is_enabled("worker_proposals"));
    assert!(!state.feature_flags.is_enabled("run_done_proposals_seam"));
    assert!(state.feature_flags.worker_terminal_policy().run_done);
    state.worker_registry.register(peer_pid, execution_id.clone());
    // Recovery metadata is durable; only live pane ownership is reconstructed.
    register_working_worker(&state, &execution_id, 1);
    super::super::tmux_stub::install_teardown(&state, &execution_id, 4_194_303);
    let _server = listen(state.clone(), &socket);
    let replay = accepted(&cli(&socket, &execution_id, &args).await);
    assert_eq!(first["proposal"]["id"], replay["proposal"]["id"]);
    assert_eq!(
        await_terminal(&state, &execution_id).await,
        boss_protocol::ExecutionStatus::Failed
    );
    assert_eq!(
        state
            .work_db
            .list_worker_proposals_for_execution(&execution_id, ProposalKind::RunDone)
            .unwrap()
            .len(),
        1
    );
}
