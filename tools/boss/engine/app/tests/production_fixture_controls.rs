//! Production-object behavior tests for the guarded opaque `boss_engine_app::app::test_api`.
//!
//! Compiles strictly against `//tools/boss/engine/app:app`, `//tools/boss/engine/core:runtime`,
//! and `//tools/boss/engine/work-db` with no `test-support` feature flags or fixture aliases.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use boss_command_runner::{CommandOutput, CommandRunner};
use boss_credential_store::{CredentialStore, CredentialStoreError};
use boss_engine_app::app::test_api::{
    CoordinatorChatSlot, Credentials, ServerStateOverrides, TestServer,
    coordinator_history::{HistoryImportSourceOverrides, run_startup_history_import},
};
use boss_engine_driver::grok::GROK_TEARDOWN_SETTLE_WINDOW;
use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
use boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, CreationTrigger, ExecutionKind, ExecutionStatus,
    LAST_STATUS_ACTOR_ENGINE,
};
use boss_tmux::Tmux;
use boss_work_db::{MAIN_COORDINATOR_INSTANCE_ID, WorkDb};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct IsolatedCredentialStore(Mutex<Option<String>>);

impl CredentialStore for IsolatedCredentialStore {
    fn get_raw(&self) -> Result<Option<String>, CredentialStoreError> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn set_raw(&self, value: &str) -> Result<(), CredentialStoreError> {
        *self.0.lock().unwrap() = Some(value.to_owned());
        Ok(())
    }

