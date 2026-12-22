//! Shared `TestEngine` harness for the engine/core integration tests.
//!
//! `shutdown_rpc`, `control_verbs`, `work_crud`, and `comments_crud` each spin
//! up a real in-process engine bound to a temp socket and drive it through the
//! frontend socket. They used to carry near-identical copies of this setup;
//! this module is the single source of truth. Each integration test is its own
//! `rust_test` target, so this file is listed in the `srcs` of every target and
//! pulled in via `mod common;` (mirroring the `watcher_support` module).
//!
//! The small per-test variations are handled by [`TestEngineOptions`] rather
//! than by collapsing them away:
//!   - `on_disk_db` backs the engine with an on-disk SQLite DB (for tests that
//!     reopen the DB out-of-band or read the dispatch log under the state root)
//!     instead of the in-memory default.
//!   - `with_control_token` arms the token-authenticated `Shutdown` RPC and
//!     exposes the token path via [`TestEngine::read_token`].

// Not every consumer touches every field, accessor, or option, and each
// integration test binary compiles this file independently; suppress dead-code
// noise rather than gate individual items per crate.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use boss_client::wait_for_socket;
use boss_engine::app::{ServeOverrides, serve_with_overrides};
use boss_engine::config::{RuntimeConfig, WorkConfig};
use boss_engine::engine_control::ControlTokenFile;
use boss_engine::merge_poller::MergeProbe;

/// Budget for the engine to bind its socket. linux-amd64 CI runners run ~6-7x
/// slower than macOS dev boxes; under concurrent test load the first batch of
/// tests blocks on the `binary_fingerprint` `OnceLock` in `build_info::init()`,
/// so 5 s is too tight. 30 s gives headroom for cold starts.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Knobs for the small per-test variations on the shared harness.
#[derive(Default)]
pub struct TestEngineOptions {
    /// Back the engine with an on-disk SQLite DB (`<tempdir>/state.db`) instead
    /// of the in-memory default. Tests that reopen the DB out-of-band
    /// (`WorkDb::open`) or read the dispatch log under the state root need this.
    pub on_disk_db: bool,
    /// Arm the token-authenticated `Shutdown` RPC by passing a control-token
    /// path to `serve`. The path is exposed via `token_path` / `read_token`.
    pub with_control_token: bool,
    /// Override the engine's live-CI probe (used by the
    /// `MarkCiRemediationNoop` / `MarkCiRemediationSucceededViaRebase`
    /// validation gates) with a fake, so tests can drive the
    /// green/pending/red classification deterministically instead of
    /// shelling out to `gh`. `None` uses the real `CommandMergeProbe`.
    pub merge_probe: Option<Arc<dyn MergeProbe>>,
    /// Full `ServeOverrides` bundle (e.g. fake tmux and background-coordinator
    /// overrides). When `Some`, supersedes `merge_probe` unless `merge_probe`
    /// on the bundle is `None`.
    pub serve_overrides: Option<ServeOverrides>,
    /// Deterministic `auto` capabilities seeded on `"local"` at engine startup
    /// instead of probing the ambient host environment (`uname`, `gh auth status`,
    /// and interactive login shells). Defaults to `["driver=claude"]`.
    pub local_capabilities: Option<Vec<String>>,
}

struct TestEngineProcess {
    local_capabilities: Vec<String>,
    temp: tempfile::TempDir,
    join: tokio::task::JoinHandle<Result<()>>,
}

impl TestEngineProcess {
    /// Abort the serve task and wait until cancellation is polled to
    /// completion. [`JoinHandle::abort`] alone does not run the cancelled
    /// future; on the current-thread runtime integration tests use, that
    /// work only happens at the next yield.
    async fn abort_and_join(&mut self) {
        self.join.abort();
        let _ = (&mut self.join).await;
    }
}

/// An in-process engine bound to a temp socket, torn down on drop.
pub struct TestEngine {
    pub socket_path: PathBuf,
    /// Path passed to `WorkConfig::db_path`. `:memory:` unless
    /// [`TestEngineOptions::on_disk_db`] was set.
    pub db_path: PathBuf,
    /// Control-token path, present only when `with_control_token` was set.
    pub token_path: Option<PathBuf>,
    process: TestEngineProcess,
}

fn default_test_local_capabilities() -> Vec<String> {
    vec!["driver=claude".to_owned()]
}

impl TestEngine {
    /// Spawn with the default configuration: in-memory DB, no control token.
    pub async fn spawn() -> Result<Self> {
        Self::spawn_with(TestEngineOptions::default()).await
    }

