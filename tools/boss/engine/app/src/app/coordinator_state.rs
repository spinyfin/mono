//! Coordinator session lifecycle, chat, handoff, and usage state.
//!
//! Held as one field on [`super::ServerState`] so coordinator features edit this
//! file instead of growing the shared server-state struct.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::Context;
use tokio::sync::{Mutex, Notify};

use super::coordinator_auto_upgrade::CoordinatorIdleTracker;
use super::coordinator_chat::CoordinatorRegistry;
use super::coordinator_handoff::AuthorizationDeliveryPendingMap;
use super::isolation::IsolationPaths;

/// The last installed-version probe and successfully advertised update state
/// for a coordinator spawn token. See [`CoordinatorState::installed_version_cache`].
#[derive(Clone, Debug, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CoordinatorInstalledVersionCacheEntry {
    pub(super) spawn_token: String,
    pub(super) installed_version: Option<String>,
    pub(super) installed_adapter_version: Option<String>,
    pub(super) probed_at: Instant,
    pub(super) advertised_update_available_version: Option<String>,
    pub(super) advertised_adapter_update_available_version: Option<String>,
}

pub(super) type CoordinatorInstalledVersionCache = Arc<StdMutex<Option<CoordinatorInstalledVersionCacheEntry>>>;

/// Where a non-production engine places its coordinator session.
#[derive(Debug, Clone)]
pub(super) struct CoordinatorFixture {
    pub(super) session_directory: PathBuf,
    pub(super) socket_path: PathBuf,
}

impl CoordinatorFixture {
    /// `None` for the production engine and for configs with no bound socket.
    pub(super) fn for_socket(socket_path: Option<&Path>) -> Option<Self> {
        let socket_path = socket_path?;
        let isolation = IsolationPaths::derive(&socket_path.to_string_lossy());
        Some(Self {
            session_directory: isolation.coordinator_session_directory()?,
            socket_path: socket_path.to_path_buf(),
        })
    }
}

