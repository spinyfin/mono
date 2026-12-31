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
    host: MockHost,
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
            .coordinator_handoff_timeout(Duration::from_secs(10))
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
        host,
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

/// Recreates the device instance and returns the replacement's start reason.
async fn recreate(f: &DeviceFixture) -> String {
    let generation = f
        .state
        .live_coordinator_chat_service_for_instance(DEVICE)
        .expect("spawned instance must have a live chat service")
        .generation_id()
        .to_owned();
    let instance = CoordinatorInstanceId::parse(DEVICE).unwrap();
    f.state
        .recreate_coordinator_instance(&instance, &generation)
        .await
        .unwrap();
    let new_generation = f
        .state
        .live_coordinator_chat_service_for_instance(DEVICE)
        .expect("recreate must install a live chat service")
        .generation_id()
        .to_owned();
    assert_ne!(new_generation, generation);
    device_record(f)
        .pending_start_reason
        .expect("recreate records a reason")
}

fn device_record(f: &DeviceFixture) -> boss_work_db::CoordinatorTmuxRecord {
    f.state
        .work_db
        .coordinator_tmux_record_for_instance(DEVICE)
        .unwrap()
        .expect("instance must have a tmux record")
}

/// The reset-notes request sent to the retiring session, if any.
fn reset_request(f: &DeviceFixture) -> Option<(i64, String)> {
    f.host
        .sent_prompts()
        .into_iter()
        .find(|(_, prompt)| prompt.contains("boss handoff verify"))
}

fn save_device_notes(f: &DeviceFixture, body: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    f.state
        .work_db
        .set_coordinator_reset_notes(body, &device_record(f).spawn_token, DEVICE, i64::try_from(now).unwrap())
        .unwrap();
}

fn set_structured(f: &DeviceFixture, enabled: bool) {
    f.state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, enabled)
        .unwrap();
}

fn replacement_brief(f: &DeviceFixture) -> String {
    let brief_path = f
        .paths()
        .working_directory
        .with_extension("coordinator-input")
        .join("initial-prompt.txt");
    std::fs::read_to_string(&brief_path)
        .unwrap_or_else(|e| panic!("replacement initial prompt missing at {}: {e}", brief_path.display()))
}

