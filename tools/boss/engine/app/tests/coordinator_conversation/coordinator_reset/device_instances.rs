//! Secondary `device:<id>` coordinator instances: first spawn, and how their
//! registered pane PID follows the persisted record across engine restarts.

use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext;
use boss_engine_runtime::coordinator_tmux::{CoordinatorInstanceId, CoordinatorInstancePaths};

use super::chat::OkPreflight;
use super::*;

const DEVICE: &str = "device:iphone-1";
const DEVICE_ID: &str = "iphone-1";

struct DeviceFixture {
    state: TestServer,
    runner: Arc<LiveCoordinatorRunner>,
    temp: tempfile::TempDir,
    _host: MockHost,
}

impl DeviceFixture {
    fn main_dir(&self) -> PathBuf {
        self.temp.path().join("boss-session")
    }

    fn claude_home(&self) -> PathBuf {
        self.temp.path().join("claude-home")
    }

    fn paths(&self) -> CoordinatorInstancePaths {
        CoordinatorInstanceId::parse(DEVICE)
            .unwrap()
            .resolve_paths(self.temp.path(), &self.main_dir())
    }
}

/// A server whose state root is `root`, so instance directories stay inside it.
fn server(root: &Path, runner: &Arc<LiveCoordinatorRunner>) -> TestServer {
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(root.to_path_buf())
            .db_path(root.join("state.db"))
            .build(),
        None,
    ));
    let state = TestServer::from_runtime_config(
        cfg,
        None,
        None,
        ServerStateOverrides::builder()
            .coordinator_tmux(tmux(root, runner))
            .coordinator_working_directory(root.join("boss-session"))
            .build(),
    )
    .unwrap();
    *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready {
        program: "/nonexistent/tmux".into(),
        version: boss_tmux::MINIMUM_VERSION,
    };
    state
}

fn tmux(root: &Path, runner: &Arc<LiveCoordinatorRunner>) -> Tmux {
    Tmux::with_runner_and_socket("/usr/bin/tmux", runner.clone(), root.join("tmux.sock")).unwrap()
}

/// Ensures a device instance against a mock agent host.
async fn spawned_device() -> DeviceFixture {
    let temp = tempfile::tempdir().unwrap();
    let main_dir = temp.path().join("boss-session");
    std::fs::create_dir_all(&main_dir).unwrap();
    let claude_home = temp.path().join("claude-home");
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let host = MockHost::start(&sock_dir, temp.path().join("wire.jsonl"), Vec::new(), true);
    let runner = Arc::new(LiveCoordinatorRunner::default());
    *runner.pane_pid.lock().unwrap() = format!("{}\n", std::process::id());
    let state = server(temp.path(), &runner);
    seed_paired_device(&state.work_db, DEVICE_ID);
    state.set_test_instance_launch_overrides(
        DEVICE,
        ChatLaunchContext::builder()
            .host_socket_path_override(host.socket_path.clone())
            .preflight_override(Arc::new(OkPreflight))
            .build(),
        claude_home.clone(),
    );
    state
        .ensure_coordinator_instance(&CoordinatorInstanceId::parse(DEVICE).unwrap())
        .await
        .unwrap();
    DeviceFixture {
        state,
        runner,
        temp,
        _host: host,
    }
}

fn registered(state: &TestServer) -> Option<String> {
    state.coordinator_instance_for_pid(std::process::id() as libc::pid_t)
}

fn seed_paired_device(db: &boss_work_db::WorkDb, device_id: &str) {
    let secret = [7u8; 32];
    db.create_paired_client_invite(
        &boss_work_db::CreatePairedClientInviteInput::builder()
            .invite_id(format!("inv-{device_id}"))
            .label("test phone")
            .secret_sha256(secret)
            .created_at(1)
            .expires_at(i64::MAX)
            .build(),
    )
    .unwrap();
    match db
        .redeem_paired_client_invite(
            &boss_work_db::RedeemPairedClientInviteInput::builder()
                .secret_sha256(secret)
                .device_id(device_id)
                .device_name("phone")
                .platform("ios")
                .token_sha256([8u8; 32])
                .now_epoch_s(2)
                .max_failed_attempts(5)
                .build(),
        )
        .unwrap()
    {
        boss_work_db::RedeemPairedClientInviteOutcome::Redeemed(_) => {}
        other => panic!("expected redeemed paired client, got {other:?}"),
    }
}

