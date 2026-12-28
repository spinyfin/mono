//! App-only coordinator-chat RPC, multi-instance [`CoordinatorRegistry`], and
//! `main` `coordinator.chat` topic forwarding.
//!
//! The conversation operations are served by the live [`ChatService`] instances
//! in `boss_engine_coordinator_chat`; this module owns the `ServerState` registry
//! holding `main` plus lazy per-device `device:<device_id>` ACP instances (gated
//! by `remote_coordinator_instances`, with quiet secondary instances reaped by
//! the `client_api_limits` idle sweep), forwards `main`'s [`ChatPush`] events and fatal
//! status transitions onto [`TOPIC_COORDINATOR_CHAT`], records startup/runtime
//! failure reasons per instance, and maps service answers onto the app protocol.
//!
//! The session check below is the authoritative app-only gate. The request
//! contract only excludes worker and progression tiers (as for
//! `RecreateCoordinator`), and it applies only when worker RPC tiering is on,
//! so this check must not rely on it.

use super::*;
use boss_engine_coordinator_chat::{ChatBackend, ChatError, ChatService, ConnectionStatus};
use boss_engine_runtime::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatReplacementCause};
use boss_engine_runtime::coordinator_tmux::{CoordinatorInstanceId, CoordinatorInstancePaths, InstanceSlot};
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatAuthState, CoordinatorChatConnectionPhase, CoordinatorChatConnectionState,
    CoordinatorChatOutcome, CoordinatorChatTopicUpdate, CoordinatorRecreateReason, TOPIC_COORDINATOR_CHAT,
    TopicEventPayload,
};
use boss_work_db::MAIN_COORDINATOR_INSTANCE_ID;
use std::path::PathBuf;

pub(super) mod clear;

/// Values a `CoordinatorSpawn` borrows that are computed per launch.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct CoordinatorSpawnInputs {
    chat_ctx: ChatLaunchContext,
    claude_home_override: Option<PathBuf>,
    launch_experiments: crate::app::sessions::CoordinatorLaunchExperiments,
    desired_model: String,
    desired_effort: String,
    backend: CoordinatorBackend,
    engine_prompt_render: bool,
}

/// Answer while there is no chat service and no recorded startup/runtime error.
const NOT_RUNNING: &str = "the chat backend is not running";

/// Typed failures the gRPC adapter maps to FAILED_PRECONDITION or INVALID_ARGUMENT.
/// Everything else becomes INTERNAL with the chain logged, not sent to the client.
#[derive(Debug, thiserror::Error)]
pub(super) enum CoordinatorInstanceError {
    #[error("expected_generation_id {expected:?} does not match live generation {current:?}")]
    StaleGeneration { expected: String, current: String },
    #[error("remote coordinator instances are disabled by feature flag `{flag}`")]
    RemoteInstancesDisabled { flag: &'static str },
    #[error("{0}")]
    InvalidArgument(String),
    #[error("paired device is revoked or unknown")]
    DeviceRevoked,
    #[error("a coordinator reset is already in progress")]
    ResetInProgress,
    #[error("the coordinator session changed during the replacement; refresh and retry")]
    SessionChanged,
    #[error("the coordinator session or its settings are busy; retry the request")]
    ReplacementBusy,
}

enum CoordinatorInstanceLifecycle {
    Ensure,
    Recreate { spawn_token: String, without_handoff: bool },
}

/// Live state for one interactive coordinator instance (`main` or `device:<id>`).
#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatSlot {
    /// Active RPC backend (`Arc<ChatService>` in production, or a test double).
    pub backend: Option<Arc<dyn ChatBackend>>,
    /// Concrete `ChatService` handle when owned by the coordinator lifecycle.
    pub live_service: Option<ChatService>,
    /// Detached tmux pane PID for secondary instances (`main` keeps its PID in
    /// `ServerState::boss_pid`).
    pub(super) pane_pid: Option<libc::pid_t>,
    /// Background task forwarding `ChatService::subscribe()` and stop events
    /// onto `TOPIC_COORDINATOR_CHAT` (and archiving history stamped with `instance_id`).
    pub forwarder: Option<tokio::task::JoinHandle<()>>,
    pub history_worker: Option<tokio::task::JoinHandle<()>>,
    /// Latest startup, preflight, ACP initialization, login, or runtime failure
    /// reason. Surfaced on `BackendNotRunning { reason }` while no service is
    /// running and cleared when a healthy service is installed or switched back
    /// to the terminal backend.
    pub failure_reason: Option<String>,
    /// Test-only overrides merged into `coordinator_chat_launch_context`.
    pub test_launch_overrides: Option<ChatLaunchContext>,
    /// Test-only Claude config home override for memory-symlink tests.
    pub test_claude_home_override: Option<PathBuf>,
    /// Product selected in the app at `CoordinatorChatOperation::Send` time,
    /// keyed by `client_message_id`, for live history attribution.
    #[builder(skip)]
    pub(crate) send_products: super::coordinator_history::SendAttributionTracker,
    /// Test-only transcript source overrides for startup history import tests.
    pub test_history_import_override: Option<super::coordinator_history::HistoryImportSourceOverrides>,
}

/// Registry of every interactive coordinator instance's [`CoordinatorChatSlot`].
pub type CoordinatorRegistry = boss_engine_runtime::coordinator_tmux::CoordinatorRegistry<CoordinatorChatSlot>;

impl InstanceSlot for CoordinatorChatSlot {
    fn pane_pid(&self) -> Option<libc::pid_t> {
        self.pane_pid
    }

    fn set_pane_pid(&mut self, pid: Option<libc::pid_t>) {
        self.pane_pid = pid;
    }
}

struct LiveChatHandles {
    service: Option<ChatService>,
    forwarder: Option<tokio::task::JoinHandle<()>>,
    history_worker: Option<tokio::task::JoinHandle<()>>,
}

/// Detach every instance's live chat handles for engine shutdown.
fn take_all_live(registry: &mut CoordinatorRegistry) -> Vec<LiveChatHandles> {
    registry
        .slots_mut()
        .map(|slot| {
            slot.backend = None;
            slot.pane_pid = None;
            LiveChatHandles {
                service: slot.live_service.take(),
                forwarder: slot.forwarder.take(),
                history_worker: slot.history_worker.take(),
            }
        })
        .collect()
}

/// Snapshot summary of one coordinator instance tracked by [`CoordinatorRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct CoordinatorInstanceSummary {
    pub(super) instance_id: String,
    pub(super) session_name: String,
    pub(super) has_live_chat: bool,
    pub(super) generation_id: Option<String>,
    pub(super) pane_pid: Option<libc::pid_t>,
    pub(super) failure_reason: Option<String>,
}

struct AppChatReplacementObserver {
    state: std::sync::Weak<ServerState>,
    instance_id: String,
}

#[async_trait::async_trait]
impl boss_engine_runtime::coordinator_tmux::chat_backend::ChatReplacementObserver for AppChatReplacementObserver {
    async fn replacing(&self, cause: ChatReplacementCause) {
        if let Some(state) = self.state.upgrade() {
            match cause.published_failure() {
                Some((reason, auth_state)) => {
                    state
                        .record_coordinator_chat_failure_for_instance(&self.instance_id, reason, auth_state)
                        .await;
                }
                None => {
                    state
                        .abort_coordinator_chat_replacement_without_failure_for_instance(&self.instance_id)
                        .await;
                }
            }
        }
    }
}