/// Coordinator-owned runtime state previously inlined on [`super::ServerState`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CoordinatorState {
    /// Serializes coordinator session creation/recovery across app reconnects
    /// and the independent child-exit supervisor.
    #[builder(default = Arc::new(Mutex::new(())))]
    pub(super) tmux_lock: Arc<Mutex<()>>,
    /// Startup archival protects journals from retention, not live tmux adoption.
    /// Lock order when both are needed: tmux_lock, then history_import_lock.
    #[builder(default = Arc::new(Mutex::new(())))]
    pub(super) history_import_lock: Arc<Mutex<()>>,
    /// Serializes reads and updates of persisted coordinator research lease ownership.
    #[builder(default = Arc::new(Mutex::new(())))]
    pub(super) research_lease_lock: Arc<Mutex<()>>,
    #[builder(default)]
    pub(super) handoff_written: Arc<Notify>,
    /// How long a UI-confirmed coordinator reset waits for the fresh handoff.
    /// Tests inject a short value.
    #[builder(default = boss_engine_runtime::coordinator_tmux::reset_handoff::HANDOFF_TIMEOUT)]
    pub(super) handoff_timeout: std::time::Duration,
    #[builder(default = Arc::new(boss_engine_runtime::coordinator_tmux::inbox::ClaudeInbox))]
    pub(super) handoff_delivery: Arc<dyn boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery>,
    #[builder(default = boss_engine_runtime::coordinator_tmux::inbox::DELIVERY_TIMEOUT)]
    pub(super) chat_delivery_timeout: std::time::Duration,
    /// Set while a detached coordinator reset is running, so a repeated
    /// request is refused instead of stacking a second handoff wait.
    #[builder(default)]
    pub(super) reset_in_flight: Arc<AtomicBool>,
    /// Threshold and cooldown for automatic context-size rotation.
    #[builder(default)]
    pub(super) size_rotation_gate:
        Arc<StdMutex<boss_engine_runtime::coordinator_tmux::size_rotation::CoordinatorSizeRotationGate>>,
    /// In-flight handoff credential deliveries keyed by instance id, so a
    /// pending delivery on one coordinator instance cannot clobber another.
    /// Each entry is also keyed to the spawn token it targets, so adoption and
    /// `boss handoff show --redeliver` do not queue the same credential twice for one
    /// session but a replacement session is never suppressed.
    #[builder(default)]
    pub(super) authorization_delivery_pending: Arc<StdMutex<AuthorizationDeliveryPendingMap>>,
    /// Test seam for the coordinator lifecycle (app-registration attach, the
    /// child-exit supervisor, and UI-confirmed reset): when set,
    /// [`super::ServerState::tmux_from_program`] returns it instead of building a
    /// handle from the preflighted executable. Distinct from
    /// `PaneState::delivery_tmux_override`, which only redirects worker pane delivery.
    pub(super) tmux_override: Option<boss_tmux::Tmux>,
    /// Test seam for the coordinator session directory; see [`Self::session_directory`].
    pub(super) working_directory_override: Option<PathBuf>,
    /// Set only for a non-production engine: the coordinator session
    /// directory under that engine's state root, and the frontend socket the
    /// coordinator's `boss` / `bossctl` must reach. `None` for production.
    pub(super) fixture: Option<CoordinatorFixture>,
    /// Spawn token for which the current app session has acknowledged a
    /// coordinator viewer. Cleared with the app session so a reconnect gets a
    /// fresh attach request.
    #[builder(default)]
    pub(super) attached_spawn_token: Arc<StdMutex<Option<String>>>,
    /// Memoized installed-version probe plus the last banner value pushed to
    /// the app. It prevents the healthy-but-unattached retry loop (a flat
    /// 10s interval) from spawning `claude --version` repeatedly, while the
    /// attached supervisor refreshes it at a much lower cadence and pushes
    /// only a changed banner value. A stored entry is reused only for its
    /// matching coordinator spawn token. Every genuine app attach clears it
    /// so registration immediately observes an upgrade.
    #[builder(default)]
    pub(super) installed_version_cache: CoordinatorInstalledVersionCache,
    /// Latest composer draft state reported by the registered app session
    /// (`ReportCoordinatorDraftState`). `None` when unreported or when no app
    /// session is connected.
    #[builder(default)]
    pub(super) has_draft: Arc<StdMutex<Option<bool>>>,
    /// Continuous-idle tracker and per-window attempt guard for automatic
    /// coordinator upgrades.
    #[builder(default)]
    pub(super) idle_tracker: Arc<StdMutex<CoordinatorIdleTracker>>,
    /// Continuous-idle tracking, graceful handoff, and pending tmux retries
    /// for quiet secondary `device:<id>` coordinator instances behind
    /// `client_api_limits`.
    #[builder(default)]
    pub(super) secondary_idle_reaper: Arc<boss_engine_runtime::coordinator_tmux::SecondaryIdleReaper>,
    /// Captures token usage for the Boss coordinator session behind the
    /// pluggable `CoordinatorUsageSource` interface.
    #[builder(default = Arc::new(boss_engine_runtime::coordinator_usage::CoordinatorUsageRecorder::for_provider_transcripts()))]
    pub(super) usage_recorder: Arc<boss_engine_runtime::coordinator_usage::CoordinatorUsageRecorder>,
    /// Model slug the Boss coordinator session launches with. Pushed
    /// verbatim in the same `EnginePoolConfig` payload as the pool sizes.
    /// Sourced from [`boss_engine_runtime::config::WorkConfig::coordinator_model`]
    /// (`BOSS_COORDINATOR_MODEL`, default `"opus"`) — independent of the
    /// worker effort→model table so a coordinator-model change never
    /// silently changes what workers dispatch on, or vice versa.
    #[builder(default = boss_engine_runtime::config::DEFAULT_COORDINATOR_MODEL.to_owned())]
    pub(super) model: String,
    /// Nonblank `BOSS_COORDINATOR_MODEL` environment override, if present at
    /// engine start. Takes explicit precedence over `coordinator.model`.
    pub(super) model_env_override: Option<String>,
    /// Multi-instance native chat backend registry (`main` plus lazy remote
    /// `device:<device_id>` ACP instances). See [`super::coordinator_chat`].
    #[builder(default)]
    pub(super) chat: Arc<StdMutex<CoordinatorRegistry>>,
    /// Per-conversation "clear chat" points. See [`super::coordinator_chat::clear`].
    #[builder(default)]
    pub(super) chat_views: Arc<super::coordinator_chat::clear::ChatViews>,
    /// Optional `BOSS_COORDINATOR_ACP_ADAPTER_CMD` override.
    pub(super) acp_adapter_cmd: Option<Vec<String>>,
    /// Work-item ids waiting for a coalesced coordinator-thread pass.
    #[builder(default)]
    pub(super) work_change_ids: Arc<StdMutex<BTreeSet<String>>>,
    /// True while a coalesced work-change task is scheduled or running.
    #[builder(default)]
    pub(super) work_change_scheduled: Arc<AtomicBool>,
    /// Shared tracker for one-time detached naming of `seed` coordinator threads
    /// queued from the publish chokepoint.
    #[builder(default)]
    pub(super) seed_titles: Arc<StdMutex<super::coordinator_thread_followup::SeedTitleMemory>>,
}