#[tokio::test]
async fn ensuring_a_device_instance_spawns_it_in_isolation_and_registers_its_pid() {
    let f = spawned_device().await;
    let instance = CoordinatorInstanceId::parse(DEVICE).unwrap();
    let paths = f.paths();

    let record = f
        .state
        .work_db
        .coordinator_tmux_record_for_instance(DEVICE)
        .unwrap()
        .expect("the instance must be recorded");
    assert_eq!(record.session_name, instance.session_name());
    let new_session = f
        .runner
        .calls()
        .into_iter()
        .find(|call| call.iter().any(|arg| arg == "new-session"))
        .expect("a tmux session must be created");
    let working_directory = paths.working_directory.to_string_lossy().into_owned();
    assert!(new_session.contains(&instance.session_name()), "{new_session:?}");
    assert!(new_session.contains(&working_directory), "{new_session:?}");

    let store_root = paths.generation_store_root.unwrap();
    assert!(
        std::fs::read_dir(&store_root).unwrap().next().is_some(),
        "the generation must live in the instance's own store"
    );

    let memory = |directory: &Path| boss_engine_utils::claude_projects_dir(&f.claude_home(), directory).join("memory");
    assert_eq!(
        std::fs::read_link(memory(&paths.working_directory)).unwrap(),
        memory(&f.main_dir())
    );
    assert_eq!(registered(&f.state).as_deref(), Some(DEVICE));
}

#[tokio::test]
async fn refresh_restores_the_pid_after_restart_and_drops_dead_or_missing_instances() {
    let f = spawned_device().await;
    let restarted = server(f.temp.path(), &f.runner);
    let tmux = tmux(f.temp.path(), &f.runner);
    assert_eq!(registered(&restarted), None);

    restarted.refresh_secondary_coordinator_pids(&tmux).await;
    assert_eq!(registered(&restarted).as_deref(), Some(DEVICE));

    f.runner.faults.lock().unwrap().pane_dead = true;
    restarted.refresh_secondary_coordinator_pids(&tmux).await;
    assert_eq!(registered(&restarted), None, "a dead pane must lose its trust root");

    f.runner.faults.lock().unwrap().pane_dead = false;
    f.runner.faults.lock().unwrap().pane_dead_value = Some("maybe".to_owned());
    restarted.refresh_secondary_coordinator_pids(&tmux).await;
    assert_eq!(
        registered(&restarted),
        None,
        "an unexpected pane_dead value must fail closed and drop the trust root"
    );

    f.runner.faults.lock().unwrap().pane_dead_value = None;
    let original_token = std::mem::replace(&mut *f.runner.token.lock().unwrap(), "foreign-token".to_owned());
    restarted.refresh_secondary_coordinator_pids(&tmux).await;
    assert_eq!(
        registered(&restarted),
        None,
        "a mismatched spawn token must fail closed and drop the trust root"
    );
    *f.runner.token.lock().unwrap() = original_token;

    // The server that spawned it still holds the PID in memory.
    assert_eq!(registered(&f.state).as_deref(), Some(DEVICE));
    f.state.work_db.clear_coordinator_instance_metadata(DEVICE).unwrap();
    f.state.refresh_secondary_coordinator_pids(&tmux).await;
    assert_eq!(registered(&f.state), None, "a missing record must clear the PID");
}

