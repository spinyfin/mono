//! Tmux runtime, preflight, health, and test-override state.
//!
//! Held as one field on [`super::ServerState`] so tmux features edit this file
//! instead of growing the shared server-state struct.

use std::path::PathBuf;
use std::sync::Arc;

use super::ServerState;

/// Tmux-owned runtime state previously inlined on [`super::ServerState`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct TmuxState {
    /// Socket this engine's tmux handle must target. Resolved once from
    /// [`boss_engine_runtime::config::WorkConfig`] (and isolation) so no downstream call
    /// re-derives it from the environment.
    pub(super) socket_path: PathBuf,
    /// Startup result for the required tmux runtime. The process only ever
    /// uses the resolved path recorded in the ready variant.
    #[builder(default = Arc::new(std::sync::RwLock::new(boss_engine_runtime::tmux_preflight::TmuxPreflight::Unavailable { reason: "tmux preflight has not run yet".to_owned() })))]
    pub(super) preflight: Arc<std::sync::RwLock<boss_engine_runtime::tmux_preflight::TmuxPreflight>>,
    #[builder(default = Arc::new(std::sync::RwLock::new(Vec::new())))]
    pub(super) health_issues: Arc<std::sync::RwLock<Vec<boss_protocol::EngineHealthIssue>>>,
    /// Consecutive tmux version-probe failures, so transient ones raise nothing.
    #[builder(default)]
    pub(super) probe_tracker: tokio::sync::Mutex<boss_engine_runtime::tmux_health::ProbeTracker>,
    /// Test seam for worker tmux operations: when set,
    /// [`Self::resolve_tmux`] returns it instead of resolving `tmux`
    /// from PATH.
    pub(super) resolved_override: Option<boss_tmux::Tmux>,
    /// Test-only override for the [`boss_tmux::Tmux`] handle
    /// `ServerState::reap_tmux_worker` resolves. Production leaves this `None`
    /// and always resolves a real handle via `Tmux::resolve(socket_path)`. Exists so
    /// `release_worker_pane` / `detach_untracked_worker_viewer`'s wiring
    /// into the tmux reap can be exercised end-to-end against a stubbed
    /// `Tmux` (mirroring `reap_tmux_worker_with`'s injected-runner tests)
    /// without a real tmux binary on the test host.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    pub(super) test_override: std::sync::Mutex<Option<boss_tmux::Tmux>>,
}

impl TmuxState {
    pub(super) fn new(work: &boss_engine_runtime::config::WorkConfig, tmux_override: Option<boss_tmux::Tmux>) -> Self {
        Self::builder()
            .socket_path(work.resolved_tmux_socket_path())
            .maybe_resolved_override(tmux_override)
            .build()
    }

    pub(super) fn resolve_tmux(&self) -> anyhow::Result<boss_tmux::Tmux> {
        if let Some(tmux) = self.resolved_override.clone() {
            return Ok(tmux);
        }
        boss_tmux::Tmux::resolve(&self.socket_path)
    }

    pub(super) fn tmux_from_program(
        &self,
        program: PathBuf,
        coordinator_override: Option<boss_tmux::Tmux>,
    ) -> anyhow::Result<boss_tmux::Tmux> {
        // Test seam: production leaves the override unset.
        if let Some(tmux) = coordinator_override {
            return Ok(tmux);
        }
        boss_tmux::Tmux::from_path_with_socket(program, self.socket_path.clone())
    }
}

/// Why [`ServerState::preflight_tmux`] has no tmux controller to hand out.
#[derive(Debug)]
pub(super) enum PreflightTmuxError {
    /// The startup preflight found no usable tmux.
    Unavailable {
        reason: String,
    },
    LockPoisoned,
    InvalidProgram(anyhow::Error),
}

impl std::fmt::Display for PreflightTmuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable { reason } => write!(f, "tmux is unavailable: {reason}"),
            Self::LockPoisoned => f.write_str("tmux preflight lock poisoned"),
            Self::InvalidProgram(error) => write!(f, "resolved tmux path is invalid: {error:#}"),
        }
    }
}

impl std::error::Error for PreflightTmuxError {}

impl ServerState {
    /// The tmux program the preflight resolved.
    pub(super) fn preflight_tmux_program(&self) -> Result<PathBuf, PreflightTmuxError> {
        use boss_engine_runtime::tmux_preflight::TmuxPreflight;
        match &*self
            .tmux
            .preflight
            .read()
            .map_err(|_| PreflightTmuxError::LockPoisoned)?
        {
            TmuxPreflight::Ready { program, .. } | TmuxPreflight::ReadyUnknown { program } => Ok(program.clone()),
            TmuxPreflight::Unavailable { reason } => Err(PreflightTmuxError::Unavailable { reason: reason.clone() }),
        }
    }

    /// A controller on the engine's tmux socket, built from the preflighted
    /// program.
    pub(super) fn preflight_tmux(&self) -> Result<boss_tmux::Tmux, PreflightTmuxError> {
        let program = self.preflight_tmux_program()?;
        self.tmux_from_program(program)
            .map_err(PreflightTmuxError::InvalidProgram)
    }
}