impl ServerState {
    pub(super) fn coordinator_state_root(&self) -> Option<PathBuf> {
        self.tmux
            .socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| {
                self.work_db
                    .path()
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
            })
    }

    pub(super) fn coordinator_instance_lock(&self, instance_id: &str) -> Arc<Mutex<()>> {
        if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
            self.coordinator.tmux_lock.clone()
        } else {
            self.coordinator
                .chat
                .lock()
                .expect("coordinator_chat lock")
                .instance_lock(instance_id)
        }
    }

    pub(super) fn coordinator_instance_paths(
        &self,
        instance_id: &CoordinatorInstanceId,
    ) -> anyhow::Result<CoordinatorInstancePaths> {
        let main_dir = self.coordinator.resolved_session_directory()?;
        let state_root = self
            .coordinator_state_root()
            .ok_or_else(|| anyhow::anyhow!("cannot determine state root for coordinator instance paths"))?;
        Ok(instance_id.resolve_paths(&state_root, &main_dir))
    }

    /// Resolve the effective instance for a remote client request. When the
    /// default-on `remote_coordinator_instances` kill switch is turned off,
    /// remote requests route to `main` instead of spawning `device:<id>`.
    pub(super) fn resolve_remote_coordinator_instance(
        &self,
        requested: &CoordinatorInstanceId,
    ) -> CoordinatorInstanceId {
        if requested.is_main()
            || self
                .feature_flags
                .is_enabled(boss_feature_flags::REMOTE_COORDINATOR_INSTANCES_FLAG)
        {
            requested.clone()
        } else {
            CoordinatorInstanceId::Main
        }
    }

    pub(super) fn set_secondary_coordinator_pid(&self, instance_id: &str, pid: Option<libc::pid_t>) {
        if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
            match pid {
                Some(pid) => self.set_boss_pid(pid),
                None => self.clear_boss_pid(),
            }
            return;
        }
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .set_pane_pid(instance_id, pid);
    }

    /// Return the PID of every live interactive coordinator instance (`main`
    /// plus all active secondary `device:<id>` instances).
    pub(super) fn all_coordinator_pids(&self) -> Vec<libc::pid_t> {
        let mut pids: Vec<libc::pid_t> = self.current_boss_pid().into_iter().collect();
        let secondary = self
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .secondary_pane_pids();
        for (_, pid) in secondary {
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        pids
    }

    /// Identify which registered interactive coordinator instance owns
    /// `peer_pid` (returning `None` for workers, progression agents,
    /// background coordinators, and non-coordinator callers). Snapshots PIDs
    /// before walking ancestry upward so no mutex is held during `proc_pidinfo`
    /// and the nearest matching instance ancestor wins if one PID happens to
    /// descend from another (as in unit tests).
    pub(super) fn coordinator_instance_for_pid(&self, peer_pid: Option<libc::pid_t>) -> Option<String> {
        let mut current = peer_pid?;
        let main_pid = self.current_boss_pid();
        let secondary = self
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .secondary_pane_pids();
        let mut visited = Vec::new();
        for _ in 0..32 {
            if current <= 0 || visited.contains(&current) {
                break;
            }
            if let Some((instance_id, _)) = secondary.iter().find(|(_, pid)| *pid == current) {
                return Some(instance_id.clone());
            }
            if main_pid == Some(current) {
                return Some(MAIN_COORDINATOR_INSTANCE_ID.to_owned());
            }
            visited.push(current);
            match boss_engine_runtime::worker_registry::parent_pid(current) {
                Ok(Some(parent)) if parent != current => current = parent,
                _ => break,
            }
        }
        None
    }

    /// Refresh pane PIDs for any persisted secondary `device:<id>` instances
    /// whose detached tmux sessions are still alive, preserving their
    /// `PeerClass::Coordinator` trust root across engine restarts. An instance
    /// with no record or a dead pane loses its registered PID. Each instance is
    /// read and updated under its lifecycle lock, so a concurrent stop cannot
    /// have its cleared PID registered again.
    pub(super) async fn refresh_secondary_coordinator_pids(&self, tmux: &boss_tmux::Tmux) {
        for summary in self.list_coordinator_instances() {
            if summary.instance_id == MAIN_COORDINATOR_INSTANCE_ID {
                continue;
            }
            let lock = self.coordinator_instance_lock(&summary.instance_id);
            let _guard = lock.lock().await;
            let pid = match self.work_db.coordinator_tmux_record_for_instance(&summary.instance_id) {
                Ok(Some(record)) => boss_engine_runtime::coordinator_tmux::live_pane_pid(tmux, &record)
                    .await
                    .ok(),
                Ok(None) | Err(_) => None,
            };
            self.set_secondary_coordinator_pid(&summary.instance_id, pid);
        }
    }

    /// Lazily create or adopt a coordinator instance. Secondary `device:<id>`
    /// instances always run on `CoordinatorBackend::Chat` and are gated by
    /// `remote_coordinator_instances`. Quiet secondary instances are reaped by
    /// the idle sweep when `client_api_limits` is on.
    pub(super) async fn ensure_coordinator_instance(
        self: &Arc<Self>,
        instance_id: &CoordinatorInstanceId,
    ) -> anyhow::Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        let id_str = instance_id.as_id_string();
        self.require_remote_instances_enabled(instance_id)?;
        let tmux = self.preflight_tmux()?;
        let paths = self.coordinator_instance_paths(instance_id)?;
        let lock = self.coordinator_instance_lock(&id_str);
        let guard = lock.lock().await;
        self.run_coordinator_instance_lifecycle(
            instance_id,
            &id_str,
            &tmux,
            &paths,
            CoordinatorInstanceLifecycle::Ensure,
            &guard,
        )
        .await
    }

    fn require_remote_instances_enabled(&self, instance_id: &CoordinatorInstanceId) -> anyhow::Result<()> {
        if instance_id.is_main()
            || self
                .feature_flags
                .is_enabled(boss_feature_flags::REMOTE_COORDINATOR_INSTANCES_FLAG)
        {
            return Ok(());
        }
        Err(CoordinatorInstanceError::RemoteInstancesDisabled {
            flag: boss_feature_flags::REMOTE_COORDINATOR_INSTANCES_FLAG,
        }
        .into())
    }

    /// Re-check pairing inside the instance lock so a request that passed auth
    /// before RevokePairedDevice cannot respawn a revoked device coordinator.
    fn require_active_paired_device(&self, instance_id: &CoordinatorInstanceId) -> anyhow::Result<()> {
        let CoordinatorInstanceId::Device(device_id) = instance_id else {
            return Ok(());
        };
        match self.work_db.get_paired_client(device_id)? {
            Some(client) if client.revoked_at.is_none() => Ok(()),
            _ => Err(CoordinatorInstanceError::DeviceRevoked.into()),
        }
    }

    #[doc(alias = "fixture_control")]
    pub(super) fn ensure_coordinator_session_directory_for_instance(
        self: &Arc<Self>,
        instance_id: &CoordinatorInstanceId,
        tmux: &boss_tmux::Tmux,
        guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<PathBuf> {
        let id_str = instance_id.as_id_string().to_owned();
        let paths = self.coordinator_instance_paths(instance_id)?;
        let inputs = self.coordinator_spawn_inputs(instance_id, &id_str, &paths, guard);
        self.coordinator_spawn(&inputs, &id_str, tmux, &paths)
            .ensure_session_directory()?;
        Ok(paths.working_directory)
    }

    fn coordinator_spawn_inputs(
        self: &Arc<Self>,
        instance_id: &CoordinatorInstanceId,
        id_str: &str,
        paths: &CoordinatorInstancePaths,
        guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> CoordinatorSpawnInputs {
        CoordinatorSpawnInputs::builder()
            .chat_ctx(self.coordinator_chat_launch_context_for_instance(id_str, guard, paths))
            .maybe_claude_home_override(self.coordinator_claude_home_override(id_str))
            .launch_experiments(crate::app::sessions::coordinator_launch_experiments(
                &self.feature_flags,
            ))
            .desired_model(self.effective_coordinator_model())
            .desired_effort(self.effective_coordinator_effort())
            .backend(self.coordinator_backend_for_instance(instance_id))
            .engine_prompt_render(self.coordinator_engine_prompt_render(instance_id))
            .build()
    }

    /// The one place an instance's [`CoordinatorSpawn`] is assembled.
    ///
    /// [`CoordinatorSpawn`]: boss_engine_runtime::coordinator_tmux::CoordinatorSpawn
    fn coordinator_spawn<'a>(
        &'a self,
        inputs: &'a CoordinatorSpawnInputs,
        id_str: &'a str,
        tmux: &'a boss_tmux::Tmux,
        paths: &'a CoordinatorInstancePaths,
    ) -> boss_engine_runtime::coordinator_tmux::CoordinatorSpawn<'a> {
        boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
            .work_db(self.work_db.as_ref())
            .tmux(tmux)
            .create_tmux(tmux)
            .instance_id(id_str)
            .session_name(&paths.session_name)
            .model(&inputs.desired_model)
            .effort(&inputs.desired_effort)
            .working_directory(&paths.working_directory)
            .main_working_directory(&paths.main_working_directory)
            .maybe_claude_home_override(inputs.claude_home_override.as_deref())
            .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
            .design_docs(&self.design_docs)
            .maybe_engine_socket_path(self.coordinator_engine_socket())
            .maybe_app_pid(self.current_app_pid())
            .experiment_arms(inputs.launch_experiments.experiment_arms.as_str())
            .maybe_auto_compact_window(inputs.launch_experiments.auto_compact_window)
            .backend(inputs.backend)
            .chat(&inputs.chat_ctx)
            .engine_prompt_render(inputs.engine_prompt_render)
            .direct_developer_mode(self.settings.is_enabled("coordinator.direct_developer_mode"))
            .structured_handoff_enabled(
                self.feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
            )
            .build()
    }

    fn coordinator_claude_home_override(&self, id_str: &str) -> Option<PathBuf> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(id_str)
            .and_then(|slot| slot.test_claude_home_override.clone())
    }

    fn coordinator_backend_for_instance(&self, instance_id: &CoordinatorInstanceId) -> CoordinatorBackend {
        if instance_id.is_main() {
            self.coordinator_desired_backend()
        } else {
            CoordinatorBackend::Chat
        }
    }

    fn coordinator_engine_prompt_render(&self, instance_id: &CoordinatorInstanceId) -> bool {
        if instance_id.is_main() {
            self.feature_flags
                .is_enabled(boss_feature_flags::ENGINE_COORDINATOR_PROMPT_RENDER_FLAG)
        } else {
            true
        }
    }

    async fn run_coordinator_instance_lifecycle(
        self: &Arc<Self>,
        instance_id: &CoordinatorInstanceId,
        id_str: &str,
        tmux: &boss_tmux::Tmux,
        paths: &boss_engine_runtime::coordinator_tmux::CoordinatorInstancePaths,
        lifecycle: CoordinatorInstanceLifecycle,
        guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        self.require_active_paired_device(instance_id)?;
        let inputs = self.coordinator_spawn_inputs(instance_id, id_str, paths, guard);
        let spawn = self.coordinator_spawn(&inputs, id_str, tmux, paths);
        let outcome = match &lifecycle {
            CoordinatorInstanceLifecycle::Ensure => {
                boss_engine_runtime::coordinator_tmux::ensure_for_attach_with_chat(&spawn).await
            }
            CoordinatorInstanceLifecycle::Recreate {
                spawn_token,
                without_handoff,
            } => {
                boss_engine_runtime::coordinator_tmux::recreate_after_confirmation_with_chat(
                    &spawn,
                    spawn_token,
                    CoordinatorRecreateReason::OperatorReset,
                    // The audit start reason records whether notes were saved.
                    *without_handoff,
                )
                .await
            }
        };
        match outcome {
            Ok(outcome) => {
                let pane_pid = if instance_id.is_main() {
                    boss_engine_runtime::coordinator_tmux::pane_pid(tmux, &outcome.record).await
                } else {
                    boss_engine_runtime::coordinator_tmux::live_pane_pid(tmux, &outcome.record).await
                };
                match pane_pid {
                    Ok(pid) => self.set_secondary_coordinator_pid(id_str, Some(pid)),
                    Err(error) => {
                        self.set_secondary_coordinator_pid(id_str, None);
                        tracing::warn!(instance_id = %id_str, %error, "could not refresh coordinator instance pane pid");
                    }
                }
                match outcome.chat_service.clone() {
                    Some(service) => {
                        self.install_coordinator_chat_service_for_instance(id_str, service, guard)
                            .await;
                    }
                    None => self.clear_coordinator_chat_service_for_instance(id_str).await,
                }
                Ok(outcome)
            }
            Err(error) => {
                if inputs.backend == CoordinatorBackend::Chat {
                    self.record_coordinator_chat_failure_for_instance(
                        id_str,
                        format!("{error:#}"),
                        boss_engine_runtime::coordinator_tmux::chat_backend::failure_auth_state(&error),
                    )
                    .await;
                }
                Err(error)
            }
        }
    }

    /// Tear down a live coordinator instance (e.g. when a paired device is
    /// revoked): shuts down its `ChatService`, clears its registered PID, and
    /// kills its verified tmux session.
    pub(super) async fn stop_coordinator_instance(&self, instance_id: &CoordinatorInstanceId) -> anyhow::Result<()> {
        let id_str = instance_id.as_id_string();
        let lock = self.coordinator_instance_lock(&id_str);
        let _guard = lock.lock().await;
        self.stop_coordinator_instance_locked(instance_id, &id_str).await
    }

    pub(super) async fn stop_coordinator_instance_locked(
        &self,
        instance_id: &CoordinatorInstanceId,
        id_str: &str,
    ) -> anyhow::Result<()> {
        self.stop_coordinator_instance_locked_inner(instance_id, id_str, false)
            .await
    }

    /// Idle-reap teardown. The DB record is deliberately retained so the next
    /// `EnsureInstance` can identify the previous generation and deliver the
    /// handoff that generation wrote before stopping.
    pub(super) async fn reap_coordinator_instance_locked(
        &self,
        instance_id: &CoordinatorInstanceId,
        id_str: &str,
    ) -> anyhow::Result<()> {
        self.stop_coordinator_instance_locked_inner(instance_id, id_str, true)
            .await
    }

    async fn stop_coordinator_instance_locked_inner(
        &self,
        instance_id: &CoordinatorInstanceId,
        id_str: &str,
        preserve_secondary_record: bool,
    ) -> anyhow::Result<()> {
        // Detach the live ChatService and clear the secondary pane PID before
        // fallible tmux teardown so explicit stop / revocation revokes
        // coordinator authority immediately even when tmux is unavailable.
        // Callers that want to abort before detaching (such as the idle reaper)
        // must preflight the DB record and tmux first.
        let revoking = !preserve_secondary_record && self.require_active_paired_device(instance_id).is_err();
        let interrupted = match revoking {
            true => super::coordinator_handoff::working_notes::interrupted_work_summary(self, id_str).await,
            false => None,
        };
        self.clear_coordinator_chat_service_for_instance(id_str).await;
        self.set_secondary_coordinator_pid(id_str, None);
        if revoking {
            super::coordinator_handoff::working_notes::hand_over_revoked_notes(self, id_str, interrupted.as_deref());
        }
        let Some(record) = self.work_db.coordinator_tmux_record_for_instance(id_str)? else {
            return Ok(());
        };
        let tmux = self
            .preflight_tmux()
            .map_err(|error| anyhow::anyhow!("cannot stop coordinator instance {id_str}: {error}"))?;
        tmux.kill_session_verified(&record.session_name, &record.spawn_token)
            .await
            .map_err(|err| anyhow::anyhow!("cannot kill coordinator instance {id_str} tmux session: {err}"))?;
        // Capture the outgoing instance's final turns before clearing its
        // registry slot, so usage written since the last refresh is not lost.
        self.sync_coordinator_usage_best_effort(None).await;
        if !instance_id.is_main() {
            if preserve_secondary_record {
                self.work_db
                    .mark_coordinator_idle_reaped_for_instance(id_str)
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "killed coordinator instance {id_str} but failed to record idle-reap start reason: {err:#}"
                        )
                    })?;
            } else {
                self.work_db
                    .clear_coordinator_instance_metadata(id_str)
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "killed coordinator instance {id_str} but failed to clear its metadata: {err:#}"
                        )
                    })?;
            }
            self.coordinator
                .chat
                .lock()
                .expect("coordinator_chat lock")
                .remove_secondary(id_str);
        }
        Ok(())
    }

    /// Compare-and-swap recreate: refuse a stale `expected_generation_id`.
    /// `main` goes through the confirmed handoff replacement so unsaved context
    /// is written and the audit reason is an explicit operator reset; with
    /// `coordinator_recreate_handoff` off it is stopped and ensured instead.
    /// Device instances use the spawn-token recreate path, after a bounded wait
    /// for their working notes when `coordinator_structured_handoff` is on.
    pub(super) async fn recreate_coordinator_instance(
        self: &Arc<Self>,
        instance_id: &CoordinatorInstanceId,
        expected_generation_id: &str,
    ) -> anyhow::Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        let id_str = instance_id.as_id_string();
        self.require_remote_instances_enabled(instance_id)?;
        let program = match &*self
            .tmux
            .preflight
            .read()
            .map_err(|_| anyhow::anyhow!("tmux preflight lock poisoned"))?
        {
            boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready { program, .. }
            | boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown { program } => program.clone(),
            boss_engine_runtime::tmux_preflight::TmuxPreflight::Unavailable { reason } => {
                anyhow::bail!("tmux is unavailable: {reason}")
            }
        };
        let tmux = self.tmux_from_program(program)?;
        let paths = self.coordinator_instance_paths(instance_id)?;
        let lock = self.coordinator_instance_lock(&id_str);
        let guard = lock.lock().await;
        let current = self
            .live_coordinator_chat_service_for_instance(&id_str)
            .map(|service| service.generation_id().to_owned())
            .unwrap_or_default();
        if current != expected_generation_id {
            return Err(CoordinatorInstanceError::StaleGeneration {
                expected: expected_generation_id.to_owned(),
                current,
            }
            .into());
        }
        if instance_id.is_main() {
            if !self
                .feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_RECREATE_HANDOFF_FLAG)
            {
                self.stop_coordinator_instance_locked(instance_id, &id_str).await?;
                return self
                    .run_coordinator_instance_lifecycle(
                        instance_id,
                        &id_str,
                        &tmux,
                        &paths,
                        CoordinatorInstanceLifecycle::Ensure,
                        &guard,
                    )
                    .await;
            }
            let Some(record) = self.work_db.coordinator_tmux_record()? else {
                return self
                    .run_coordinator_instance_lifecycle(
                        instance_id,
                        &id_str,
                        &tmux,
                        &paths,
                        CoordinatorInstanceLifecycle::Ensure,
                        &guard,
                    )
                    .await;
            };
            // The replacement takes the instance lock itself.
            drop(guard);
            return self.spawn_main_operator_replacement(tmux, record.spawn_token).await;
        }
        let record = self.work_db.coordinator_tmux_record_for_instance(&id_str)?;
        let structured = self
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG);
        let (lifecycle, guard, frozen) = match record {
            Some(record) if structured => {
                drop(guard);
                let prepared = super::coordinator_handoff::working_notes::prepare_device_recreate(
                    self,
                    &lock,
                    &tmux,
                    &paths.working_directory,
                    &id_str,
                    &record,
                    expected_generation_id,
                )
                .await?;
                let lifecycle = CoordinatorInstanceLifecycle::Recreate {
                    spawn_token: record.spawn_token,
                    without_handoff: prepared.without_handoff,
                };
                (lifecycle, prepared.guard, prepared.frozen)
            }
            Some(record) => {
                let lifecycle = CoordinatorInstanceLifecycle::Recreate {
                    spawn_token: record.spawn_token,
                    without_handoff: true,
                };
                (lifecycle, guard, None)
            }
            None => (CoordinatorInstanceLifecycle::Ensure, guard, None),
        };
        let outcome = self
            .run_coordinator_instance_lifecycle(instance_id, &id_str, &tmux, &paths, lifecycle, &guard)
            .await;
        if outcome.is_err()
            && let Some(service) = frozen
        {
            service.unfreeze().await;
        }
        outcome
    }

    /// Live and persisted coordinator instances known to this engine.
    pub(super) fn list_coordinator_instances(&self) -> Vec<CoordinatorInstanceSummary> {
        let mut ids = std::collections::BTreeSet::new();
        ids.insert(MAIN_COORDINATOR_INSTANCE_ID.to_owned());
        if let Ok(persisted) = self.work_db.list_coordinator_instance_ids() {
            ids.extend(persisted);
        }
        let main_pid = self.current_boss_pid();
        let registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
        for id in registry.instance_ids() {
            ids.insert(id);
        }
        ids.into_iter()
            .map(|instance_id| {
                let slot = registry.slot(&instance_id);
                let session_name = CoordinatorInstanceId::parse(&instance_id)
                    .map(|id| id.session_name())
                    .unwrap_or_else(|_| instance_id.clone());
                let pane_pid = if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
                    main_pid
                } else {
                    slot.and_then(|s| s.pane_pid)
                };
                CoordinatorInstanceSummary::builder()
                    .has_live_chat(slot.is_some_and(|s| s.live_service.is_some()))
                    .maybe_generation_id(
                        slot.and_then(|s| s.live_service.as_ref())
                            .map(|svc| svc.generation_id().to_owned()),
                    )
                    .maybe_pane_pid(pane_pid)
                    .maybe_failure_reason(slot.and_then(|s| s.failure_reason.clone()))
                    .instance_id(instance_id)
                    .session_name(session_name)
                    .build()
            })
            .collect()
    }

    async fn drain_history_worker_for_instance(&self, instance_id: &str) {
        let worker = self
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot_mut(instance_id)
            .history_worker
            .take();
        if let Some(worker) = worker {
            let _ = worker.await;
        }
    }

    /// The running `main` coordinator chat service, if there is one.
    pub(super) fn coordinator_chat(&self) -> Option<Arc<dyn ChatBackend>> {
        self.coordinator_chat_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub(super) fn coordinator_chat_for_instance(&self, instance_id: &str) -> Option<Arc<dyn ChatBackend>> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(instance_id)
            .and_then(|slot| slot.backend.clone())
    }

    /// The generation store root for the `main` interactive coordinator chat backend.
    pub(super) fn coordinator_chat_store_root(&self) -> Option<PathBuf> {
        self.coordinator_chat_store_root_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub(super) fn coordinator_chat_store_root_for_instance(&self, instance_id: &str) -> Option<PathBuf> {
        if let Some(root) = self
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(instance_id)
            .and_then(|slot| slot.test_launch_overrides.as_ref())
            .and_then(|overrides| overrides.generation_store_root_override.clone())
        {
            return Some(root);
        }
        if instance_id != MAIN_COORDINATOR_INSTANCE_ID {
            let parsed = CoordinatorInstanceId::parse(instance_id).ok()?;
            return self
                .coordinator_instance_paths(&parsed)
                .ok()
                .and_then(|paths| paths.generation_store_root);
        }
        boss_engine_runtime::coordinator_tmux::chat_backend::chat_generation_store_root(&self.tmux.socket_path).ok()
    }

    /// The currently attached live `main` [`ChatService`], if the coordinator runs on
    /// the chat backend.
    pub(super) fn live_coordinator_chat_service(&self) -> Option<ChatService> {
        self.live_coordinator_chat_service_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub(super) fn live_coordinator_chat_service_for_instance(&self, instance_id: &str) -> Option<ChatService> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(instance_id)
            .and_then(|slot| slot.live_service.clone())
    }

    /// Makes `backend` the chat service the `CoordinatorChat` RPC talks to.
    #[doc(alias = "fixture_control")]
    pub(super) fn set_coordinator_chat(&self, backend: Option<Arc<dyn ChatBackend>>) {
        let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
        let slot = registry.main_mut();
        slot.backend = backend;
        slot.live_service = None;
        slot.failure_reason = None;
        if let Some(handle) = slot.forwarder.take() {
            handle.abort();
        }
    }

    /// Installs a live [`ChatService`] directly for reset/handoff tests without
    /// spawning the topic forwarder.
    #[doc(alias = "fixture_control")]
    pub(super) fn set_live_coordinator_chat_service(&self, service: Option<ChatService>) {
        self.set_live_coordinator_chat_service_for_instance(MAIN_COORDINATOR_INSTANCE_ID, service);
    }

    #[doc(alias = "fixture_control")]
    pub(super) fn set_live_coordinator_chat_service_for_instance(
        &self,
        instance_id: &str,
        service: Option<ChatService>,
    ) {
        let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
        let slot = registry.slot_mut(instance_id);
        slot.backend = service
            .as_ref()
            .map(|svc| Arc::new(svc.clone()) as Arc<dyn ChatBackend>);
        slot.live_service = service;
        slot.failure_reason = None;
    }

    /// Per-instance form of [`Self::set_test_chat_launch_overrides`], which also
    /// pins the Claude config home used for the shared-memory symlink.
    #[doc(alias = "fixture_control")]
    pub(super) fn set_test_instance_launch_overrides(
        &self,
        instance_id: &str,
        overrides: ChatLaunchContext,
        claude_home: PathBuf,
    ) {
        let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
        let slot = registry.slot_mut(instance_id);
        slot.test_launch_overrides = Some(overrides);
        slot.test_claude_home_override = Some(claude_home);
    }

    /// Overrides chat launch settings (preflight, host socket, generation store)
    /// for in-process chat lifecycle tests.
    #[doc(alias = "fixture_control")]
    pub(super) fn set_test_chat_launch_overrides(&self, overrides: Option<ChatLaunchContext>) {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .main_mut()
            .test_launch_overrides = overrides;
    }

    /// Backend selected for the next freshly created `main` coordinator session.
    pub(super) fn coordinator_desired_backend(&self) -> CoordinatorBackend {
        if self
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_NATIVE_CHAT_FLAG)
        {
            CoordinatorBackend::Chat
        } else {
            CoordinatorBackend::Terminal
        }
    }

    /// Build the [`ChatLaunchContext`] for the current `main` coordinator lifecycle
    /// pass (adapter command from config + any currently attached live service).
    pub(super) fn coordinator_chat_launch_context(
        self: &Arc<Self>,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> ChatLaunchContext {
        let paths = self
            .coordinator_instance_paths(&CoordinatorInstanceId::Main)
            .unwrap_or_else(|_| {
                CoordinatorInstancePaths::builder()
                    .instance_id(CoordinatorInstanceId::Main)
                    .session_name(boss_engine_runtime::coordinator_tmux::COORDINATOR_SESSION_NAME)
                    .working_directory(
                        self.coordinator
                            .resolved_session_directory()
                            .unwrap_or_else(|_| PathBuf::from("/tmp")),
                    )
                    .main_working_directory(
                        self.coordinator
                            .resolved_session_directory()
                            .unwrap_or_else(|_| PathBuf::from("/tmp")),
                    )
                    .build()
            });
        self.coordinator_chat_launch_context_for_instance(MAIN_COORDINATOR_INSTANCE_ID, lifecycle_guard, &paths)
    }

    pub(super) fn coordinator_chat_launch_context_for_instance(
        self: &Arc<Self>,
        instance_id: &str,
        _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
        instance_paths: &CoordinatorInstancePaths,
    ) -> ChatLaunchContext {
        let (live_service, test_overrides) = {
            let registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let slot = registry.slot(instance_id);
            let overrides = slot.and_then(|s| s.test_launch_overrides.clone());
            (slot.and_then(|s| s.live_service.clone()), overrides)
        };
        let pending_auth = self.coordinator.authorization_delivery_pending.clone();
        let pending_instance_id = instance_id.to_owned();
        let is_authorization_pending: boss_engine_runtime::coordinator_tmux::chat_delivery::AuthorizationPendingChecker =
            Arc::new(move |id, spawn_token| {
                super::coordinator_handoff::is_authorization_pending_for(
                    &pending_auth,
                    &pending_instance_id,
                    id,
                    spawn_token,
                )
            });
        let mut ctx = ChatLaunchContext::builder()
            .driver(self.effective_coordinator_driver())
            .codex_inline_handoff_write(
                self.feature_flags
                    .is_enabled(boss_feature_flags::CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG),
            )
            .codex_routine_access(
                self.feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_CODEX_ROUTINE_ACCESS_FLAG),
            )
            .codex_auto_review(
                self.feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG),
            )
            .maybe_adapter_cmd(self.coordinator.acp_adapter_cmd.clone())
            .maybe_host_socket_path_override(instance_paths.host_socket_path.clone())
            .maybe_generation_store_root_override(instance_paths.generation_store_root.clone())
            .maybe_live_service(live_service)
            .history_import_barrier(self.coordinator.history_import_lock.clone())
            .launch_ahead_of_history_import(
                self.feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_LAUNCH_AHEAD_OF_HISTORY_IMPORT_FLAG),
            )
            .replacement_observer(Arc::new(AppChatReplacementObserver {
                state: Arc::downgrade(self),
                instance_id: instance_id.to_owned(),
            }))
            .is_authorization_pending(is_authorization_pending)
            .build();
        if let Some(overrides) = test_overrides {
            if overrides.driver != boss_work_db::CoordinatorDriver::Claude {
                ctx.driver = overrides.driver;
            }
            ctx.codex_runtime = overrides.codex_runtime;
            ctx.adapter_cmd = overrides.adapter_cmd.or(ctx.adapter_cmd);
            ctx.host_socket_path_override = overrides.host_socket_path_override.or(ctx.host_socket_path_override);
            ctx.generation_store_root_override = overrides
                .generation_store_root_override
                .or(ctx.generation_store_root_override);
            ctx.preflight_override = overrides.preflight_override;
            ctx.service_tuning = overrides.service_tuning;
            ctx.setup_timeout = overrides.setup_timeout;
            ctx.service_live_timeout = overrides.service_live_timeout;
        }
        let flags = self.feature_flags.clone();
        ctx.service_tuning.withdrawal_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_MESSAGE_WITHDRAWAL_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.steering_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_CODEX_STEERING_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.cancellation_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_TURN_CANCELLATION_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.shutdown_takeover_drain_gate =
            boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
                flags.is_enabled(boss_feature_flags::COORDINATOR_SHUTDOWN_TAKEOVER_DRAIN_FLAG)
            });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.thread_filter_gate = boss_engine_coordinator_chat::ThreadFilterGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG)
                && flags.is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.codex_launch_mode_gate = boss_engine_coordinator_chat::CodexLaunchModeGate::new(move || {
            flags.is_enabled(boss_feature_flags::CODEX_CHILD_LAUNCH_MODE_FLAG)
        });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.accepted_send_receipt_cap =
            boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
                flags.is_enabled(boss_feature_flags::COORDINATOR_ACCEPTED_SEND_CAP_FLAG)
            });
        let flags = self.feature_flags.clone();
        ctx.service_tuning.strict_send_idempotency = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_SEND_IDEMPOTENCY_FLAG)
        });
        ctx.service_tuning.handoff_delta_source = Some(self.handoff_delta_source_for_instance(instance_id));
        ctx
    }

    /// Source consulted immediately before dispatching a real operator prompt
    /// on the wire so pending sibling handoff deltas ride along without
    /// starting a turn or appearing in any chat timeline.
    pub(super) fn handoff_delta_source_for_instance(
        &self,
        instance_id: &str,
    ) -> boss_engine_coordinator_chat::HandoffDeltaSource {
        super::coordinator_handoff::handoff_delta_source_for_instance(&self.work_db, &self.feature_flags, instance_id)
    }

    /// Latest recorded chat backend failure reason for `main`, if any.
    pub(super) fn coordinator_chat_failure_reason(&self) -> Option<String> {
        self.coordinator_chat_failure_reason_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub(super) fn coordinator_chat_failure_reason_for_instance(&self, instance_id: &str) -> Option<String> {
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot(instance_id)
            .and_then(|slot| slot.failure_reason.clone())
    }

    /// Install a newly started or adopted [`ChatService`] for `main`.
    pub(super) async fn install_coordinator_chat_service(
        self: &Arc<Self>,
        service: ChatService,
        lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) {
        self.install_coordinator_chat_service_for_instance(MAIN_COORDINATOR_INSTANCE_ID, service, lifecycle_guard)
            .await;
    }

    /// Install a newly started or adopted [`ChatService`] for `instance_id`,
    /// wiring its live push stream (only `main` publishes to the legacy
    /// `TOPIC_COORDINATOR_CHAT` topic) and history archiver.
    pub(super) async fn install_coordinator_chat_service_for_instance(
        self: &Arc<Self>,
        instance_id: &str,
        service: ChatService,
        _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
    ) {
        self.coordinator.secondary_idle_reaper.clear_pending(instance_id);
        let generation_id = service.generation_id().to_owned();
        let (previous_service, previous_forwarder) = {
            let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let slot = registry.slot_mut(instance_id);
            let same_generation = slot
                .live_service
                .as_ref()
                .is_some_and(|existing| existing.generation_id() == generation_id);
            if same_generation && slot.forwarder.as_ref().is_some_and(|handle| !handle.is_finished()) {
                slot.failure_reason = None;
                return;
            }
            let prev_service = slot
                .live_service
                .take()
                .filter(|existing| existing.generation_id() != generation_id);
            let prev_forwarder = slot.forwarder.take();
            slot.backend = Some(Arc::new(service.clone()));
            slot.live_service = Some(service.clone());
            slot.failure_reason = None;
            (prev_service, prev_forwarder)
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker_for_instance(instance_id).await;
        if let Some(prev) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, prev.generation_id().to_owned());
            prev.shutdown().await;
        }

        let (history_archiver, worker) = super::coordinator_history::LiveHistoryArchiver::new_for_instance(
            self.clone(),
            instance_id,
            &generation_id,
        );
        self.coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .slot_mut(instance_id)
            .history_worker = Some(worker);
        let state = Arc::clone(self);
        let forward_service = service.clone();
        let pushes = service.subscribe();
        let owned_instance_id = instance_id.to_owned();
        let publish_legacy_topic = instance_id == MAIN_COORDINATOR_INSTANCE_ID;
        let handle = boss_task_scope::spawn(async move {
            forward_chat_service_events_for_instance(
                state,
                owned_instance_id,
                publish_legacy_topic,
                forward_service,
                pushes,
                history_archiver,
            )
            .await;
        });
        let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
        let slot = registry.slot_mut(instance_id);
        if slot
            .live_service
            .as_ref()
            .is_some_and(|current| current.generation_id() == generation_id)
        {
            slot.forwarder = Some(handle);
        } else {
            handle.abort();
        }
    }

    pub(super) async fn abort_coordinator_chat_replacement_without_failure_for_instance(&self, instance_id: &str) {
        let (previous_service, previous_forwarder) = {
            let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let slot = registry.slot_mut(instance_id);
            slot.backend = None;
            slot.failure_reason = None;
            (slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker_for_instance(instance_id).await;
        if let Some(service) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, service.generation_id().to_owned());
        }
    }

    /// Remove the `main` chat service and clear its failure state.
    pub(super) async fn clear_coordinator_chat_service(&self) {
        self.clear_coordinator_chat_service_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
            .await;
    }

    pub(super) async fn clear_coordinator_chat_service_for_instance(&self, instance_id: &str) {
        let (previous_service, previous_forwarder) = {
            let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let slot = registry.slot_mut(instance_id);
            slot.backend = None;
            slot.failure_reason = None;
            (slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker_for_instance(instance_id).await;
        if let Some(prev) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, prev.generation_id().to_owned());
            prev.shutdown().await;
        }
    }

    /// Record a `main` chat backend failure (preflight, ACP `initialize` /
    /// `session/new`, `login_required`, or runtime failure) and publish a
    /// [`CoordinatorChatConnectionPhase::Failed`] state update on
    /// [`TOPIC_COORDINATOR_CHAT`].
    pub(super) async fn record_coordinator_chat_failure(&self, reason: String, auth_state: CoordinatorChatAuthState) {
        self.record_coordinator_chat_failure_for_instance(MAIN_COORDINATOR_INSTANCE_ID, reason, auth_state)
            .await;
    }

    pub(super) async fn record_coordinator_chat_failure_for_instance(
        &self,
        instance_id: &str,
        reason: String,
        auth_state: CoordinatorChatAuthState,
    ) {
        let (generation, previous_service, previous_forwarder) = {
            let mut registry = self.coordinator.chat.lock().expect("coordinator_chat lock");
            let slot = registry.slot_mut(instance_id);
            let generation = slot
                .live_service
                .as_ref()
                .map(|s| s.generation_id().to_owned())
                .unwrap_or_default();
            slot.backend = None;
            slot.failure_reason = Some(reason.clone());
            (generation, slot.live_service.take(), slot.forwarder.take())
        };
        if let Some(handle) = previous_forwarder {
            handle.abort();
            let _ = handle.await;
        }
        self.drain_history_worker_for_instance(instance_id).await;
        if let Some(prev) = previous_service {
            super::coordinator_history::mark_generation_ended_now(self, prev.generation_id().to_owned());
            prev.shutdown().await;
        }
        if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
            self.publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
                generation,
                update: CoordinatorChatTopicUpdate::State {
                    state: failed_connection_state(reason, auth_state),
                },
            })
            .await;
        }
    }

    /// Flush every active [`ChatService`]'s final reducer snapshot on graceful
    /// engine shutdown while leaving the tmux panes and `boss-agent-host`
    /// processes running for the next engine to adopt.
    pub(super) async fn shutdown_coordinator_chat(&self) {
        let entries = take_all_live(&mut self.coordinator.chat.lock().expect("coordinator_chat lock"));
        for LiveChatHandles {
            service,
            forwarder,
            history_worker,
        } in entries
        {
            if let Some(handle) = forwarder {
                handle.abort();
                let _ = handle.await;
            }
            if let Some(worker) = history_worker {
                let _ = worker.await;
            }
            if let Some(service) = service {
                service.shutdown().await;
            }
        }
    }

    pub(super) async fn publish_coordinator_chat_payload(&self, payload: TopicEventPayload) {
        let event = FrontendEvent::TopicEvent {
            topic: TOPIC_COORDINATOR_CHAT.to_owned(),
            revision: self.current_work_revision(),
            origin_session_id: String::new(),
            origin_request_id: None,
            event: payload,
        };
        self.topic_broker
            .publish(TOPIC_COORDINATOR_CHAT, FrontendEventEnvelope::push(event))
            .await;
    }
}