#[tokio::test]
async fn stopping_a_device_instance_captures_unflushed_usage() {
    let f = spawned_device().await;
    let paths = f.paths();
    let config_dir = boss_engine_utils::claude_config_dir().expect("test environment must set HOME");
    let projects_dir = boss_engine_utils::claude_projects_dir(&config_dir, &paths.working_directory);
    std::fs::create_dir_all(&projects_dir).unwrap();
    let transcript = concat!(
        r#"{"type":"assistant","timestamp":"2026-11-25T10:15:00Z","message":{"id":"m-device-stop-1","model":"claude-opus-4-6","usage":{"input_tokens":80,"output_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
        "\n",
    );
    std::fs::write(projects_dir.join("sess-device-stop-usage.jsonl"), transcript).unwrap();

    let instance = CoordinatorInstanceId::parse(DEVICE).unwrap();
    f.state.stop_coordinator_instance(&instance).await.unwrap();
    let _ = std::fs::remove_dir_all(&projects_dir);

    let usage = f.state.work_db.usage_records_for_window(0, i64::MAX).unwrap();
    assert!(
        usage
            .runs
            .iter()
            .any(|run| run.execution_id.ends_with("sess-device-stop-usage")),
        "stopping a device instance must sync its unflushed usage before clearing metadata"
    );
}

#[tokio::test]
async fn usage_sync_records_a_device_instance_transcript() {
    let f = spawned_device().await;
    let paths = f.paths();
    let config_dir = boss_engine_utils::claude_config_dir().expect("test environment must set HOME");
    let projects_dir = boss_engine_utils::claude_projects_dir(&config_dir, &paths.working_directory);
    std::fs::create_dir_all(&projects_dir).unwrap();
    let transcript = concat!(
        r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m-device-1","model":"claude-opus-4-6","usage":{"input_tokens":60,"output_tokens":15,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
        "\n",
    );
    std::fs::write(projects_dir.join("sess-device-usage.jsonl"), transcript).unwrap();

    f.state.sync_coordinator_usage_best_effort(None).await;
    let _ = std::fs::remove_dir_all(&projects_dir);

    let usage = f.state.work_db.usage_records_for_window(0, i64::MAX).unwrap();
    assert!(
        usage
            .runs
            .iter()
            .any(|run| run.execution_id.ends_with("sess-device-usage")),
        "the device instance's transcript must be recorded"
    );
}

#[tokio::test]
async fn ensure_refuses_after_the_paired_device_is_revoked() {
    let f = spawned_device().await;
    let instance = CoordinatorInstanceId::parse(DEVICE).unwrap();
    assert_eq!(
        f.state.work_db.revoke_paired_client(DEVICE_ID, 100).unwrap(),
        boss_work_db::RevokePairedClientOutcome::Revoked
    );
    let err = f.state.ensure_coordinator_instance(&instance).await.unwrap_err();
    assert!(
        err.to_string().contains("revoked"),
        "expected a revocation refusal, got: {err:#}"
    );
}

#[tokio::test]
async fn recreating_a_device_instance_keeps_metadata_and_changes_generation() {
    let f = spawned_device().await;
    let instance = CoordinatorInstanceId::parse(DEVICE).unwrap();
    let before = f
        .state
        .work_db
        .coordinator_tmux_record_for_instance(DEVICE)
        .unwrap()
        .expect("spawned instance must have a tmux record");
    let generation = f
        .state
        .live_coordinator_chat_service_for_instance(DEVICE)
        .expect("spawned instance must have a live chat service")
        .generation_id()
        .to_owned();
    f.state
        .recreate_coordinator_instance(&instance, &generation)
        .await
        .unwrap();
    let after = f
        .state
        .work_db
        .coordinator_tmux_record_for_instance(DEVICE)
        .unwrap()
        .expect("recreate must not clear instance metadata");
    assert_ne!(after.spawn_token, before.spawn_token);
    assert_eq!(
        after.pending_start_reason.as_deref(),
        Some("recreate_operator_reset_without_handoff"),
        "no handoff is requested for a device instance"
    );
    let new_generation = f
        .state
        .live_coordinator_chat_service_for_instance(DEVICE)
        .expect("recreate must install a live chat service")
        .generation_id()
        .to_owned();
    assert_ne!(new_generation, generation);
}