    /// Spawn with explicit options.
    pub async fn spawn_with(opts: TestEngineOptions) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let socket_path = temp.path().join("engine.sock");
        let db_path = if opts.on_disk_db {
            temp.path().join("state.db")
        } else {
            PathBuf::from(":memory:")
        };
        let token_path = opts
            .with_control_token
            .then(|| temp.path().join("engine-control.token"));

        let cfg = Self::runtime_config(temp.path(), db_path.clone());

        let socket_for_serve = socket_path.clone();
        let token_for_serve = token_path.clone();
        let mut overrides = opts.serve_overrides.unwrap_or_default();
        if overrides.merge_probe.is_none() {
            overrides.merge_probe = opts.merge_probe;
        }
        let local_capabilities = overrides
            .local_capabilities
            .take()
            .or(opts.local_capabilities)
            .unwrap_or_else(default_test_local_capabilities);
        overrides.local_capabilities = Some(local_capabilities.clone());
        overrides.skip_cli_admission_probes = true;
        let join = tokio::spawn(async move {
            serve_with_overrides(cfg, socket_for_serve, None, None, token_for_serve, None, overrides).await
        });

        if !wait_for_socket(socket_path.to_str().unwrap(), STARTUP_TIMEOUT).await {
            return Err(anyhow!("engine never bound socket {}", socket_path.display()));
        }

        Ok(Self {
            socket_path,
            db_path,
            token_path,
            process: TestEngineProcess {
                local_capabilities,
                temp,
                join,
            },
        })
    }

    fn runtime_config(root: &Path, db_path: PathBuf) -> Arc<RuntimeConfig> {
        let work_config = WorkConfig::builder()
            .cwd(root.to_path_buf())
            .db_path(db_path)
            // Even an in-memory DB needs a private tmux socket beside the
            // frontend socket rather than the production default.
            .tmux_socket_path(root.join("tmux.sock"))
            .build();
        Arc::new(boss_engine_test_isolation::runtime_config(work_config, None))
    }

    /// Restart the server over the same on-disk DB, with the default merge
    /// probe and fresh in-memory state. Existing client connections are closed.
    pub async fn restart(&mut self) -> Result<()> {
        assert_ne!(self.db_path, PathBuf::from(":memory:"));
        self.process.abort_and_join().await;
        std::fs::remove_file(&self.socket_path)?;
        let config = Self::runtime_config(self.process.temp.path(), self.db_path.clone());
        let socket = self.socket_path.clone();
        let token = self.token_path.clone();
        let overrides = ServeOverrides {
            local_capabilities: Some(self.process.local_capabilities.clone()),
            skip_cli_admission_probes: true,
            ..Default::default()
        };
        self.process.join =
            tokio::spawn(async move { serve_with_overrides(config, socket, None, None, token, None, overrides).await });
        if !wait_for_socket(self.socket_str(), STARTUP_TIMEOUT).await {
            return Err(anyhow!("engine did not restart"));
        }
        Ok(())
    }

    pub fn socket_str(&self) -> &str {
        self.socket_path.to_str().expect("socket path is utf-8")
    }

    /// Directory that backs the engine's state (parent of the on-disk DB).
    /// Only meaningful when spawned with [`TestEngineOptions::on_disk_db`].
    pub fn state_root(&self) -> PathBuf {
        self.db_path
            .parent()
            .expect("db path has parent in tempdir")
            .to_path_buf()
    }

    /// Parse the control-token file written by the engine. Requires spawning
    /// with [`TestEngineOptions::with_control_token`].
    pub fn read_token(&self) -> Result<ControlTokenFile> {
        let path = self
            .token_path
            .as_ref()
            .ok_or_else(|| anyhow!("engine spawned without a control token"))?;
        let raw = std::fs::read_to_string(path)?;
        let parsed: ControlTokenFile = serde_json::from_str(&raw)?;
        Ok(parsed)
    }

    /// Abort the in-process engine task and wait for cancellation, then drop
    /// the temp state directory.
    ///
    /// [`Drop`] only calls [`JoinHandle::abort`] and does not await, so a
    /// timed `drop(engine)` on these current-thread tests would exclude
    /// engine-future cancellation from teardown accounting.
    pub async fn shutdown(self) {
        let mut this = self;
        this.process.abort_and_join().await;
    }
}

impl Drop for TestEngine {
    fn drop(&mut self) {
        self.process.join.abort();
    }
}