    fn delete_raw(&self) -> Result<(), CredentialStoreError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

struct RecordingRunner {
    calls: AtomicUsize,
}

impl RecordingRunner {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl CommandRunner for RecordingRunner {
    async fn run(&self, _program: &Path, _args: &[OsString], _cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

struct TmuxEnvRunner {
    token: String,
    calls: AtomicUsize,
}

impl TmuxEnvRunner {
    fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl CommandRunner for TmuxEnvRunner {
    async fn run(&self, _program: &Path, args: &[OsString], _cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        if args.iter().any(|a| a == "show-environment") {
            let name = args.last().cloned().unwrap_or_default();
            return Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: format!("{name}={}\n", self.token),
                stderr: String::new(),
            });
        }
        if args.iter().any(|a| a == "display-message") {
            return Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: "0\n".to_owned(),
                stderr: String::new(),
            });
        }
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn fresh_production_server() -> (TestServer, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    let work_db = WorkDb::open(db_path.clone()).expect("open production WorkDb");
    let cfg = Arc::new(RuntimeConfig::from_parts(
        WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(db_path)
            .build(),
        None,
    ));
    let credentials = Credentials {
        github: Arc::new(IsolatedCredentialStore::default()),
        trunk: Arc::new(IsolatedCredentialStore::default()),
    };
    let overrides = ServerStateOverrides::builder().work_db(work_db).build();
    let server = TestServer::from_config_with_credentials(cfg, None, None, overrides, credentials)
        .expect("construct production TestServer");
    (server, dir)
}

fn seed_host_capability(db: &WorkDb) {
    db.connect()
        .expect("connect")
        .execute(
            "INSERT OR REPLACE INTO host_capabilities (host_id, capability, source) VALUES ('local', 'driver=claude', 'auto')",
            [],
        )
        .expect("insert host capability");
}

fn seed_grok_execution(server: &TestServer, workspace: &Path, session_name: &str, token: &str) -> String {
    let db = server.work_db.as_ref();
    seed_host_capability(db);
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("production-grok")
                .repo_remote_url("https://github.com/spinyfin/mono.git")
                .build(),
        )
        .expect("create product");
    let chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("grok production teardown")
                .build(),
            LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            CreationTrigger::DirectRequest {
                actor: LAST_STATUS_ACTOR_ENGINE.to_owned(),
                created_via: "production-fixture-controls".to_owned(),
            },
        )
        .expect("create chore");
    db.update_work_item(
        &chore.id,
        boss_protocol::WorkItemPatch {
            status: Some("active".to_owned()),
            ..Default::default()
        },
    )
    .expect("activate chore");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .expect("create execution");
    db.record_execution_launch_config(&execution.id, "grok", "grok-4.6", None)
        .expect("record grok launch");
    db.start_execution_run(
        &execution.id,
        "worker-1",
        "repo-1",
        "lease-1",
        "ws-1",
        workspace.to_str().expect("utf8 workspace"),
    )
    .expect("start run");
    assert!(
        db.record_tmux_spawn_intent_for_execution(&execution.id, boss_tmux::TEST_SOCKET_PATH, session_name, token)
            .expect("spawn intent")
    );
    assert!(
        db.record_tmux_session_created_for_execution(&execution.id, token, 4_194_303)
            .expect("session created")
    );
    execution.id
}

fn write_completed_grok_turn(dir: &Path, execution_id: &str, db: &WorkDb) {
    let session_dir = dir.join("grok-session");
    std::fs::create_dir_all(&session_dir).expect("grok session dir");
    let events_path = session_dir.join("events.jsonl");
    let updates_path = session_dir.join("updates.jsonl");
    std::fs::write(
        &events_path,
        concat!(
            r#"{"type":"turn_started","session_id":"sess-prod","turn_number":0}"#,
            "\n",
        ),
    )
    .expect("events.jsonl");
    let completed = serde_json::json!({
        "timestamp": 1_785_193_977,
        "method": "_x.ai/session/update",
        "params": {
            "sessionId": "sess-prod",
            "update": {
                "sessionUpdate": "turn_completed",
                "prompt_id": "prompt-prod-1",
                "stop_reason": "end_turn",
                "usage": {
                    "inputTokens": 1234,
                    "outputTokens": 56
                }
            }
        }
    });
    std::fs::write(&updates_path, format!("{completed}\n")).expect("updates.jsonl");
    db.set_run_transcript_path_if_unset(execution_id, updates_path.to_str().expect("utf8 transcript"))
        .expect("transcript path");
}

fn claude_assistant_line(uuid: &str, session: &str, text: &str) -> String {
    let line = serde_json::json!({
        "type": "assistant",
        "uuid": uuid,
        "sessionId": session,
        "message": {"content": [{"type": "text", "text": text}]}
    });
    format!("{line}\n")
}

#[test]
fn fresh_production_server_starts_with_empty_controls() {
    let (server, _dir) = fresh_production_server();
    assert!(server.last_grok_teardown_settle_diag_for_test().is_none());

    let slot = CoordinatorChatSlot::default();
    assert!(slot.test_launch_overrides.is_none());
    assert!(slot.test_claude_home_override.is_none());
    assert!(slot.test_history_import_override.is_none());
}

#[tokio::test]
async fn husk_sweep_defaults_to_resolve_tmux_and_honors_override() {
    let (server, dir) = fresh_production_server();

    let default_result = server.list_husk_candidates().await;
    assert_eq!(
        default_result, None,
        "without an override, husk sweep takes resolve_tmux() and skips the pass when tmux is unavailable"
    );

    let runner = Arc::new(RecordingRunner::new());
    let tmux = Tmux::with_runner_and_socket("/nonexistent/tmux", runner.clone(), dir.path().join("tmux.sock"))
        .expect("construct stub tmux");
    server.set_tmux_override_for_test(tmux);

    let candidates = server.list_husk_candidates().await;
    assert!(runner.call_count() > 0, "expected injected tmux runner to be called");
    assert_eq!(candidates, Some(Vec::new()));
}

#[tokio::test]
async fn grok_teardown_default_shared_deadline_runs_lookup_on_production_server() {
    let (server, dir) = fresh_production_server();
    let token = "tok-prod-default";
    let execution_id = seed_grok_execution(&server, dir.path(), "boss-prod-grok", token);
    write_completed_grok_turn(dir.path(), &execution_id, server.work_db.as_ref());

    let runner = Arc::new(TmuxEnvRunner::new(token));
    let tmux = Tmux::with_runner_and_socket("/nonexistent/tmux", runner, dir.path().join("tmux.sock"))
        .expect("construct stub tmux");
    server.set_tmux_override_for_test(tmux);

    let (ingest_started_tx, ingest_started_rx) = std::sync::mpsc::sync_channel(1);
    let (ingest_proceed_tx, ingest_proceed_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_ingest_gate_for_test(ingest_started_tx, ingest_proceed_rx);
    ingest_proceed_tx.send(()).expect("pre-release ingest gate");

    let _outcome = server.reap_tmux_worker(&execution_id).await;
    let diag = server
        .last_grok_teardown_settle_diag_for_test()
        .expect("shared-deadline settle must record a diagnostic after lookup");
    assert_eq!(diag.configured_window, GROK_TEARDOWN_SETTLE_WINDOW);
    assert!(
        diag.remaining_at_escape_decision.is_some(),
        "default path shares the settle window with lookup, got {diag:?}"
    );
    assert!(
        diag.first_poll_completed,
        "default path must complete the first poll, got {diag:?}"
    );
    assert_eq!(
        diag.settle_outcome, "completed(completed=1,already_complete=true)",
        "default path must settle the completed turn, got {diag:?}"
    );
    ingest_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("default path must run ingest for the completed turn");
}

#[tokio::test(flavor = "multi_thread")]
async fn grok_teardown_override_budgets_and_gates_affect_settle_on_production_server() {
    let (server, dir) = fresh_production_server();
    let token = "tok-prod-gates";
    let execution_id = seed_grok_execution(&server, dir.path(), "boss-prod-grok-gates", token);
    write_completed_grok_turn(dir.path(), &execution_id, server.work_db.as_ref());

    let runner = Arc::new(TmuxEnvRunner::new(token));
    let tmux = Tmux::with_runner_and_socket("/nonexistent/tmux", runner, dir.path().join("tmux.sock"))
        .expect("construct stub tmux");
    server.set_tmux_override_for_test(tmux);

    let settle_window = Duration::from_millis(200);
    server.set_grok_teardown_settle_window_for_test(settle_window);
    server.set_grok_teardown_lookup_budget_for_test(GROK_TEARDOWN_SETTLE_WINDOW);
    server.set_grok_teardown_first_poll_budget_for_test(GROK_TEARDOWN_SETTLE_WINDOW);

    let (lookup_started_tx, lookup_started_rx) = std::sync::mpsc::sync_channel(1);
    let (lookup_proceed_tx, lookup_proceed_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_lookup_gate_for_test(lookup_started_tx, lookup_proceed_rx);
    let (poll_started_tx, poll_started_rx) = std::sync::mpsc::sync_channel(1);
    let (poll_proceed_tx, poll_proceed_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_first_poll_gate_for_test(poll_started_tx, poll_proceed_rx);
    let (ingest_started_tx, ingest_started_rx) = std::sync::mpsc::sync_channel(1);
    let (ingest_proceed_tx, ingest_proceed_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_ingest_gate_for_test(ingest_started_tx, ingest_proceed_rx);

    let server_for_reap = server.clone();
    let execution_for_reap = execution_id.clone();
    let reap = tokio::spawn(async move { server_for_reap.reap_tmux_worker(&execution_for_reap).await });

    lookup_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("lookup gate must block the production settle");
    std::thread::sleep(Duration::from_millis(250));
    lookup_proceed_tx.send(()).expect("release lookup");
    poll_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first-poll gate must block the production settle");
    std::thread::sleep(Duration::from_millis(250));
    poll_proceed_tx.send(()).expect("release first poll");
    ingest_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ingest gate must block the production settle");
    ingest_proceed_tx.send(()).expect("release ingest");

    let _outcome = reap.await.expect("reap join");
    let diag = server
        .last_grok_teardown_settle_diag_for_test()
        .expect("override settle must record a diagnostic");
    assert_eq!(diag.configured_window, settle_window);
    assert!(
        diag.lookup_elapsed >= Duration::from_millis(200),
        "lookup budget override must let lookup outlive the 200ms settle window, got {diag:?}"
    );
    assert!(
        diag.first_poll_completed,
        "first-poll budget override must let the first poll outlive the 200ms settle window, got {diag:?}"
    );
    assert_eq!(
        diag.settle_outcome, "completed(completed=1,already_complete=true)",
        "override settle must complete after passing all three gates, got {diag:?}"
    );
}

#[tokio::test]
async fn coordinator_launch_overrides_take_effect_on_production_server() {
    let (server, dir) = fresh_production_server();
    let _env = ENV_LOCK.lock().await;
    let normal_claude_home = dir.path().join("normal-claude-home");
    std::fs::create_dir_all(&normal_claude_home).expect("normal claude home");
    // SAFETY: serialized by ENV_LOCK.
    unsafe {
        std::env::set_var("CLAUDE_CONFIG_DIR", &normal_claude_home);
    }
    let runner = Arc::new(RecordingRunner::new());
    let tmux = Tmux::with_runner_and_socket("/nonexistent/tmux", runner, dir.path().join("tmux.sock"))
        .expect("construct stub tmux");

    let lifecycle = server.coordinator.tmux_lock.lock().await;
    let default_ctx = server.coordinator_chat_launch_context(&lifecycle);
    let default_store = default_ctx.generation_store_root_override.clone();

    let default_session_dir = server
        .ensure_coordinator_session_directory(MAIN_COORDINATOR_INSTANCE_ID, &tmux, &lifecycle)
        .expect("render default session directory");
    let default_agents =
        std::fs::read_to_string(default_session_dir.join("AGENTS.md")).expect("read default AGENTS.md");
    assert!(
        default_agents.contains(normal_claude_home.to_str().expect("utf8 normal home")),
        "when claude_home_override is unset, spawn must use the normal CLAUDE_CONFIG_DIR, got: {default_agents}"
    );

    let override_root = dir.path().join("generations-override");
    let claude_home = dir.path().join("claude-home-override");
    std::fs::create_dir_all(&override_root).expect("override root");
    std::fs::create_dir_all(&claude_home).expect("claude home");
    server.set_test_instance_launch_overrides(
        MAIN_COORDINATOR_INSTANCE_ID,
        ChatLaunchContext::builder()
            .generation_store_root_override(override_root.clone())
            .build(),
        claude_home.clone(),
    );
    let overridden = server.coordinator_chat_launch_context(&lifecycle);
    assert_eq!(
        overridden.generation_store_root_override.as_deref(),
        Some(override_root.as_path())
    );
    assert_ne!(overridden.generation_store_root_override, default_store);

    let override_session_dir = server
        .ensure_coordinator_session_directory(MAIN_COORDINATOR_INSTANCE_ID, &tmux, &lifecycle)
        .expect("render overridden session directory");
    let override_agents =
        std::fs::read_to_string(override_session_dir.join("AGENTS.md")).expect("read override AGENTS.md");
    // SAFETY: serialized by ENV_LOCK.
    unsafe {
        std::env::remove_var("CLAUDE_CONFIG_DIR");
    }
    assert!(
        override_agents.contains(claude_home.to_str().expect("utf8 override home")),
        "spawn must pass test_claude_home_override into session directory rendering, got: {override_agents}"
    );
    assert!(
        !override_agents.contains(normal_claude_home.to_str().expect("utf8 normal home")),
        "overridden spawn must not point at the normal CLAUDE_CONFIG_DIR, got: {override_agents}"
    );
}

#[tokio::test]
async fn coordinator_history_import_override_and_isolated_default_homes() {
    let (server, dir) = fresh_production_server();
    let claude = dir.path().join("transcripts");
    std::fs::create_dir_all(&claude).expect("claude transcripts");
    std::fs::write(
        claude.join("legacy.jsonl"),
        claude_assistant_line("one", "legacy-session", "imported from override"),
    )
    .expect("write override transcript");
    server
        .coordinator
        .chat
        .lock()
        .unwrap()
        .main_mut()
        .test_history_import_override = Some(HistoryImportSourceOverrides {
        claude_projects_dir: Some(claude.clone()),
        codex_homes: Vec::new(),
    });

    let report = run_startup_history_import(&server, true)
        .await
        .expect("override import");
    assert!(
        report.sessions_imported >= 1 || report.sources_read >= 1,
        "override sources must be read, got {report:?}"
    );
    let history = serde_json::to_string(
        &server
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .expect("fetch history"),
    )
    .expect("serialize history");
    assert!(
        history.contains("imported from override"),
        "override import must persist turns, got {history}"
    );

    let (default_server, default_dir) = fresh_production_server();
    let _env = ENV_LOCK.lock().await;
    let session_dir = default_server
        .coordinator_session_directory()
        .expect("coordinator session directory");
    let claude_config = default_dir.path().join(".claude");
    let encoded: String = session_dir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let projects = claude_config.join("projects").join(encoded);
    std::fs::create_dir_all(&projects).expect("isolated claude projects");
    std::fs::write(
        projects.join("home.jsonl"),
        claude_assistant_line("home", "home-session", "imported from isolated home"),
    )
    .expect("write default transcript");
    // SAFETY: this crate's tests serialize env mutation through ENV_LOCK.
    unsafe {
        std::env::set_var("CLAUDE_CONFIG_DIR", &claude_config);
        std::env::remove_var("CODEX_HOME");
    }
    let default_report = run_startup_history_import(&default_server, false)
        .await
        .expect("default-home import");
    unsafe {
        std::env::remove_var("CLAUDE_CONFIG_DIR");
    }
    let default_history = serde_json::to_string(
        &default_server
            .work_db
            .fetch_coordinator_history_page(None, None, 50)
            .expect("fetch default history"),
    )
    .expect("serialize default history");
    assert!(
        default_history.contains("imported from isolated home"),
        "default source resolution must use isolated CLAUDE_CONFIG_DIR, got report={default_report:?} history={default_history}"
    );
}