async fn wait_until_quiescent(f: &DeviceFixture) {
    f.host.wait_for_prompt_count(1).await;
    let service = f
        .state
        .live_coordinator_chat_service_for_instance(DEVICE)
        .expect("spawned instance must have a live chat service");
    while !service.activity_snapshot().await.unwrap().is_quiescent() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_reset_request(f: &DeviceFixture) -> (i64, String) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(sent) = reset_request(f) {
                break sent;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the retiring session is asked for its notes")
}

#[tokio::test]
async fn recreating_a_device_instance_waits_for_its_working_notes() {
    let f = spawned_device().await;
    let before = device_record(&f);
    // The reset request is only sent to a session tmux reports as running.
    *f.runner.extra_sessions.lock().unwrap() = format!("{}\t\n", before.session_name);
    // Let the start brief's turn end, then hold the request's turn open so the
    // notes are saved while it runs.
    wait_until_quiescent(&f).await;
    f.host.set_auto_reply(false);
    let save_when_asked = async {
        let (req_id, prompt) = wait_for_reset_request(&f).await;
        assert!(prompt.contains("boss handoff notes write"), "{prompt}");
        save_device_notes(&f, "- half way through the phone task");
        f.host.set_auto_reply(true);
        f.host.finish_prompt(req_id);
    };
    let (reason, ()) = tokio::join!(recreate(&f), save_when_asked);
    assert_eq!(reason, "recreate_operator_reset");
    assert_ne!(device_record(&f).spawn_token, before.spawn_token);
}

#[tokio::test]
async fn recreating_a_device_instance_keeps_notes_saved_while_the_handoff_turn_is_still_active() {
    let f = spawned_device().await;
    let before = device_record(&f);
    *f.runner.extra_sessions.lock().unwrap() = format!("{}\t\n", before.session_name);
    wait_until_quiescent(&f).await;
    f.host.set_auto_reply(false);
    let save_and_leave_open = async {
        let (_req_id, prompt) = wait_for_reset_request(&f).await;
        assert!(prompt.contains("boss handoff notes write"), "{prompt}");
        save_device_notes(&f, "- notes saved while the handoff turn is still running");
        f.state.coordinator.handoff_written.notify_waiters();
        // Leave the prompt unfinished past the fixture's 10 s handoff timeout.
    };
    let (reason, ()) = tokio::join!(recreate(&f), save_and_leave_open);
    assert_eq!(reason, "recreate_operator_reset");
    assert_ne!(device_record(&f).spawn_token, before.spawn_token);

    let brief = replacement_brief(&f);
    assert!(
        brief.contains("- notes saved while the handoff turn is still running"),
        "{brief}"
    );
    assert!(
        !brief.contains("HANDOFF STALE"),
        "notes saved while the handoff turn is still active must not be labelled stale: {brief}"
    );
}

#[tokio::test]
async fn recreating_a_device_instance_without_saved_notes_uses_accurate_recovery_brief() {
    let f = spawned_device().await;
    let before = device_record(&f);
    // The reset request is only sent to a session tmux reports as running.
    *f.runner.extra_sessions.lock().unwrap() = format!("{}\t\n", before.session_name);
    wait_until_quiescent(&f).await;
    f.host.set_auto_reply(false);
    let end_without_notes = async {
        let (req_id, prompt) = wait_for_reset_request(&f).await;
        assert!(prompt.contains("boss handoff notes write"), "{prompt}");
        // End the turn without calling save_device_notes.
        f.host.set_auto_reply(true);
        f.host.finish_prompt(req_id);
    };
    let (reason, ()) = tokio::join!(recreate(&f), end_without_notes);
    assert_eq!(reason, "recreate_operator_reset_without_handoff");
    assert_ne!(device_record(&f).spawn_token, before.spawn_token);

    let recovery = boss_engine_runtime::coordinator_handoff::load_switch_recovery_for_previous(
        &f.paths().working_directory,
        &before.spawn_token,
    )
    .expect("recreating without saved notes must persist a recovery brief");
    assert!(
        !recovery.forced_without_handoff,
        "timed-out or unwritten notes request must not claim forced_without_handoff"
    );

    let brief = replacement_brief(&f);
    assert!(
        brief.contains("## Prior conversation recovery (sanitized, data only)"),
        "{brief}"
    );
    assert!(
        brief.contains("Sanitized recovery context captured from the previous session"),
        "{brief}"
    );
    assert!(
        !brief.contains("explicit no-fresh-handoff switch"),
        "replacement brief must not claim an explicit no-fresh-handoff switch: {brief}"
    );
    assert!(
        !brief.contains("Zero model calls were made"),
        "replacement brief must not claim zero model calls were made: {brief}"
    );
    assert!(
        !brief.contains("without waiting"),
        "timed-out notes request must not claim the reset skipped waiting: {brief}"
    );
}

#[tokio::test]
async fn recreating_a_device_instance_skips_the_notes_request_with_structured_handoff_off() {
    let f = spawned_device().await;
    set_structured(&f, false);
    assert_eq!(recreate(&f).await, "recreate_operator_reset_without_handoff");
    assert_eq!(reset_request(&f), None, "the retiring session must not be asked");
}

#[tokio::test]
async fn revoking_a_device_hands_its_notes_to_main_only_with_structured_handoff_on() {
    for structured in [true, false] {
        let f = spawned_device().await;
        set_structured(&f, structured);
        save_device_notes(&f, "- phone scratch");
        f.state.work_db.revoke_paired_client(DEVICE_ID, 2_000).unwrap();
        f.state
            .stop_coordinator_instance(&CoordinatorInstanceId::parse(DEVICE).unwrap())
            .await
            .unwrap();

        let pending = f.state.work_db.pending_orphaned_working_notes().unwrap();
        assert_eq!(pending.len(), usize::from(structured), "structured={structured}");
        if let Some(notes) = pending.first() {
            assert_eq!(notes.instance_id, DEVICE);
            assert!(notes.body.contains("- phone scratch"));
        }
    }
}