impl Default for CoordinatorState {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl CoordinatorState {
    /// Build coordinator state from work config plus the coordinator-related
    /// [`super::ServerStateOverrides`] fields.
    pub(super) fn new(
        work: &boss_engine_runtime::config::WorkConfig,
        handoff_timeout: Option<std::time::Duration>,
        handoff_delivery: Option<Arc<dyn boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery>>,
        chat_delivery_timeout: Option<std::time::Duration>,
        tmux_override: Option<boss_tmux::Tmux>,
        working_directory_override: Option<PathBuf>,
        usage_recorder: Option<Arc<boss_engine_runtime::coordinator_usage::CoordinatorUsageRecorder>>,
    ) -> Self {
        Self::builder()
            .model(work.coordinator_model.clone())
            .maybe_model_env_override(work.coordinator_model_env_override.clone())
            .maybe_acp_adapter_cmd(work.coordinator_acp_adapter_cmd.clone())
            .maybe_handoff_timeout(handoff_timeout)
            .maybe_handoff_delivery(handoff_delivery)
            .maybe_chat_delivery_timeout(chat_delivery_timeout)
            .maybe_tmux_override(tmux_override)
            .maybe_working_directory_override(working_directory_override)
            .maybe_usage_recorder(usage_recorder)
            .maybe_fixture(CoordinatorFixture::for_socket(work.frontend_socket_path.as_deref()))
            .build()
    }

    /// The engine socket the coordinator session must export as
    /// `BOSS_SOCKET_PATH`: `Some` only for a non-production engine.
    pub(super) fn engine_socket(&self) -> Option<&Path> {
        self.fixture.as_ref().map(|fixture| fixture.socket_path.as_path())
    }

    /// The prepared coordinator session directory: the test override, else the
    /// fixture directory beside a non-production engine's state (created if
    /// missing so an engine-only fixture can still start a coordinator), else
    /// the production directory under Application Support.
    pub(super) fn session_directory(&self) -> anyhow::Result<PathBuf> {
        let directory = self.resolved_session_directory()?;
        if self.working_directory_override.is_none() && self.fixture.is_some() {
            std::fs::create_dir_all(&directory)
                .with_context(|| format!("create fixture coordinator session directory {}", directory.display()))?;
        }
        Ok(directory)
    }

    /// The directory [`Self::session_directory`] resolves to, without creating
    /// anything. Read paths (usage capture) use this so they can never disagree
    /// with the directory the coordinator was launched in.
    pub(super) fn resolved_session_directory(&self) -> anyhow::Result<PathBuf> {
        match (&self.working_directory_override, &self.fixture) {
            (Some(path), _) => Ok(path.clone()),
            (None, Some(fixture)) => Ok(fixture.session_directory.clone()),
            (None, None) => boss_engine_runtime::coordinator_tmux::coordinator_working_directory(),
        }
    }
}