#[doc(alias = "fixture_control")]
pub(super) async fn forward_chat_service_events(
    server_state: Arc<ServerState>,
    service: ChatService,
    pushes: tokio::sync::broadcast::Receiver<boss_engine_coordinator_chat::ChatPush>,
    history_archiver: super::coordinator_history::LiveHistoryArchiver,
) {
    forward_chat_service_events_for_instance(
        server_state,
        MAIN_COORDINATOR_INSTANCE_ID.to_owned(),
        true,
        service,
        pushes,
        history_archiver,
    )
    .await;
}

pub(super) async fn forward_chat_service_events_for_instance(
    server_state: Arc<ServerState>,
    instance_id: String,
    publish_legacy_topic: bool,
    service: ChatService,
    mut pushes: tokio::sync::broadcast::Receiver<boss_engine_coordinator_chat::ChatPush>,
    mut history_archiver: super::coordinator_history::LiveHistoryArchiver,
) {
    let generation_id = service.generation_id().to_owned();
    let mut status_rx = service.status();

    // Publish the current connection state once so any already-subscribed app
    // sees the newly attached generation without waiting for the next record,
    // and seed perpetual history with any recovered items from this generation.
    if let Ok(snapshot) = service.fetch(0).await {
        history_archiver.provider_session_id(snapshot.state.session_id.clone());
        if publish_legacy_topic {
            server_state
                .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
                    generation: generation_id.clone(),
                    update: CoordinatorChatTopicUpdate::State { state: snapshot.state },
                })
                .await;
        }
        record_thread_bindings(&server_state, &service, &mut history_archiver).await;
        history_archiver.replace_items(snapshot.items);
    }

    // Set while pushed items are waiting for a fresh attribution snapshot.
    let mut attribution_stale = false;
    let mut last_phase = None;
    loop {
        tokio::select! {
            received = pushes.recv() => {
                match received {
                    Ok(push) => {
                        if let CoordinatorChatTopicUpdate::State { state } = &push.update {
                            history_archiver.provider_session_id(state.session_id.clone());
                            if last_phase.as_ref() != Some(&state.phase) {
                                last_phase = Some(state.phase.clone());
                                attribution_stale |= super::coordinator_threads::enabled(&server_state);
                            }
                        }
                        let archived_item = match &push.update {
                            CoordinatorChatTopicUpdate::Item { item } => Some(item.clone()),
                            _ => None,
                        };
                        if publish_legacy_topic
                            && !clear::hides(&server_state, &instance_id, &push.update)
                        {
                            server_state.publish_coordinator_chat_payload(push.into()).await;
                        }
                        if let Some(item) = archived_item {
                            // Learn a new prompt's binding before it can be archived.
                            if matches!(&item.kind, boss_protocol::CoordinatorChatItemKind::Message(message)
                                if message.role == boss_protocol::CoordinatorChatMessageRole::Operator)
                            {
                                record_prompt_bindings(&service, &mut history_archiver).await;
                            }
                            attribution_stale |=
                                super::coordinator_threads::enabled(&server_state) && is_attribution_boundary(&item);
                            history_archiver.upsert_item(item);
                        }
                        // One snapshot per burst, not per pushed item.
                        if attribution_stale && pushes.is_empty() {
                            record_thread_bindings(&server_state, &service, &mut history_archiver).await;
                            attribution_stale = false;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(
                            instance_id = %instance_id,
                            generation = %generation_id,
                            missed,
                            "coordinator chat topic forwarder lagged behind service pushes; app will recover via fetch"
                        );
                        if let Ok(snapshot) = service.fetch(0).await {
                            history_archiver.provider_session_id(snapshot.state.session_id);
                            record_thread_bindings(&server_state, &service, &mut history_archiver).await;
                            history_archiver.replace_items(snapshot.items);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            changed = status_rx.changed() => {
                match changed {
                    Ok(()) => {
                        let status = status_rx.borrow().clone();
                        if let ConnectionStatus::Stopped { reason } = status {
                            let still_current = {
                                let mut registry = server_state.coordinator.chat.lock().expect("coordinator_chat lock");
                                let slot = registry.slot_mut(&instance_id);
                                let current = slot
                                    .live_service
                                    .as_ref()
                                    .is_some_and(|svc| svc.generation_id() == generation_id);
                                if current {
                                    slot.failure_reason = Some(reason.clone());
                                }
                                current
                            };
                            if still_current && publish_legacy_topic {
                                server_state
                                    .publish_coordinator_chat_payload(TopicEventPayload::CoordinatorChat {
                                        generation: generation_id.clone(),
                                        update: CoordinatorChatTopicUpdate::State {
                                            state: failed_connection_state(reason, CoordinatorChatAuthState::Unknown),
                                        },
                                    })
                                    .await;
                            }
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }

    drop(history_archiver);
    super::coordinator_history::mark_generation_ended_now(&server_state, generation_id);
}

/// Whether `item` starts or ends a turn, a tool call or an agent. Streamed reply
/// and thought text changes no attribution, so it does not pay for a snapshot.
fn is_attribution_boundary(item: &boss_protocol::CoordinatorChatItem) -> bool {
    use boss_protocol::{CoordinatorChatItemKind as Kind, CoordinatorChatMessageRole as Role};
    match &item.kind {
        Kind::Message(message) => message.role != Role::Coordinator,
        Kind::ToolCall(_) | Kind::Agent(_) | Kind::TurnBoundary(_) | Kind::Notice(_) => true,
        _ => false,
    }
}

/// The full attribution projection when coordinator threads are on, otherwise
/// only the prompt bindings.
async fn record_thread_bindings(
    server_state: &ServerState,
    service: &ChatService,
    archiver: &mut super::coordinator_history::LiveHistoryArchiver,
) {
    if !super::coordinator_threads::enabled(server_state) {
        return record_prompt_bindings(service, archiver).await;
    }
    archiver.completion_gate(
        server_state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_COMPLETION_FLAG),
    );
    match service.attribution_snapshot().await {
        Ok(snapshot) => archiver.attribution(*snapshot),
        Err(err) => tracing::warn!(?err, "could not read coordinator thread attribution"),
    }
}

async fn record_prompt_bindings(service: &ChatService, archiver: &mut super::coordinator_history::LiveHistoryArchiver) {
    match service.thread_bindings().await {
        Ok(bindings) => archiver.thread_bindings(bindings.by_prompt_item),
        Err(err) => tracing::warn!(?err, "could not read coordinator thread bindings"),
    }
}

fn failed_connection_state(reason: String, auth_state: CoordinatorChatAuthState) -> CoordinatorChatConnectionState {
    CoordinatorChatConnectionState::builder()
        .phase(CoordinatorChatConnectionPhase::Failed { reason })
        .auth_state(auth_state)
        .build()
}

/// True when `session_id` is the registered app session. False when no app
/// session is registered.
pub(super) async fn is_app_session(server_state: &ServerState, session_id: &str) -> bool {
    server_state
        .app_session
        .lock()
        .await
        .as_ref()
        .is_some_and(|handle| handle.session_id == session_id)
}

pub(super) async fn handle_coordinator_chat(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::CoordinatorChat { mut operation } = req else {
        unreachable!()
    };
    if !is_app_session(&server_state, &session_id).await {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Error {
                message: "coordinator_chat: only the app session may use coordinator chat".to_owned(),
            },
        );
        return;
    }
    if let boss_protocol::CoordinatorChatOperation::FetchHistory {
        before_cursor,
        product_id,
        thread_id,
        limit,
    } = operation
    {
        let event = super::coordinator_history::handle_fetch_history(
            &server_state,
            work_db,
            before_cursor,
            product_id,
            thread_id,
            limit,
        )
        .await;
        send_response(&sink, &request_id, event);
        return;
    }
    if let boss_protocol::CoordinatorChatOperation::SetCleared { cleared } = operation {
        let event = clear::handle(&server_state, cleared).await;
        send_response(&sink, &request_id, event);
        return;
    }
    if let Some(event) = super::coordinator_threads::handle(&server_state, &operation).await {
        send_response(&sink, &request_id, event);
        return;
    }
    if let boss_protocol::CoordinatorChatOperation::Send {
        ref client_message_id, ..
    } = operation
    {
        super::coordinator_history::capture_send_selected_product(&server_state, client_message_id).await;
    }
    let event = match server_state.coordinator_chat() {
        None => not_running(
            server_state
                .coordinator_chat_failure_reason()
                .unwrap_or_else(|| NOT_RUNNING.to_owned()),
        ),
        Some(backend) => {
            let filter = match super::coordinator_threads::prepare_send(&server_state, &mut operation).await {
                Ok(filter) => filter,
                Err(err) => {
                    send_response(&sink, &request_id, super::coordinator_threads::error(err));
                    return;
                }
            };
            let thread_id = filter.as_ref().map(|filter| filter.thread_id.clone());
            let newly_accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let callback = super::coordinator_threads::acceptance_callback(newly_accepted.clone());
            let result = backend.handle_with_acceptance(operation, filter, callback).await;
            if let Err(err) = super::coordinator_threads::finish_send(
                &server_state,
                thread_id,
                newly_accepted.load(std::sync::atomic::Ordering::Acquire),
            )
            .await
            {
                tracing::warn!(?err, "active-filter thread reopen failed");
            }
            match result {
                Ok(CoordinatorChatOutcome::Fetch(mut fetch)) => {
                    clear::filter_fetch(&server_state, MAIN_COORDINATOR_INSTANCE_ID, &mut fetch);
                    match super::coordinator_threads::hydrate(&server_state, fetch).await {
                        Ok(fetch) => FrontendEvent::CoordinatorChatResult {
                            outcome: CoordinatorChatOutcome::Fetch(fetch),
                        },
                        Err(err) => super::coordinator_threads::error(err),
                    }
                }
                Ok(outcome) => FrontendEvent::CoordinatorChatResult { outcome },
                Err(ChatError::NotRunning(reason)) => not_running(reason),
                // The intent log could not be written; the service has stopped.
                Err(ChatError::Storage(reason)) => not_running(reason),
                // A request that could not be honoured: the app shows it inline.
                Err(error) => FrontendEvent::Error {
                    message: format!("coordinator_chat: {error}"),
                },
            }
        }
    };
    send_response(&sink, &request_id, event);
}

fn not_running(reason: String) -> FrontendEvent {
    FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
    }
}

pub(super) struct AppCoordinatorRuntime {
    pub(super) state: Arc<ServerState>,
}

fn display_name(instance_id: &str) -> String {
    if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
        "Main".to_owned()
    } else {
        instance_id.to_owned()
    }
}

async fn snapshot_from_summary(
    state: &Arc<ServerState>,
    summary: CoordinatorInstanceSummary,
) -> boss_client_grpc::InstanceSnapshot {
    let mut conn_state = CoordinatorChatConnectionState::default();
    if let Some(reason) = &summary.failure_reason {
        conn_state.phase = CoordinatorChatConnectionPhase::Failed { reason: reason.clone() };
    }
    if let Some(service) = state.live_coordinator_chat_service_for_instance(&summary.instance_id)
        && let Ok(fetch) = service.fetch(u64::MAX).await
    {
        conn_state = fetch.state;
    }
    boss_client_grpc::InstanceSnapshot {
        instance_id: summary.instance_id.clone(),
        generation_id: summary.generation_id.unwrap_or_default(),
        display_name: display_name(&summary.instance_id),
        state: conn_state,
    }
}

fn parse_coordinator_instance(instance_id: &str) -> Result<CoordinatorInstanceId, Box<boss_client_grpc::Status>> {
    CoordinatorInstanceId::parse(instance_id)
        .map_err(|error| grpc_status(CoordinatorInstanceError::InvalidArgument(error.to_string()).into()))
}

fn grpc_status(error: anyhow::Error) -> Box<boss_client_grpc::Status> {
    if let Some(typed) = error.downcast_ref::<CoordinatorInstanceError>() {
        return match typed {
            CoordinatorInstanceError::InvalidArgument(message) => {
                boss_client_grpc::Status::invalid_argument(message.clone()).into()
            }
            CoordinatorInstanceError::StaleGeneration { .. }
            | CoordinatorInstanceError::RemoteInstancesDisabled { .. }
            | CoordinatorInstanceError::DeviceRevoked
            | CoordinatorInstanceError::ResetInProgress
            | CoordinatorInstanceError::SessionChanged
            | CoordinatorInstanceError::ReplacementBusy => {
                boss_client_grpc::Status::failed_precondition(typed.to_string()).into()
            }
        };
    }
    tracing::error!(error = %format!("{error:#}"), "coordinator instance operation failed");
    boss_client_grpc::Status::internal("coordinator instance operation failed").into()
}

#[async_trait::async_trait]
impl boss_client_grpc::CoordinatorRuntime for AppCoordinatorRuntime {
    fn remote_instances_enabled(&self) -> bool {
        self.state
            .feature_flags
            .is_enabled(boss_feature_flags::REMOTE_COORDINATOR_INSTANCES_FLAG)
    }

    fn route_remote_instance(&self, requested: &str) -> String {
        match CoordinatorInstanceId::parse(requested) {
            Ok(parsed) => self.state.resolve_remote_coordinator_instance(&parsed).as_id_string(),
            Err(_) => requested.to_owned(),
        }
    }

    async fn read_generation_image(
        &self,
        instance_id: &str,
        generation_id: &str,
        image_id: &str,
    ) -> Result<(Vec<u8>, boss_engine_coordinator_chat::PromptImageRef), Box<boss_client_grpc::Status>> {
        let root = self
            .state
            .coordinator_chat_store_root_for_instance(instance_id)
            .ok_or_else(|| {
                Box::new(boss_client_grpc::Status::failed_precondition(
                    "coordinator instance store is not configured",
                ))
            })?;
        let generation = instance_id.to_owned();
        let generation_id = generation_id.to_owned();
        let image_id = image_id.to_owned();
        let stored = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let store = boss_engine_coordinator_chat::GenerationStore::new(root);
            let generation = store
                .open(&generation_id)
                .map_err(|_| format!("generation {generation_id} is not stored for {generation}"))?;
            boss_engine_coordinator_chat::read_stored(&generation, &image_id)
                .map_err(|_| "chat image is not stored in this generation".to_owned())
        })
        .await
        .map_err(|error| boss_client_grpc::Status::internal(error.to_string()))?;
        stored.map_err(|reason| Box::new(boss_client_grpc::Status::not_found(reason)))
    }

    async fn list_instances(&self) -> Result<Vec<boss_client_grpc::InstanceSnapshot>, Box<boss_client_grpc::Status>> {
        let summaries = self.state.list_coordinator_instances();
        let mut snapshots = Vec::with_capacity(summaries.len());
        for summary in summaries {
            snapshots.push(snapshot_from_summary(&self.state, summary).await);
        }
        Ok(snapshots)
    }

    async fn ensure_instance(
        &self,
        instance_id: &str,
    ) -> Result<boss_client_grpc::InstanceSnapshot, Box<boss_client_grpc::Status>> {
        let parsed = parse_coordinator_instance(instance_id)?;
        self.state
            .ensure_coordinator_instance(&parsed)
            .await
            .map_err(grpc_status)?;
        let summary = self
            .state
            .list_coordinator_instances()
            .into_iter()
            .find(|summary| summary.instance_id == instance_id)
            .ok_or_else(|| {
                Box::new(boss_client_grpc::Status::failed_precondition(
                    "coordinator instance was not registered",
                ))
            })?;
        Ok(snapshot_from_summary(&self.state, summary).await)
    }

    async fn live_or_ensure(
        &self,
        instance_id: &str,
    ) -> Result<boss_engine_coordinator_chat::ChatService, Box<boss_client_grpc::Status>> {
        self.ensure_instance(instance_id).await?;
        self.live(instance_id).await?.ok_or_else(|| {
            Box::new(boss_client_grpc::Status::failed_precondition(
                "the chat backend is not running",
            ))
        })
    }

    async fn live(
        &self,
        instance_id: &str,
    ) -> Result<Option<boss_engine_coordinator_chat::ChatService>, Box<boss_client_grpc::Status>> {
        Ok(self.state.live_coordinator_chat_service_for_instance(instance_id))
    }

    async fn recreate(
        &self,
        instance_id: &str,
        expected_generation_id: &str,
    ) -> Result<boss_client_grpc::InstanceSnapshot, Box<boss_client_grpc::Status>> {
        let parsed = parse_coordinator_instance(instance_id)?;
        self.state
            .recreate_coordinator_instance(&parsed, expected_generation_id)
            .await
            .map_err(grpc_status)?;
        let summary = self
            .state
            .list_coordinator_instances()
            .into_iter()
            .find(|summary| summary.instance_id == instance_id)
            .ok_or_else(|| {
                Box::new(boss_client_grpc::Status::failed_precondition(
                    "coordinator instance was not registered",
                ))
            })?;
        Ok(snapshot_from_summary(&self.state, summary).await)
    }

    async fn stop_instance(&self, instance_id: &str) -> Result<(), Box<boss_client_grpc::Status>> {
        let parsed = parse_coordinator_instance(instance_id)?;
        self.state.stop_coordinator_instance(&parsed).await.map_err(grpc_status)
    }

    fn chat_view(&self, instance_id: &str) -> boss_protocol::CoordinatorChatView {
        clear::view(&self.state, instance_id)
    }

    async fn set_chat_cleared(
        &self,
        instance_id: &str,
        cleared: bool,
    ) -> Result<boss_protocol::CoordinatorChatView, Box<boss_client_grpc::Status>> {
        clear::set_cleared(&self.state, instance_id, cleared)
            .await
            .map_err(|message| Box::new(boss_client_grpc::Status::failed_precondition(message)))
    }

    fn chat_view_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.state.coordinator.chat_views.subscribe()
    }

    async fn list_history(
        &self,
        instance_ids: Option<&[String]>,
        product_id: Option<&str>,
        page_size: u32,
        before: Option<&boss_work_db::CoordinatorHistoryCursor>,
    ) -> Result<boss_protocol::CoordinatorChatHistoryPage, Box<boss_client_grpc::Status>> {
        let db = self.state.work_db.clone();
        // The chat being paged is the first one asked for; unscoped is `main`.
        let shown = instance_ids.and_then(|ids| ids.first());
        let shown = shown.map_or(MAIN_COORDINATOR_INSTANCE_ID, String::as_str);
        let clear = clear::view(&self.state, shown).point;
        let instances = instance_ids.map(|ids| ids.to_vec());
        let product = product_id.map(str::to_owned);
        let cursor = before.cloned();
        tokio::task::spawn_blocking(move || {
            db.fetch_coordinator_history_page_since(
                cursor.as_ref(),
                product.as_deref(),
                None,
                instances.as_deref(),
                clear.as_ref(),
                page_size,
            )
        })
        .await
        .map_err(|error| boss_client_grpc::Status::internal(error.to_string()))?
        .map_err(|error| {
            tracing::error!(%error, "coordinator history query failed");
            Box::new(boss_client_grpc::Status::internal("coordinator history is unavailable"))
        })
    }
}

#[cfg(test)]
mod failure_publication_tests {
    use super::super::subscriptions::handle_subscribe;
    use super::super::tests::{make_session_sink, test_server_state, test_server_state_with_overrides};
    use super::*;
    use crate::app::ServerStateOverrides;
    use boss_protocol::CoordinatorChatOperation;
    use std::time::Duration;

    #[tokio::test]
    async fn concurrent_attach_and_supervisor_share_one_installed_generation() {
        use boss_engine_coordinator_chat::{
            CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (state, dir) = test_server_state();
        let generation = GenerationStore::new(dir.path().join("chat")).create().unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let (snapshot_taken, snapshot_received) = tokio::sync::oneshot::channel();
        let (finish_start, finish_received) = tokio::sync::oneshot::channel();
        let attach = {
            let state = state.clone();
            let starts = starts.clone();
            let generation = generation.clone();
            tokio::spawn(async move {
                let guard = state.coordinator.tmux_lock.lock().await;
                assert!(state.coordinator_chat_launch_context(&guard).live_service.is_none());
                snapshot_taken.send(()).unwrap();
                finish_received.await.unwrap();
                starts.fetch_add(1, Ordering::SeqCst);
                let service = ChatService::start(ServiceConfig {
                    endpoint: HostEndpoint {
                        socket_path: generation.dir().join("absent.sock"),
                        peer_pid: std::process::id() as i32,
                    },
                    generation,
                    redactor: CredentialRedactor::none(),
                    tuning: ServiceTuning::default(),
                })
                .await
                .unwrap();
                state.install_coordinator_chat_service(service, &guard).await;
            })
        };
        snapshot_received.await.unwrap();
        // The supervisor is deterministically queued while attach owns a
        // snapshot with no service; it cannot take that same stale snapshot.
        assert!(state.coordinator.tmux_lock.try_lock().is_err());
        let supervisor = {
            let state = state.clone();
            let expected = generation.id().to_owned();
            tokio::spawn(async move {
                let guard = state.coordinator.tmux_lock.lock().await;
                let context = state.coordinator_chat_launch_context(&guard);
                assert_eq!(context.live_service.unwrap().generation_id(), expected);
            })
        };
        finish_start.send(()).unwrap();
        attach.await.unwrap();
        supervisor.await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        let guard = state.coordinator.tmux_lock.lock().await;
        let context = state.coordinator_chat_launch_context(&guard);
        context
            .replacement_observer
            .unwrap()
            .replacing(ChatReplacementCause::Unhealthy {
                reason: "Claude child exited unexpectedly".to_owned(),
                auth_state: CoordinatorChatAuthState::Unknown,
            })
            .await;
        tokio::task::yield_now().await;
        assert_eq!(
            state.coordinator_chat_failure_reason().as_deref(),
            Some("Claude child exited unexpectedly")
        );
        assert!(state.coordinator_chat_launch_context(&guard).live_service.is_none());
        state.clear_coordinator_chat_service().await;
    }

    fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, session_id: &str) -> Dispatch {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id(session_id)
            .request_id("req-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    }

    #[tokio::test]
    async fn recorded_chat_failure_publishes_failed_state_on_topic_and_surfaces_in_not_running() {
        let (server_state, _dir) = test_server_state();
        let app_sink = make_session_sink();
        server_state
            .register_app_session("session-app".into(), app_sink.clone())
            .await;
        server_state
            .topic_broker
            .register_session("session-app", app_sink.clone())
            .await;

        handle_subscribe(
            dispatch(&server_state, &app_sink, "session-app"),
            FrontendRequest::Subscribe {
                topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
            },
        )
        .await;
        let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
        assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

        server_state
            .record_coordinator_chat_failure(
                "Claude login required: run claude login".to_owned(),
                CoordinatorChatAuthState::Unauthenticated,
            )
            .await;

        let pushed = app_sink.next().await.expect("topic failure push").payload;
        match pushed {
            FrontendEvent::TopicEvent {
                topic,
                event:
                    TopicEventPayload::CoordinatorChat {
                        update: CoordinatorChatTopicUpdate::State { state },
                        ..
                    },
                ..
            } => {
                assert_eq!(topic, TOPIC_COORDINATOR_CHAT);
                assert_eq!(
                    state.phase,
                    CoordinatorChatConnectionPhase::Failed {
                        reason: "Claude login required: run claude login".to_owned(),
                    }
                );
                assert_eq!(state.auth_state, CoordinatorChatAuthState::Unauthenticated);
            }
            other => panic!("expected Failed CoordinatorChat topic state push, got {other:?}"),
        }

        let rpc_sink = make_session_sink();
        handle_coordinator_chat(
            dispatch(&server_state, &rpc_sink, "session-app"),
            FrontendRequest::CoordinatorChat {
                operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
            },
        )
        .await;
        rpc_sink.close();
        match rpc_sink.next().await.expect("rpc response").payload {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
            } => {
                assert_eq!(reason, "Claude login required: run claude login");
            }
            other => panic!("expected BackendNotRunning with failure reason, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn operator_confirmed_replacement_does_not_publish_failed() {
        let (server_state, dir) = test_server_state();
        let app_sink = make_session_sink();
        server_state
            .register_app_session("session-app".into(), app_sink.clone())
            .await;
        server_state
            .topic_broker
            .register_session("session-app", app_sink.clone())
            .await;
        handle_subscribe(
            dispatch(&server_state, &app_sink, "session-app"),
            FrontendRequest::Subscribe {
                topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
            },
        )
        .await;
        let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
        assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

        let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("chat"))
            .create()
            .unwrap();
        let metadata = super::super::coordinator_history::live_session_metadata(&server_state, generation.id());
        let item = boss_protocol::CoordinatorChatItem {
            id: "reply".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1000,
            kind: boss_protocol::CoordinatorChatItemKind::Message(
                boss_protocol::CoordinatorChatMessageItem::builder()
                    .role(boss_protocol::CoordinatorChatMessageRole::Coordinator)
                    .text("Before replacement")
                    .build(),
            ),
        };
        super::super::coordinator_history::archive_live_items_blocking(
            &server_state.work_db,
            server_state.conversation_redactor().as_ref(),
            &metadata,
            None,
            None,
            &[item],
            &std::collections::HashMap::new(),
        )
        .unwrap();
        assert!(
            server_state
                .work_db
                .fetch_coordinator_history_page(None, None, 50)
                .unwrap()
                .session_dividers[0]
                .ended_at_ms
                .is_none()
        );
        let service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
            endpoint: boss_engine_coordinator_chat::HostEndpoint {
                socket_path: generation.dir().join("absent.sock"),
                peer_pid: std::process::id() as i32,
            },
            generation,
            redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
            tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
        })
        .await
        .unwrap();
        {
            let guard = server_state.coordinator.tmux_lock.lock().await;
            server_state.install_coordinator_chat_service(service, &guard).await;
        }
        let guard = server_state.coordinator.tmux_lock.lock().await;
        server_state
            .coordinator_chat_launch_context(&guard)
            .replacement_observer
            .unwrap()
            .replacing(ChatReplacementCause::OperatorConfirmed)
            .await;
        tokio::task::yield_now().await;
        assert!(
            server_state
                .work_db
                .fetch_coordinator_history_page(None, None, 50)
                .unwrap()
                .session_dividers[0]
                .ended_at_ms
                .is_some()
        );

        assert!(
            server_state.coordinator_chat_failure_reason().is_none(),
            "operator reset must not record a Failed reason"
        );
        assert!(
            server_state
                .coordinator_chat_launch_context(&guard)
                .live_service
                .is_none()
        );
        if let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(50), app_sink.next()).await {
            panic!("operator reset must not publish a chat topic event, got {event:?}");
        }

        let rpc_sink = make_session_sink();
        handle_coordinator_chat(
            dispatch(&server_state, &rpc_sink, "session-app"),
            FrontendRequest::CoordinatorChat {
                operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
            },
        )
        .await;
        rpc_sink.close();
        match rpc_sink.next().await.expect("rpc response").payload {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::BackendNotRunning { reason },
            } => {
                assert_eq!(reason, NOT_RUNNING);
            }
            other => panic!("expected BackendNotRunning without a reset token, got {other:?}"),
        }
        server_state.clear_coordinator_chat_service().await;
    }

    #[tokio::test]
    async fn login_required_replacement_keeps_unauthenticated_auth_state() {
        let (server_state, _dir) = test_server_state();
        let app_sink = make_session_sink();
        server_state
            .register_app_session("session-app".into(), app_sink.clone())
            .await;
        server_state
            .topic_broker
            .register_session("session-app", app_sink.clone())
            .await;
        handle_subscribe(
            dispatch(&server_state, &app_sink, "session-app"),
            FrontendRequest::Subscribe {
                topics: vec![TOPIC_COORDINATOR_CHAT.to_owned()],
            },
        )
        .await;
        let sub_ack = app_sink.next().await.expect("subscribe ack").payload;
        assert!(matches!(sub_ack, FrontendEvent::Subscribed { .. }), "{sub_ack:?}");

        let guard = server_state.coordinator.tmux_lock.lock().await;
        server_state
            .coordinator_chat_launch_context(&guard)
            .replacement_observer
            .unwrap()
            .replacing(ChatReplacementCause::Unhealthy {
                reason: "Claude login required".to_owned(),
                auth_state: CoordinatorChatAuthState::Unauthenticated,
            })
            .await;

        let pushed = app_sink.next().await.expect("topic failure push").payload;
        match pushed {
            FrontendEvent::TopicEvent {
                topic,
                event:
                    TopicEventPayload::CoordinatorChat {
                        update: CoordinatorChatTopicUpdate::State { state },
                        ..
                    },
                ..
            } => {
                assert_eq!(topic, TOPIC_COORDINATOR_CHAT);
                assert_eq!(
                    state.phase,
                    CoordinatorChatConnectionPhase::Failed {
                        reason: "Claude login required".to_owned(),
                    }
                );
                assert_eq!(state.auth_state, CoordinatorChatAuthState::Unauthenticated);
            }
            other => panic!("expected Failed CoordinatorChat topic state push, got {other:?}"),
        }
    }

    async fn sole_handoff_response(sink: &SessionSink) -> FrontendEvent {
        sink.close();
        let response = sink.next().await.expect("handler must send a response").payload;
        assert!(sink.next().await.is_none(), "handler must send exactly one response");
        response
    }

    fn handoff_dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, peer_pid: libc::pid_t) -> Dispatch {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-test")
            .request_id("req-handoff")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .peer_pid(peer_pid)
            .build()
    }

    async fn send_handoff_write(
        state: &Arc<ServerState>,
        peer_pid: libc::pid_t,
        body: &str,
        authorization: &str,
        expected_write_id: Option<String>,
    ) -> FrontendEvent {
        let sink = make_session_sink();
        super::super::coordinator_handoff::handle_set_coordinator_handoff(
            handoff_dispatch(state, &sink, peer_pid),
            FrontendRequest::SetCoordinatorHandoff {
                body: body.to_owned(),
                authorization: authorization.to_owned(),
                expected_write_id,
                mutation: None,
            },
        )
        .await;
        sole_handoff_response(&sink).await
    }

    #[tokio::test]
    async fn secondary_instance_gets_coordinator_peer_class_and_cas_handoff_with_sibling_delta() {
        let (state, dir) = test_server_state();
        // Exercise the legacy v1 CAS and sibling-diff path with structured handoff disabled.
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
            .unwrap();
        let self_pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(self_pid);
        state
            .work_db
            .record_coordinator_tmux_spawn_intent("boss-coordinator", "main-token", "opus", None)
            .unwrap();

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let secondary_pid = secondary_child.0.id() as libc::pid_t;
        let instance_id = "device:iphone-1";
        let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("phone-chat"))
            .create()
            .unwrap();
        let generation_id = generation.id().to_owned();
        let intent_path = generation.intent_path();
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                boss_work_db::CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "boss-coordinator-dev_test",
                    spawn_token: "phone-token",
                },
                ("opus", None),
                (boss_work_db::CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (Some(generation_id.as_str()), None, Some("first_creation")),
            )
            .unwrap();
        state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
        assert_eq!(state.classify_peer(Some(secondary_pid)), PeerClass::Coordinator);
        assert_eq!(
            state.coordinator_instance_for_pid(Some(secondary_pid)).as_deref(),
            Some(instance_id)
        );
        assert!(state.authorize_rpc(RpcTier::BossOnly, Some(secondary_pid)));
        assert!(state.authorize_rpc(RpcTier::Coordinator, Some(secondary_pid)));

        let secondary_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
            endpoint: boss_engine_coordinator_chat::HostEndpoint {
                socket_path: generation.dir().join("absent.sock"),
                peer_pid: self_pid as i32,
            },
            generation,
            redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
            tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
        })
        .await
        .unwrap();
        state.set_live_coordinator_chat_service_for_instance(instance_id, Some(secondary_service));

        let main_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
        let phone_auth = state
            .work_db
            .coordinator_handoff_authorization_for_instance(instance_id)
            .unwrap()
            .unwrap();

        let first = match send_handoff_write(&state, self_pid, "- greyarea is down", &main_auth, None).await {
            FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
        };
        assert_eq!(first.writer_instance_id, "main");
        assert!(!first.write_id.is_empty());

        let intents = boss_engine_coordinator_chat::read_intent_file_if_exists(&intent_path).unwrap();
        assert!(
            intents.is_empty(),
            "a handoff write must never enqueue an engine prompt on a sibling: {intents:?}"
        );
        assert_eq!(
            state
                .work_db
                .coordinator_last_delivered_handoff_write_id(instance_id, "phone-token")
                .unwrap(),
            None,
            "CAS cursor must not advance until the sibling receives the delta on its next real input"
        );

        match send_handoff_write(&state, secondary_pid, "- no cursor overwrite", &phone_auth, None).await {
            FrontendEvent::CoordinatorHandoffConflict {
                current_write_id,
                current_body,
                ..
            } => {
                assert_eq!(current_write_id, first.write_id);
                assert_eq!(current_body, "- greyarea is down");
            }
            other => panic!("expected CAS conflict for a session with no delivery cursor, got {other:?}"),
        }

        match send_handoff_write(&state, secondary_pid, "- wrong cred", &main_auth, None).await {
            FrontendEvent::WorkError { message } => {
                assert!(message.contains("private session credential"), "{message}");
            }
            other => panic!("expected WorkError, got {other:?}"),
        }

        match send_handoff_write(
            &state,
            secondary_pid,
            "- stale mobile write",
            &phone_auth,
            Some("outdated-write-id".to_owned()),
        )
        .await
        {
            FrontendEvent::CoordinatorHandoffConflict {
                current_write_id,
                current_body,
                ..
            } => {
                assert_eq!(current_write_id, first.write_id);
                assert_eq!(current_body, "- greyarea is down");
            }
            other => panic!("expected CoordinatorHandoffConflict, got {other:?}"),
        }

        let second = match send_handoff_write(
            &state,
            secondary_pid,
            "- greyarea is down\n- mobile note",
            &phone_auth,
            Some(first.write_id.clone()),
        )
        .await
        {
            FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
        };
        assert_eq!(second.writer_instance_id, instance_id);
        assert_ne!(second.write_id, first.write_id);

        match send_handoff_write(&state, self_pid, "- main blind overwrite", &main_auth, None).await {
            FrontendEvent::CoordinatorHandoffConflict {
                current_write_id,
                current_body,
                ..
            } => {
                assert_eq!(current_write_id, second.write_id);
                assert_eq!(current_body, "- greyarea is down\n- mobile note");
            }
            other => panic!("expected implicit CAS conflict for stale main cursor, got {other:?}"),
        }

        let intents_before = boss_engine_coordinator_chat::read_intent_file_if_exists(&intent_path)
            .unwrap()
            .len();
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_HANDOFF_CAS_FLAG, false)
            .unwrap();
        let third = match send_handoff_write(
            &state,
            self_pid,
            "- unconditional overwrite",
            &main_auth,
            Some("definitely-stale".to_owned()),
        )
        .await
        {
            FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
        };
        assert_eq!(third.body, "- unconditional overwrite");
        let intents_after = boss_engine_coordinator_chat::read_intent_file_if_exists(&intent_path)
            .unwrap()
            .len();
        assert_eq!(
            intents_after, intents_before,
            "kill switch off must skip sibling handoff delta injection"
        );

        let parsed_device_id = CoordinatorInstanceId::parse(instance_id).unwrap();
        let stop_err = state
            .stop_coordinator_instance(&parsed_device_id)
            .await
            .expect_err("tmux unavailable must fail instance teardown");
        assert!(
            stop_err.to_string().contains("tmux is unavailable"),
            "expected tmux unavailability error, got: {stop_err:#}"
        );
        assert!(state.live_coordinator_chat_service_for_instance(instance_id).is_none());
        assert_eq!(
            state.coordinator_instance_for_pid(Some(secondary_pid)).as_deref(),
            Some("main")
        );
        assert!(
            state
                .list_coordinator_instances()
                .iter()
                .any(|summary| summary.instance_id == instance_id),
            "failed teardown must leave instance metadata so the device stays listed"
        );
        drop(secondary_child);
        state.shutdown_coordinator_chat().await;
    }

    #[tokio::test]
    async fn sibling_implicit_write_conflicts_while_handoff_delta_send_is_unconfirmed() {
        let (state, dir) = test_server_state();
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
            .unwrap();
        let self_pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(self_pid);
        state
            .work_db
            .record_coordinator_tmux_spawn_intent("boss-coordinator", "main-token", "opus", None)
            .unwrap();

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let secondary_pid = secondary_child.0.id() as libc::pid_t;
        let instance_id = "device:iphone-2";
        let generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("phone-chat-2"))
            .create()
            .unwrap();
        let generation_id = generation.id().to_owned();
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                boss_work_db::CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "boss-coordinator-dev_c1",
                    spawn_token: "phone-token-c1",
                },
                ("opus", None),
                (boss_work_db::CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (Some(generation_id.as_str()), None, Some("first_creation")),
            )
            .unwrap();
        state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
        let secondary_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
            endpoint: boss_engine_coordinator_chat::HostEndpoint {
                socket_path: generation.dir().join("absent.sock"),
                peer_pid: self_pid as i32,
            },
            generation,
            redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
            tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
        })
        .await
        .unwrap();
        state.set_live_coordinator_chat_service_for_instance(instance_id, Some(secondary_service));
        let phone_auth = state
            .work_db
            .coordinator_handoff_authorization_for_instance(instance_id)
            .unwrap()
            .unwrap();
        let main_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

        let first = match send_handoff_write(&state, secondary_pid, "- phone seeded cursor", &phone_auth, None).await {
            FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
        };
        assert_eq!(
            state
                .work_db
                .coordinator_last_delivered_handoff_write_id(instance_id, "phone-token-c1")
                .unwrap()
                .as_deref(),
            Some(first.write_id.as_str())
        );

        let second = match send_handoff_write(
            &state,
            self_pid,
            "- main newer write",
            &main_auth,
            Some(first.write_id.clone()),
        )
        .await
        {
            FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
        };
        tokio::task::yield_now().await;
        assert_eq!(
            state
                .work_db
                .coordinator_last_delivered_handoff_write_id(instance_id, "phone-token-c1")
                .unwrap()
                .as_deref(),
            Some(first.write_id.as_str()),
            "mid-turn sibling must keep the previously delivered cursor until send is confirmed"
        );

        match send_handoff_write(&state, secondary_pid, "- stale implicit overwrite", &phone_auth, None).await {
            FrontendEvent::CoordinatorHandoffConflict {
                current_write_id,
                current_body,
                ..
            } => {
                assert_eq!(current_write_id, second.write_id);
                assert_eq!(current_body, "- main newer write");
            }
            other => panic!("expected implicit CAS conflict while delta send is unconfirmed, got {other:?}"),
        }
        drop(secondary_child);
        state.shutdown_coordinator_chat().await;
    }

    #[derive(Default)]
    struct RecordingInbox {
        prompts: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery for RecordingInbox {
        async fn deliver(
            &self,
            _tmux: &boss_tmux::Tmux,
            _record: &boss_work_db::CoordinatorTmuxRecord,
            prompt: &str,
        ) -> anyhow::Result<()> {
            self.prompts.lock().expect("prompts").push(prompt.to_owned());
            Ok(())
        }
    }

    struct SilentTmux;

    #[async_trait::async_trait]
    impl boss_tmux::CommandRunner for SilentTmux {
        async fn run(
            &self,
            _program: &std::path::Path,
            _args: &[std::ffi::OsString],
            _cwd: Option<&std::path::Path>,
        ) -> std::io::Result<boss_tmux::CommandOutput> {
            Ok(boss_tmux::CommandOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "session not found".to_owned(),
            })
        }
    }

    #[tokio::test]
    async fn device_handoff_write_does_not_wake_terminal_backed_main() {
        let inbox = Arc::new(RecordingInbox::default());
        let tmux =
            boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", Arc::new(SilentTmux), boss_tmux::TEST_SOCKET_PATH)
                .unwrap();
        let (state, _dir) = test_server_state_with_overrides(
            ServerStateOverrides::builder()
                .coordinator_handoff_delivery(
                    inbox.clone() as Arc<dyn boss_engine_runtime::coordinator_tmux::inbox::HandoffDelivery>
                )
                .coordinator_tmux(tmux)
                .build(),
        );
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
            .unwrap();
        *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
            program: std::path::PathBuf::from("/usr/bin/tmux"),
        };
        let self_pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(self_pid);
        state
            .work_db
            .record_coordinator_tmux_spawn_intent("boss-coordinator", "main-token", "opus", None)
            .unwrap();

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let secondary_pid = secondary_child.0.id() as libc::pid_t;
        let instance_id = "device:iphone-3";
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                boss_work_db::CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "boss-coordinator-dev_c2",
                    spawn_token: "phone-token-c2",
                },
                ("opus", None),
                (boss_work_db::CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (None, None, Some("first_creation")),
            )
            .unwrap();
        state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
        let phone_auth = state
            .work_db
            .coordinator_handoff_authorization_for_instance(instance_id)
            .unwrap()
            .unwrap();
        let main_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

        let written = match send_handoff_write(&state, secondary_pid, "- from the phone", &phone_auth, None).await {
            FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            inbox.prompts.lock().expect("prompts").is_empty(),
            "terminal-backed main must not be woken by an unsolicited sibling handoff write"
        );
        assert_eq!(
            state
                .work_db
                .coordinator_last_delivered_handoff_write_id("main", "main-token")
                .unwrap(),
            None,
            "terminal-backed main cursor must remain unadvanced until it reads or merges the update"
        );
        match send_handoff_write(&state, self_pid, "- stale terminal write", &main_auth, None).await {
            FrontendEvent::CoordinatorHandoffConflict {
                current_write_id,
                current_body,
                ..
            } => {
                assert_eq!(current_write_id, written.write_id);
                assert_eq!(current_body, "- from the phone");
            }
            other => panic!("expected CoordinatorHandoffConflict on stale terminal write, got {other:?}"),
        }
        drop(secondary_child);
        state.shutdown_coordinator_chat().await;
    }

    #[tokio::test]
    async fn concurrent_authorization_deliveries_are_keyed_per_instance() {
        let tmux =
            boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", Arc::new(SilentTmux), boss_tmux::TEST_SOCKET_PATH)
                .unwrap();
        let (state, dir) =
            test_server_state_with_overrides(ServerStateOverrides::builder().coordinator_tmux(tmux).build());
        *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
            program: std::path::PathBuf::from("/usr/bin/tmux"),
        };
        let self_pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(self_pid);
        let main_generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("main-chat"))
            .create()
            .unwrap();
        let main_generation_id = main_generation.id().to_owned();
        let main_intent = main_generation.intent_path();
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_backend(
                "boss-coordinator",
                "main-token",
                "opus",
                None,
                CoordinatorBackend::Chat,
                (Some(main_generation_id.as_str()), None, Some("first_creation")),
            )
            .unwrap();
        let main_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
            endpoint: boss_engine_coordinator_chat::HostEndpoint {
                socket_path: main_generation.dir().join("absent.sock"),
                peer_pid: self_pid as i32,
            },
            generation: main_generation,
            redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
            tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
        })
        .await
        .unwrap();
        state.set_live_coordinator_chat_service(Some(main_service));

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let secondary_child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let secondary_pid = secondary_child.0.id() as libc::pid_t;
        let instance_id = "device:iphone-4";
        let phone_generation = boss_engine_coordinator_chat::GenerationStore::new(dir.path().join("phone-chat-4"))
            .create()
            .unwrap();
        let phone_generation_id = phone_generation.id().to_owned();
        let phone_intent = phone_generation.intent_path();
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                boss_work_db::CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "boss-coordinator-dev_c4",
                    spawn_token: "phone-token-c4",
                },
                ("opus", None),
                (boss_work_db::CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (Some(phone_generation_id.as_str()), None, Some("first_creation")),
            )
            .unwrap();
        state.set_secondary_coordinator_pid(instance_id, Some(secondary_pid));
        let phone_service = ChatService::start(boss_engine_coordinator_chat::ServiceConfig {
            endpoint: boss_engine_coordinator_chat::HostEndpoint {
                socket_path: phone_generation.dir().join("absent.sock"),
                peer_pid: self_pid as i32,
            },
            generation: phone_generation,
            redactor: boss_engine_coordinator_chat::CredentialRedactor::none(),
            tuning: boss_engine_coordinator_chat::ServiceTuning::default(),
        })
        .await
        .unwrap();
        state.set_live_coordinator_chat_service_for_instance(instance_id, Some(phone_service));

        let main_delivery =
            super::super::coordinator_handoff::deliver_authorization_for_instance(state.clone(), "main", "test").await;
        assert!(main_delivery.requested, "{main_delivery:?}");
        let phone_delivery =
            super::super::coordinator_handoff::deliver_authorization_for_instance(state.clone(), instance_id, "test")
                .await;
        assert!(phone_delivery.requested, "{phone_delivery:?}");
        assert!(
            !phone_delivery.detail.contains("main session"),
            "secondary delivery detail must not say main session: {}",
            phone_delivery.detail
        );

        let main_id = authorization_id_from_intents(&main_intent);
        let phone_id = authorization_id_from_intents(&phone_intent);
        assert_ne!(main_id, phone_id);

        assert!(verify_authorization(&state, self_pid, &main_id).await);
        assert!(verify_authorization(&state, secondary_pid, &phone_id).await);
        assert!(
            verify_authorization(&state, self_pid, &main_id).await,
            "main's pending delivery must survive a later secondary delivery"
        );
        drop(secondary_child);
        state.shutdown_coordinator_chat().await;
    }

    fn authorization_id_from_intents(path: &std::path::Path) -> String {
        let intents = boss_engine_coordinator_chat::read_intent_file_if_exists(path).unwrap();
        let blob = serde_json::to_string(&intents).unwrap();
        boss_engine_runtime::coordinator_tmux::chat_delivery::extract_authorization_id(&blob)
            .or_else(|| {
                blob.split("[Boss handoff authorization id=")
                    .nth(1)
                    .and_then(|rest| rest.split(']').next())
            })
            .expect("authorization id in intents")
            .to_owned()
    }

    async fn verify_authorization(state: &Arc<ServerState>, peer_pid: libc::pid_t, id: &str) -> bool {
        let sink = make_session_sink();
        super::super::coordinator_handoff::handle_verify_coordinator_reset_request(
            handoff_dispatch(state, &sink, peer_pid),
            FrontendRequest::VerifyCoordinatorResetRequest {
                request_id: id.to_owned(),
                authorization: true,
            },
        )
        .await;
        match sole_handoff_response(&sink).await {
            FrontendEvent::CoordinatorResetRequestStatus { pending } => pending,
            other => panic!("expected CoordinatorResetRequestStatus, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stop_coordinator_instance_clears_metadata_after_verified_kill() {
        let tmux =
            boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", Arc::new(SilentTmux), boss_tmux::TEST_SOCKET_PATH)
                .unwrap();
        let (state, _dir) =
            test_server_state_with_overrides(ServerStateOverrides::builder().coordinator_tmux(tmux).build());
        *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
            program: std::path::PathBuf::from("/usr/bin/tmux"),
        };
        let instance_id = "device:iphone-5";
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                boss_work_db::CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "boss-coordinator-dev_c5",
                    spawn_token: "phone-token-c5",
                },
                ("opus", None),
                (boss_work_db::CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (None, None, Some("first_creation")),
            )
            .unwrap();
        assert!(
            state
                .list_coordinator_instances()
                .iter()
                .any(|summary| summary.instance_id == instance_id)
        );
        let parsed = CoordinatorInstanceId::parse(instance_id).unwrap();
        state.stop_coordinator_instance(&parsed).await.unwrap();
        assert!(
            state
                .list_coordinator_instances()
                .iter()
                .all(|summary| summary.instance_id != instance_id),
            "successful teardown must tombstone instance metadata"
        );
    }

    #[derive(Default)]
    struct RecordingTeardownTmux(std::sync::Mutex<Vec<Vec<std::ffi::OsString>>>);

    #[async_trait::async_trait]
    impl boss_tmux::CommandRunner for RecordingTeardownTmux {
        async fn run(
            &self,
            _program: &std::path::Path,
            args: &[std::ffi::OsString],
            _cwd: Option<&std::path::Path>,
        ) -> std::io::Result<boss_tmux::CommandOutput> {
            self.0.lock().unwrap().push(args.to_vec());
            Ok(boss_tmux::CommandOutput {
                success: true,
                code: Some(0),
                stdout: if args.iter().any(|arg| arg == "show-environment") {
                    "BOSS_SPAWN_TOKEN=phone-token-runtime-stop\n".to_owned()
                } else {
                    String::new()
                },
                stderr: String::new(),
            })
        }
    }

    #[tokio::test]
    async fn app_coordinator_runtime_stop_instance_clears_slot_metadata_and_tmux_session() {
        let runner = Arc::new(RecordingTeardownTmux::default());
        let tmux =
            boss_tmux::Tmux::with_runner_and_socket("/usr/bin/tmux", runner.clone(), boss_tmux::TEST_SOCKET_PATH)
                .unwrap();
        let (state, _dir) =
            test_server_state_with_overrides(ServerStateOverrides::builder().coordinator_tmux(tmux).build());
        *state.tmux.preflight.write().unwrap() = boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown {
            program: std::path::PathBuf::from("/usr/bin/tmux"),
        };
        let instance_id = "device:iphone-runtime-stop";
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                boss_work_db::CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "boss-coordinator-dev_runtime_stop",
                    spawn_token: "phone-token-runtime-stop",
                },
                ("opus", None),
                (boss_work_db::CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (None, None, Some("first_creation")),
            )
            .unwrap();
        {
            let mut registry = state.coordinator.chat.lock().expect("coordinator_chat lock");
            registry.slot_mut(instance_id).pane_pid = Some(4242);
        }
        assert!(
            state
                .list_coordinator_instances()
                .iter()
                .any(|summary| summary.instance_id == instance_id)
        );
        let runtime = AppCoordinatorRuntime { state: state.clone() };
        boss_client_grpc::CoordinatorRuntime::stop_instance(&runtime, instance_id)
            .await
            .unwrap();
        assert!(
            state
                .list_coordinator_instances()
                .iter()
                .all(|summary| summary.instance_id != instance_id),
            "AppCoordinatorRuntime teardown must tombstone instance metadata"
        );
        assert!(
            state
                .coordinator
                .chat
                .lock()
                .expect("coordinator_chat lock")
                .slot(instance_id)
                .is_none(),
            "teardown must drop the registry slot"
        );
        assert!(state.live_coordinator_chat_service_for_instance(instance_id).is_none());
        let calls = runner.0.lock().unwrap();
        assert!(
            calls.iter().any(|args| args
                .iter()
                .any(|arg| arg == "kill-session -t '=boss-coordinator-dev_runtime_stop'")),
            "teardown must issue the verified session kill: {calls:?}"
        );
    }

    #[tokio::test]
    async fn secondary_chat_store_root_does_not_fall_back_to_main() {
        let (state, _dir) = test_server_state();
        assert!(
            state
                .coordinator_chat_store_root_for_instance("not-an-instance")
                .is_none(),
            "invalid secondary instance ids must fail closed"
        );
        let device_root = state
            .coordinator_chat_store_root_for_instance("device:iphone-6")
            .expect("valid device instance must resolve an isolated store");
        let main_root = state.coordinator_chat_store_root();
        assert_ne!(
            Some(device_root.clone()),
            main_root,
            "secondary store root must not be main's generation store"
        );
        assert!(
            device_root
                .components()
                .any(|c| c.as_os_str() == "coordinator-instances"),
            "secondary store should live under coordinator-instances, got {}",
            device_root.display()
        );
    }

    #[tokio::test]
    async fn remote_coordinator_instances_kill_switch_routes_to_main_and_blocks_spawn() {
        let (state, _dir) = test_server_state();
        let device_id = CoordinatorInstanceId::parse("device:iphone-9").unwrap();
        assert_eq!(state.resolve_remote_coordinator_instance(&device_id), device_id);

        state
            .feature_flags
            .set(boss_feature_flags::REMOTE_COORDINATOR_INSTANCES_FLAG, false)
            .unwrap();
        assert_eq!(
            state.resolve_remote_coordinator_instance(&device_id),
            CoordinatorInstanceId::Main
        );
        let err = state.ensure_coordinator_instance(&device_id).await.unwrap_err();
        assert!(
            err.to_string().contains("remote_coordinator_instances"),
            "expected kill-switch refusal, got: {err:#}"
        );
    }
}

#[cfg(test)]
mod grpc_status_tests;
