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
    coordinator_history::HistoryImportSourceOverrides,
};
use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
use boss_tmux::Tmux;
use boss_work_db::WorkDb;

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

    // Without an override, husk sweep calls resolve_tmux() directly.
    // Under the hermetic test sandbox, tmux is unavailable so no override is hit.
    let _default_result = server.list_husk_candidates().await;

    // With an override installed on the production object, husk sweep routes
    // through the injected Tmux runner.
    let runner = Arc::new(RecordingRunner::new());
    let tmux = Tmux::with_runner_and_socket("/nonexistent/tmux", runner.clone(), dir.path().join("tmux.sock"))
        .expect("construct stub tmux");
    server.set_tmux_override_for_test(tmux);

    let candidates = server.list_husk_candidates().await;
    assert!(runner.call_count() > 0, "expected injected tmux runner to be called");
    assert_eq!(candidates, Some(Vec::new()));
}

#[tokio::test]
async fn grok_teardown_controls_preserve_defaults_on_production_server() {
    let (server, dir) = fresh_production_server();
    assert!(server.last_grok_teardown_settle_diag_for_test().is_none());

    let runner = Arc::new(RecordingRunner::new());
    let tmux = Tmux::with_runner_and_socket("/nonexistent/tmux", runner, dir.path().join("tmux.sock"))
        .expect("construct stub tmux");
    server.set_tmux_override_for_test(tmux);

    // Configuring teardown controls on the production server compiles and
    // stores cleanly without enabling any Cargo `test-support` feature.
    server.set_grok_teardown_settle_window_for_test(Duration::from_millis(50));
    server.set_grok_teardown_lookup_budget_for_test(Duration::from_millis(50));
    server.set_grok_teardown_first_poll_budget_for_test(Duration::from_millis(50));
    let (lookup_tx, lookup_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_lookup_gate_for_test(lookup_tx, lookup_rx);
    let (poll_tx, poll_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_first_poll_gate_for_test(poll_tx, poll_rx);
    let (ingest_tx, ingest_rx) = std::sync::mpsc::sync_channel(1);
    server.set_grok_ingest_gate_for_test(ingest_tx, ingest_rx);

    let outcome = server.reap_tmux_worker("missing-exec-id").await;
    assert!(
        matches!(
            outcome,
            boss_engine_app::app::test_api::worker_routes::tmux_teardown::TmuxTeardownOutcome::Refused
        ),
        "missing execution must refuse teardown cleanly, got {outcome:?}"
    );
    assert!(
        server.last_grok_teardown_settle_diag_for_test().is_none(),
        "teardown refused before Grok lookup must not emit a settle diagnostic"
    );
}

#[test]
fn coordinator_history_override_defaults_empty_and_stores_paths() {
    let default_override = HistoryImportSourceOverrides::default();
    assert!(default_override.claude_projects_dir.is_none());
    assert!(default_override.codex_homes.is_empty());

    let mut slot = CoordinatorChatSlot::default();
    slot.test_history_import_override = Some(HistoryImportSourceOverrides {
        claude_projects_dir: Some(std::path::PathBuf::from("/tmp/claude")),
        codex_homes: vec![(std::path::PathBuf::from("/tmp/codex"), None)],
    });
    assert_eq!(
        slot.test_history_import_override
            .as_ref()
            .and_then(|o| o.claude_projects_dir.as_deref()),
        Some(Path::new("/tmp/claude"))
    );
}
