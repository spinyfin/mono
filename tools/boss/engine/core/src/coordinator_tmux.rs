//! Engine-owned lifecycle for the durable coordinator tmux session.
//!
//! The coordinator is deliberately not a `work_runs` row: it has no slot,
//! workspace, or execution. Its durable pointer is instead the metadata
//! singleton managed by [`crate::work::WorkDb`]. The write ordering remains
//! identical to a worker session: commit `intended`, create with the token in
//! the atomic tmux environment, mirror/confirm, then mark `created`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_engine_coordinator_chat::ChatService;
use boss_protocol::{CoordinatorBackend, CoordinatorChatAuthState, CoordinatorRecreateReason};
use boss_tmux::{DisplayField, KillSessionOutcome, Tmux};
use serde_json::json;

use crate::audit;
use crate::coordinator_handoff::{CoordinatorStartReason, HandoffState};
use crate::work::{CoordinatorTmuxRecord, WorkDb};

pub mod chat_backend;
pub mod chat_delivery;
pub mod handoff_write_recipe;
pub mod inbox;
pub mod reset_handoff;
pub mod size_rotation;
pub mod version;
pub use boss_engine_coordinator_instances::{
    COORDINATOR_SESSION_NAME, CoordinatorInstanceId, CoordinatorInstancePaths, CoordinatorRegistry, InstanceSlot,
    ensure_shared_memory_link,
};
pub use version::coordinator_working_directory;

mod claude_version;
pub mod codex_backend;
mod codex_launch_policy;
pub mod codex_policy;
mod prompt_nudge;
mod restart_failures;
mod session_start;

pub use chat_backend::{CoordinatorLifecycleOutcome, CoordinatorSupervisorOutcome};
pub(crate) use claude_version::parse_claude_version;
use claude_version::seed_claude_version_baseline_if_missing;
pub use claude_version::{ClaudeVersionProbe, RealClaudeVersionProbe, coordinator_update_available};
#[cfg(test)]
use prompt_nudge::{PROMPT_NUDGE_HASH_KEY, RENDERED_PROMPT_FILENAME, hash_rendered_prompt};
use prompt_nudge::{maybe_nudge_prompt_change_with_chat_for_instance, seed_prompt_nudge_baseline_for_instance};
pub use restart_failures::{CoordinatorRestartFailures, RestartChurnDecision, RestartFailureDecision};
#[cfg(test)]
use session_start::prepare_session_start_brief;
use session_start::start_new;

const SPAWN_TOKEN_ENV: &str = "BOSS_SPAWN_TOKEN";
const FRONTEND_SOCKET_ENV: &str = "BOSS_SOCKET_PATH";
const SESSION_SCHEMA_ENV: &str = "BOSS_SESSION_SCHEMA";
const APP_PID_ENV: &str = "BOSS_APP_PID";
const SPAWN_TOKEN_OPTION: &str = "@boss_spawn_token";

/// Every input the coordinator spawn/reconcile lifecycle needs: the
/// metadata store, the tmux handle to poll the (possibly pre-existing)
/// session on, the tmux handle any *new* session must be created on
/// (`tmux` and `create_tmux` differ only during legacy-server routing —
/// see [`resolve_active_handle`]), the requested model, the prepared
/// session directory, and the version probe. Grouping these lets every
/// lifecycle function below take one borrowed context instead of
/// threading the same five values through positionally at every call.
#[derive(Clone, Copy, bon::Builder)]
pub struct CoordinatorSpawn<'a> {
    pub(crate) work_db: &'a WorkDb,
    pub(crate) tmux: &'a Tmux,
    pub(crate) create_tmux: &'a Tmux,
    /// Instance identity (`"main"` or `"device:<device_id>"`).
    #[builder(default = crate::work::MAIN_COORDINATOR_INSTANCE_ID)]
    pub(crate) instance_id: &'a str,
    /// Detached tmux session name hosting this instance.
    #[builder(default = COORDINATOR_SESSION_NAME)]
    pub(crate) session_name: &'a str,
    pub(crate) model: &'a str,
    pub(crate) effort: Option<&'a str>,
    pub(crate) working_directory: &'a Path,
    /// Canonical `main` working directory whose Claude project-memory store is
    /// symlinked into secondary instances (and named in Codex `AGENTS.md`).
    pub(crate) main_working_directory: Option<&'a Path>,
    /// Optional Claude config home override (tests).
    pub(crate) claude_home_override: Option<&'a Path>,
    pub(crate) version_probe: &'a dyn ClaudeVersionProbe,
    /// GitHub reader for each product's `BOSS_COORDINATOR.md`, injected
    /// into the session-start brief of a fresh session.
    pub(crate) design_docs: &'a Arc<boss_engine_design_docs::DesignDocsService>,
    /// Frontend socket of a non-production engine, exported to the session as
    /// `BOSS_SOCKET_PATH` so the coordinator's `boss` / `bossctl` reach the
    /// engine that launched it. `None` for production (default resolution).
    pub(crate) engine_socket_path: Option<&'a Path>,
    /// Canonical experiment arm set this session launches under. `None`
    /// leaves the field unrecorded; callers that resolve flags pass the
    /// encoding, including `"{}"` when nothing is running.
    pub(crate) experiment_arms: Option<&'a str>,
    /// Optional `--autocompact` window passed to `claude` on the terminal
    /// backend (for example `"150k"`). `None` leaves the launch line unchanged.
    pub(crate) auto_compact_window: Option<&'a str>,
    /// Backend selected when creating a fresh coordinator session. Defaults to
    /// [`CoordinatorBackend::Terminal`].
    #[builder(default)]
    pub(crate) backend: CoordinatorBackend,
    /// Chat backend configuration and optional live [`ChatService`] handle.
    pub(crate) chat: Option<&'a chat_backend::ChatLaunchContext>,
    /// Live macOS app PID (`ServerState::current_app_pid`). Passed via
    /// `new-session -e` on create. On re-attach, `tmux set-environment -t`
    /// updates the session table for newly created panes and windows; the
    /// already-running coordinator process keeps its launch-time value until
    /// reset or respawn.
    pub(crate) app_pid: Option<libc::pid_t>,
    /// When true, prepare `working_directory` (`CLAUDE.md`, `AGENTS.md`,
    /// `.claude/settings.local.json`) from `boss_engine_coordinator_prompt`
    /// before preflight. Production callers pass the live
    /// `engine_coordinator_prompt_render` flag. Tests that pre-seed
    /// `CLAUDE.md` leave this false so fixture content is preserved.
    #[builder(default)]
    pub(crate) engine_prompt_render: bool,
    /// `coordinator.direct_developer_mode` from settings, forwarded into
    /// the rendered instruction files when [`Self::engine_prompt_render`]
    /// is on.
    #[builder(default)]
    pub(crate) direct_developer_mode: bool,
    /// Whether the `coordinator_threads` feature flag is enabled. Controls
    /// whether the session-start brief injects `## Active coordinator threads`.
    #[builder(default = true)]
    pub(crate) threads_enabled: bool,
}

impl CoordinatorSpawn<'_> {
    /// Ensure `working_directory` is ready for a coordinator launch.
    ///
    /// When [`Self::engine_prompt_render`] is on, create the directory and
    /// write instruction files. When it is off, require the directory to
    /// already exist (legacy app-macos preparation). For secondary instances
    /// (`main_working_directory` differs from `working_directory`), always
    /// link Claude project memory to the canonical `main` memory directory and
    /// point Codex `AGENTS.md` there.
    pub(crate) fn ensure_session_directory(&self) -> Result<()> {
        let secondary_main = self
            .main_working_directory
            .filter(|main_dir| *main_dir != self.working_directory);
        if let Some(main_dir) = secondary_main {
            let resolved_home = self
                .claude_home_override
                .map(Path::to_path_buf)
                .unwrap_or_else(boss_engine_coordinator_prompt::default_claude_config_dir);
            let canonical_memory = ensure_shared_memory_link(&resolved_home, main_dir, self.working_directory)?;
            if self.engine_prompt_render {
                boss_engine_coordinator_prompt::render_session_directory_with_memory(
                    self.working_directory,
                    self.direct_developer_mode,
                    Some(&resolved_home),
                    Some(&canonical_memory),
                )?;
            } else if !self.working_directory.is_dir() {
                bail!(
                    "coordinator session directory is not prepared: {}",
                    self.working_directory.display()
                );
            }
            return Ok(());
        }
        if self.engine_prompt_render {
            boss_engine_coordinator_prompt::render_session_directory(
                self.working_directory,
                self.direct_developer_mode,
                self.claude_home_override,
            )?;
            return Ok(());
        }
        if !self.working_directory.is_dir() {
            bail!(
                "coordinator session directory is not prepared: {}",
                self.working_directory.display()
            );
        }
        Ok(())
    }

    /// Re-render the instruction files for a session being adopted rather than
    /// created, so it does not keep the previous build's prompt and permission
    /// rules. A failure is logged, never fatal: the running session is healthy.
    fn refresh_session_directory_for_adoption(&self) {
        if !self.engine_prompt_render {
            return;
        }
        if let Err(error) = self.ensure_session_directory() {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator adoption: failed to refresh session directory"
            );
        }
    }
}

/// A completed spawn carries the exact command line that tmux received. It
/// stays private to this module: callers only need the durable record, while
/// recreate auditing must preserve the command that actually relaunched the
/// coordinator rather than reconstructing an approximation later.
struct StartedCoordinator {
    record: CoordinatorTmuxRecord,
    command: String,
    chat_service: Option<ChatService>,
}

/// The code path and stable reason attached to a recreate audit record.
struct CoordinatorRecreatePath {
    trigger: &'static str,
    reason: &'static str,
}

/// The liveness conclusion that led to a recreate (or explains why a
/// confirmed operator reset did not consult liveness).
struct CoordinatorLivenessEvidence {
    verdict: &'static str,
    failed_check: &'static str,
    observed: String,
    threshold: &'static str,
    auth_state: CoordinatorChatAuthState,
}

struct CoordinatorTeardown {
    kill_existing_session: bool,
    existing_process_disposition: &'static str,
}

/// All facts known before a recreate overwrites the old metadata record.
/// Every automatic and confirmed replacement funnels through this context so
/// `coordinator_recreate` remains the one durable forensic event.
struct CoordinatorRecreateContext<'a> {
    path: CoordinatorRecreatePath,
    liveness: CoordinatorLivenessEvidence,
    old_record: &'a CoordinatorTmuxRecord,
    teardown: CoordinatorTeardown,
    /// The supervisor's count before this pass. It is incremented only after
    /// a successful recreate; `None` for non-supervisor recreates.
    supervisor_restart_churn_before: Option<u32>,
}

async fn recreate_and_record(
    spawn: &CoordinatorSpawn<'_>,
    context: CoordinatorRecreateContext<'_>,
    reason: CoordinatorStartReason,
) -> Result<CoordinatorLifecycleOutcome> {
    if context.old_record.backend == CoordinatorBackend::Chat
        && let Some(observer) = spawn.chat.and_then(|ctx| ctx.replacement_observer.as_ref())
    {
        observer
            .replacing(chat_backend::ChatReplacementCause::from_recreate(
                context.path.trigger,
                context.liveness.failed_check,
                context.liveness.observed.clone(),
                context.liveness.auth_state,
            ))
            .await;
    }
    if let Some(live_service) = spawn.chat.and_then(|ctx| ctx.live_service.as_ref()) {
        live_service.shutdown().await;
    }
    if context.teardown.kill_existing_session
        && context.old_record.driver == crate::work::CoordinatorDriver::Codex
        && let Err(error) = codex_backend::close_session(spawn.tmux, context.old_record, spawn.chat).await
    {
        tracing::warn!(%error, "Codex session/close failed; retaining verified process teardown");
    }
    let kill_outcome = if context.teardown.kill_existing_session {
        spawn
            .tmux
            .kill_session_verified(&context.old_record.session_name, &context.old_record.spawn_token)
            .await
            .context("removing coordinator tmux session before recreation")?
    } else {
        KillSessionOutcome::Absent
    };
    let existing_session_disposition = if kill_outcome == KillSessionOutcome::Killed {
        "engine_killed_session"
    } else {
        "already_gone"
    };
    let mut teardown_payload = serde_json::Map::new();
    teardown_payload.insert("outcome".to_owned(), json!("relaunch_started"));
    teardown_payload.insert("trigger".to_owned(), json!(context.path.trigger));
    teardown_payload.insert("reason".to_owned(), json!(context.path.reason));
    teardown_payload.insert("old_spawn_token".to_owned(), json!(context.old_record.spawn_token));
    teardown_payload.insert(
        "existing_session_disposition".to_owned(),
        json!(existing_session_disposition),
    );
    teardown_payload.insert(
        "existing_process_disposition".to_owned(),
        json!(context.teardown.existing_process_disposition),
    );
    audit::record_event("coordinator_recreate", &teardown_payload);
    // Adopt any OAuth refresh written into the retiring generation before the
    // replacement snapshots the operator source again.
    codex_backend::adopt_recorded_generation_auth(spawn.tmux, context.old_record, spawn.chat);
    // Recovery retains the recorded runtime/model for an already-created session.
    // An unstarted `intended` record (for example a failed Codex target startup)
    // honors the caller's desired selection so Return-to-Claude is not pinned back
    // to Codex. Disabling Codex restores Claude on replacement; operator-confirmed
    // changes use the new selection.
    let mut recovery_chat = spawn.chat.cloned().unwrap_or_default();
    let mut recovery_spawn = *spawn;
    if context.path.trigger != "operator_confirmation"
        && context.old_record.spawn_state != "intended"
        && context.old_record.driver == crate::work::CoordinatorDriver::Codex
        && spawn.backend == CoordinatorBackend::Chat
        && recovery_chat.codex_enabled
    {
        recovery_chat.driver = crate::work::CoordinatorDriver::Codex;
        recovery_spawn.model = &context.old_record.model;
        recovery_spawn.effort = context.old_record.effort.as_deref();
        recovery_spawn.chat = Some(&recovery_chat);
    }
    let result = start_new(&recovery_spawn, reason).await;
    let mut payload = serde_json::Map::new();
    payload.insert(
        "outcome".to_owned(),
        json!(if result.is_ok() { "success" } else { "failed" }),
    );
    payload.insert("trigger".to_owned(), json!(context.path.trigger));
    payload.insert("reason".to_owned(), json!(context.path.reason));
    payload.insert("liveness_verdict".to_owned(), json!(context.liveness.verdict));
    let mut liveness_evidence = serde_json::Map::from_iter([
        ("failed_check".to_owned(), json!(context.liveness.failed_check)),
        ("observed".to_owned(), json!(context.liveness.observed)),
        ("threshold".to_owned(), json!(context.liveness.threshold)),
    ]);
    if let Some(last_passed_at) = context.old_record.liveness_passed_at {
        liveness_evidence.insert("last_passed_at_epoch_s".to_owned(), json!(last_passed_at));
    }
    payload.insert(
        "liveness_evidence".to_owned(),
        serde_json::Value::Object(liveness_evidence),
    );
    payload.insert(
        "existing_session_disposition".to_owned(),
        json!(existing_session_disposition),
    );
    payload.insert(
        "existing_process_disposition".to_owned(),
        json!(context.teardown.existing_process_disposition),
    );
    payload.insert(
        "restart_churn".to_owned(),
        match context.supervisor_restart_churn_before {
            Some(count_before) => json!({
                "count": if result.is_ok() { count_before.saturating_add(1) } else { count_before },
                "outcome": if result.is_ok() { "incremented_after_successful_recreate" } else { "unchanged_recreate_failed" },
                "scope": "consecutive_successful_tmux_supervisor_recreates",
                "window": "no_wall_clock_window",
                "reset": "resets_to_zero_only_after_a_supervisor_pass_finds_the_current_coordinator_healthy_without_recreating_it",
                "lifetime": "in_memory_supervisor_state_reset_on_engine_process_restart",
            }),
            None => json!({
                "scope": "not_applicable_outside_tmux_supervisor",
                "window": "no_wall_clock_window",
                "reset": "the_tmux_supervisor_counter_is_not_updated_by_this_recreate_path",
            }),
        },
    );
    payload.insert("old_session_name".to_owned(), json!(context.old_record.session_name));
    payload.insert("old_spawn_token".to_owned(), json!(context.old_record.spawn_token));
    if let Some(pane_id) = &context.old_record.pane_id {
        payload.insert("old_pane_id".to_owned(), json!(pane_id));
    }
    match &result {
        Ok(started) => {
            payload.insert("new_session_name".to_owned(), json!(started.record.session_name));
            payload.insert("new_spawn_token".to_owned(), json!(started.record.spawn_token));
            if let Some(pane_id) = &started.record.pane_id {
                payload.insert("new_pane_id".to_owned(), json!(pane_id));
            }
            payload.insert("relaunch_command".to_owned(), json!(started.command));
        }
        Err(error) => {
            payload.insert("error".to_owned(), json!(format!("{error:#}")));
        }
    }
    audit::record_event("coordinator_recreate", &payload);
    result.map(|started| CoordinatorLifecycleOutcome {
        record: started.record,
        chat_service: started.chat_service,
    })
}

/// Create or recover the coordinator for an app that has just registered.
///
/// A model mismatch leaves the live conversation intact; the app compares the
/// returned model with its requested model before asking for replacement.
/// `spawn.working_directory` is the prepared Boss-session directory; callers
/// resolve it once via [`coordinator_working_directory`]. `spawn.version_probe`
/// is only ever consulted when this call actually creates a new session (see
/// [`start_new`]).
pub async fn ensure_for_attach(spawn: &CoordinatorSpawn<'_>) -> Result<CoordinatorTmuxRecord> {
    ensure_for_attach_with_chat(spawn).await.map(|outcome| outcome.record)
}

/// Like [`ensure_for_attach`], also returning the started or adopted
/// [`ChatService`] when the coordinator runs on the chat backend.
pub async fn ensure_for_attach_with_chat(spawn: &CoordinatorSpawn<'_>) -> Result<CoordinatorLifecycleOutcome> {
    let mut timing = crate::startup_timing::StartupTimeline::begin_runtime("coordinator_session_lookup");
    let record = spawn.work_db.coordinator_tmux_record_for_instance(spawn.instance_id)?;
    timing.mark("metadata");
    match record {
        None => start_new(spawn, CoordinatorStartReason::FirstCreation)
            .await
            .map(|started| CoordinatorLifecycleOutcome {
                record: started.record,
                chat_service: started.chat_service,
            }),
        Some(record) => reconcile_existing(spawn, record).await,
    }
}

/// Restart a previously-created coordinator whose tmux session or child has
/// disappeared. This never creates the singleton from scratch: first
/// creation remains tied to app registration. With
/// `engine_coordinator_prompt_render` enabled (the default), the engine
/// prepares the coordinator's isolated session directory in `start_new`,
/// adoption, and preflight; the app prepares it only when that flag is off.
///
/// Returns the replacement record only when the viewer must reattach. A
/// healthy session and a live model mismatch are deliberately left alone.
pub async fn restart_if_dead(
    spawn: &CoordinatorSpawn<'_>,
    supervisor_restart_churn_before: u32,
) -> Result<Option<CoordinatorTmuxRecord>> {
    match restart_if_dead_with_chat(spawn, supervisor_restart_churn_before).await? {
        CoordinatorSupervisorOutcome::Recreated(outcome) => Ok(Some(outcome.record)),
        CoordinatorSupervisorOutcome::Healthy | CoordinatorSupervisorOutcome::AdoptedChat { .. } => Ok(None),
    }
}

/// Like [`restart_if_dead`], returning chat service adoption and replacement
/// outcomes so the engine supervisor can track chat session health and
/// reconnect after restarts.
pub async fn restart_if_dead_with_chat(
    spawn: &CoordinatorSpawn<'_>,
    supervisor_restart_churn_before: u32,
) -> Result<CoordinatorSupervisorOutcome> {
    let Some(mut record) = spawn.work_db.coordinator_tmux_record_for_instance(spawn.instance_id)? else {
        return Ok(CoordinatorSupervisorOutcome::Healthy);
    };
    if !session_exists(spawn.tmux, &record.session_name).await? {
        return recreate_missing_session(spawn, &record, "tmux_supervisor", Some(supervisor_restart_churn_before))
            .await
            .map(CoordinatorSupervisorOutcome::Recreated);
    }
    verify_live_token_and_apply_options(spawn.tmux, &record).await?;
    let pane_dead = spawn
        .tmux
        .display_message(&record.session_name, DisplayField::PaneDead)
        .await?;
    if pane_dead.trim() != "1" {
        if record.backend == CoordinatorBackend::Chat {
            match chat_backend::evaluate_live_chat_session(
                spawn.work_db,
                spawn.tmux,
                spawn.instance_id,
                &record,
                spawn.working_directory,
                spawn.chat,
            )
            .await
            {
                chat_backend::LiveChatCheck::AlreadyLive(_) => {}
                chat_backend::LiveChatCheck::Adopted(chat_service) => {
                    record_live_pane_observation(spawn, &mut record).await;
                    if record.spawn_state == "intended" {
                        confirm_existing_intent(spawn.work_db, spawn.tmux, spawn.instance_id, &record).await?;
                        record.spawn_state = "created".to_owned();
                    }
                    spawn.refresh_session_directory_for_adoption();
                    maybe_nudge_prompt_change_with_chat_for_instance(
                        spawn.work_db,
                        spawn.instance_id,
                        spawn.tmux,
                        &record,
                        spawn.working_directory,
                        Some(&chat_service),
                    )
                    .await;
                    return Ok(CoordinatorSupervisorOutcome::AdoptedChat { record, chat_service });
                }
                chat_backend::LiveChatCheck::NeedsRecreate {
                    failed_check,
                    observed,
                    threshold,
                    process_disposition,
                    auth_state,
                } => {
                    tracing::warn!(%failed_check, %observed, "coordinator supervisor: chat backend unhealthy; recreating");
                    return recreate_unhealthy_live_session(
                        spawn,
                        &mut record,
                        UnhealthyLiveSession {
                            trigger: "tmux_supervisor",
                            liveness: CoordinatorLivenessEvidence {
                                verdict: "failed",
                                failed_check,
                                observed,
                                threshold,
                                auth_state,
                            },
                            existing_process_disposition: process_disposition,
                            supervisor_restart_churn_before: Some(supervisor_restart_churn_before),
                        },
                    )
                    .await
                    .map(CoordinatorSupervisorOutcome::Recreated);
                }
            }
        }
        record_live_pane_observation(spawn, &mut record).await;
        if record.spawn_state == "intended" {
            confirm_existing_intent(spawn.work_db, spawn.tmux, spawn.instance_id, &record).await?;
        }
        return Ok(CoordinatorSupervisorOutcome::Healthy);
    }
    recreate_unhealthy_live_session(
        spawn,
        &mut record,
        UnhealthyLiveSession {
            trigger: "tmux_supervisor",
            liveness: CoordinatorLivenessEvidence {
                verdict: "failed",
                failed_check: "tmux_pane_dead",
                observed: pane_dead,
                threshold: "0",
                auth_state: CoordinatorChatAuthState::Unknown,
            },
            existing_process_disposition: "already_exited_pane_dead",
            supervisor_restart_churn_before: Some(supervisor_restart_churn_before),
        },
    )
    .await
    .map(CoordinatorSupervisorOutcome::Recreated)
}

async fn verify_live_token_and_apply_options(tmux: &Tmux, record: &CoordinatorTmuxRecord) -> Result<()> {
    match tmux.show_environment(&record.session_name, SPAWN_TOKEN_ENV).await? {
        Some(token) if token == record.spawn_token => {
            crate::tmux_session_options::apply(tmux, &record.session_name)
                .await
                .context("applying Boss coordinator tmux session options")?;
            Ok(())
        }
        Some(_) => bail!("coordinator tmux token does not match the metadata singleton"),
        None => bail!("coordinator tmux session exists without the metadata singleton token"),
    }
}

async fn recreate_missing_session(
    spawn: &CoordinatorSpawn<'_>,
    record: &CoordinatorTmuxRecord,
    trigger: &'static str,
    supervisor_restart_churn_before: Option<u32>,
) -> Result<CoordinatorLifecycleOutcome> {
    let reason = if record.spawn_state == "intended" {
        record
            .pending_start_reason
            .as_deref()
            .and_then(CoordinatorStartReason::from_audit_label)
            .unwrap_or(CoordinatorStartReason::SessionMissing)
    } else {
        CoordinatorStartReason::SessionMissing
    };
    recreate_and_record(
        spawn,
        CoordinatorRecreateContext {
            path: CoordinatorRecreatePath {
                trigger,
                reason: reason.audit_label(),
            },
            liveness: CoordinatorLivenessEvidence {
                verdict: "failed",
                failed_check: "tmux_session_exists",
                observed: "false".to_owned(),
                threshold: "true",
                auth_state: CoordinatorChatAuthState::Unknown,
            },
            old_record: record,
            teardown: CoordinatorTeardown {
                kill_existing_session: false,
                existing_process_disposition: "session_absent",
            },
            supervisor_restart_churn_before,
        },
        reason,
    )
    .await
}

struct UnhealthyLiveSession {
    trigger: &'static str,
    liveness: CoordinatorLivenessEvidence,
    existing_process_disposition: &'static str,
    supervisor_restart_churn_before: Option<u32>,
}

async fn recreate_unhealthy_live_session(
    spawn: &CoordinatorSpawn<'_>,
    record: &mut CoordinatorTmuxRecord,
    info: UnhealthyLiveSession,
) -> Result<CoordinatorLifecycleOutcome> {
    if let Ok(old_pane_id) = spawn
        .tmux
        .display_message(&record.session_name, DisplayField::PaneId)
        .await
    {
        record.pane_id = Some(old_pane_id);
    }
    recreate_and_record(
        spawn,
        CoordinatorRecreateContext {
            path: CoordinatorRecreatePath {
                trigger: info.trigger,
                reason: CoordinatorStartReason::PaneDead.audit_label(),
            },
            liveness: info.liveness,
            old_record: record,
            teardown: CoordinatorTeardown {
                kill_existing_session: true,
                existing_process_disposition: info.existing_process_disposition,
            },
            supervisor_restart_churn_before: info.supervisor_restart_churn_before,
        },
        CoordinatorStartReason::PaneDead,
    )
    .await
}

async fn record_live_pane_observation(spawn: &CoordinatorSpawn<'_>, record: &mut CoordinatorTmuxRecord) {
    match spawn
        .tmux
        .display_message(&record.session_name, DisplayField::PaneId)
        .await
    {
        Ok(pane_id) => {
            record.pane_id = Some(pane_id.clone());
            match spawn.work_db.record_coordinator_tmux_liveness_pass_for_instance(
                spawn.instance_id,
                &record.spawn_token,
                &pane_id,
            ) {
                Ok(true) => record.liveness_passed_at = Some(boss_engine_utils::epoch_time::now_epoch_secs()),
                Ok(false) => {
                    tracing::warn!("coordinator tmux: healthy liveness observation belonged to a replaced session")
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "coordinator tmux: failed to persist healthy liveness observation");
                }
            }
        }
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "coordinator tmux: failed to read healthy pane identity");
        }
    }
}

/// Recreate the coordinator after an explicit UI confirmation — either a
/// model-mismatch replacement or an operator-initiated reset. The expected
/// token prevents a delayed confirmation from killing a newer session
/// created by a concurrent restart recovery. `reason` is recorded to the
/// audit log so a manual reset is distinguishable there both from the
/// automatic model-mismatch path and from a crash/session-loss restart.
pub async fn recreate_after_confirmation(
    spawn: &CoordinatorSpawn<'_>,
    expected_spawn_token: &str,
    reason: CoordinatorRecreateReason,
    force_without_handoff: bool,
) -> Result<CoordinatorTmuxRecord> {
    recreate_after_confirmation_with_chat(spawn, expected_spawn_token, reason, force_without_handoff)
        .await
        .map(|outcome| outcome.record)
}

/// Non-destructive target preflight called before disturbing a live coordinator
/// during a driver switch or confirmed replacement. Validates flag/backend
/// compatibility, binaries, instructions, and (for Codex) OAuth readiness without
/// mutating source auth or creating a generation.
pub async fn preflight_target_without_disturbing_source(spawn: &CoordinatorSpawn<'_>) -> Result<()> {
    if spawn.model.trim().is_empty() {
        bail!("coordinator model may not be empty");
    }
    spawn.ensure_session_directory()?;
    let driver = spawn.chat.map(|ctx| ctx.driver).unwrap_or_default();
    codex_backend::validate_selection(driver, spawn.chat)?;
    anyhow::ensure!(
        driver != crate::work::CoordinatorDriver::Codex || spawn.backend == CoordinatorBackend::Chat,
        "Codex coordinator requires the chat backend"
    );
    if spawn.backend == CoordinatorBackend::Chat {
        let _ = chat_backend::resolve_host_socket_path(spawn.create_tmux, spawn.chat)?;
        let _ = chat_backend::resolve_generation_store_root(spawn.create_tmux, spawn.chat)?;
        match driver {
            crate::work::CoordinatorDriver::Codex => {
                codex_backend::preflight_target(spawn.working_directory, spawn.chat).await?;
            }
            crate::work::CoordinatorDriver::Claude => {
                chat_backend::reject_claude_temp_session_dir(spawn.working_directory)?;
                let _ = chat_backend::run_preflight(spawn.chat).await?;
            }
        }
    } else {
        crate::driver::initial_prompt::warm_preflight()
            .await
            .context("checking python3 for coordinator terminal input")?;
    }
    Ok(())
}

/// Like [`recreate_after_confirmation`], also returning the started
/// [`ChatService`] when the replacement session runs on the chat backend.
pub async fn recreate_after_confirmation_with_chat(
    spawn: &CoordinatorSpawn<'_>,
    expected_spawn_token: &str,
    reason: CoordinatorRecreateReason,
    force_without_handoff: bool,
) -> Result<CoordinatorLifecycleOutcome> {
    let mut record = spawn
        .work_db
        .coordinator_tmux_record_for_instance(spawn.instance_id)?
        .ok_or_else(|| anyhow!("no coordinator tmux record exists"))?;
    let token_matches = record.spawn_token == expected_spawn_token
        || (force_without_handoff
            && record.spawn_state == "intended"
            && record.previous_spawn_token.as_deref() == Some(expected_spawn_token));
    if !token_matches {
        bail!("coordinator changed before confirmation; refresh and confirm the current session instead");
    }
    let mut kill_existing_session = false;
    if session_exists(spawn.tmux, &record.session_name).await? {
        match spawn
            .tmux
            .show_environment(&record.session_name, SPAWN_TOKEN_ENV)
            .await?
        {
            Some(token) if token == record.spawn_token => {
                record.pane_id = Some(
                    spawn
                        .tmux
                        .display_message(&record.session_name, DisplayField::PaneId)
                        .await?,
                );
                kill_existing_session = true;
            }
            Some(_) => bail!("coordinator tmux token does not match the metadata singleton"),
            None => bail!("coordinator tmux session exists without the metadata singleton token"),
        }
    }
    let (trigger, failed_check, observed, threshold) = match reason {
        CoordinatorRecreateReason::ContextSizeRotation => (
            "context_size_rotation",
            "coordinator_context_size",
            "exceeded".to_owned(),
            size_rotation::COORDINATOR_SIZE_ROTATION_THRESHOLD_LABEL,
        ),
        CoordinatorRecreateReason::ModelMismatch
        | CoordinatorRecreateReason::OperatorReset
        | CoordinatorRecreateReason::AutoUpgrade => (
            "operator_confirmation",
            "operator_confirmation",
            "confirmed".to_owned(),
            "explicit_confirmation_required",
        ),
    };
    recreate_and_record(
        spawn,
        CoordinatorRecreateContext {
            path: CoordinatorRecreatePath {
                trigger,
                reason: CoordinatorStartReason::Recreate(reason).audit_label(),
            },
            liveness: CoordinatorLivenessEvidence {
                verdict: "not_evaluated",
                failed_check,
                observed,
                threshold,
                auth_state: CoordinatorChatAuthState::Unknown,
            },
            old_record: &record,
            teardown: CoordinatorTeardown {
                kill_existing_session,
                existing_process_disposition: if kill_existing_session {
                    "live_when_terminated"
                } else {
                    "session_absent"
                },
            },
            supervisor_restart_churn_before: None,
        },
        if force_without_handoff {
            CoordinatorStartReason::RecreateWithoutHandoff(reason)
        } else {
            CoordinatorStartReason::Recreate(reason)
        },
    )
    .await
}

async fn reconcile_existing(
    spawn: &CoordinatorSpawn<'_>,
    mut record: CoordinatorTmuxRecord,
) -> Result<CoordinatorLifecycleOutcome> {
    let mut timing = crate::startup_timing::StartupTimeline::begin_runtime("coordinator_session_adoption");
    if !session_exists(spawn.tmux, &record.session_name).await? {
        return recreate_missing_session(spawn, &record, "attach_reconcile", None).await;
    }
    timing.mark("session_exists");
    verify_live_token_and_apply_options(spawn.tmux, &record).await?;
    timing.mark("token_and_options");
    let pane_dead = spawn
        .tmux
        .display_message(&record.session_name, DisplayField::PaneDead)
        .await?;
    timing.mark("pane_liveness");
    if pane_dead.trim() == "1" {
        return recreate_unhealthy_live_session(
            spawn,
            &mut record,
            UnhealthyLiveSession {
                trigger: "attach_reconcile",
                liveness: CoordinatorLivenessEvidence {
                    verdict: "failed",
                    failed_check: "tmux_pane_dead",
                    observed: pane_dead,
                    threshold: "0",
                    auth_state: CoordinatorChatAuthState::Unknown,
                },
                existing_process_disposition: "already_exited_pane_dead",
                supervisor_restart_churn_before: None,
            },
        )
        .await;
    }
    let chat_service = if record.backend == CoordinatorBackend::Chat {
        match chat_backend::evaluate_live_chat_session(
            spawn.work_db,
            spawn.tmux,
            spawn.instance_id,
            &record,
            spawn.working_directory,
            spawn.chat,
        )
        .await
        {
            chat_backend::LiveChatCheck::AlreadyLive(service) | chat_backend::LiveChatCheck::Adopted(service) => {
                Some(service)
            }
            chat_backend::LiveChatCheck::NeedsRecreate {
                failed_check,
                observed,
                threshold,
                process_disposition,
                auth_state,
            } => {
                tracing::warn!(%failed_check, %observed, "coordinator attach reconcile: chat backend unhealthy; recreating visibly");
                return recreate_unhealthy_live_session(
                    spawn,
                    &mut record,
                    UnhealthyLiveSession {
                        trigger: "attach_reconcile",
                        liveness: CoordinatorLivenessEvidence {
                            verdict: "failed",
                            failed_check,
                            observed,
                            threshold,
                            auth_state,
                        },
                        existing_process_disposition: process_disposition,
                        supervisor_restart_churn_before: None,
                    },
                )
                .await;
            }
        }
    } else {
        None
    };
    if record.spawn_state == "intended" {
        confirm_existing_intent(spawn.work_db, spawn.tmux, spawn.instance_id, &record).await?;
        record.spawn_state = "created".to_owned();
    }
    if let Some(app_pid) = spawn.app_pid {
        // Session-scoped only: future panes inherit this value. The live
        // coordinator process still has its original `BOSS_APP_PID` until a
        // reset or respawn starts a new process.
        spawn
            .tmux
            .set_environment(&record.session_name, APP_PID_ENV, Some(&app_pid.to_string()))
            .await
            .context("refreshing coordinator BOSS_APP_PID on app attach")?;
    }
    record_live_pane_observation(spawn, &mut record).await;
    timing.mark("adopt_backend_and_identity");
    seed_claude_version_baseline_if_missing(spawn.work_db, spawn.instance_id, &mut record, spawn.version_probe).await;
    timing.mark("version_baseline");
    spawn.refresh_session_directory_for_adoption();
    timing.mark("session_directory_refresh");
    maybe_nudge_prompt_change_with_chat_for_instance(
        spawn.work_db,
        spawn.instance_id,
        spawn.tmux,
        &record,
        spawn.working_directory,
        chat_service.as_ref(),
    )
    .await;
    timing.mark("prompt_nudge");
    Ok(CoordinatorLifecycleOutcome { record, chat_service })
}

async fn session_exists(tmux: &Tmux, name: &str) -> Result<bool> {
    Ok(tmux.list_sessions().await?.iter().any(|session| session.name == name))
}

/// Bound on probing the retired `-L boss` server. A hung legacy tmux must
/// not hold `coordinator_tmux_lock` (supervisor recovery, reset recreation)
/// indefinitely; timeout is treated as "not there".
const LEGACY_SESSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Returns `socket_tmux` when it hosts the coordinator; otherwise
/// `legacy_tmux` if the pre-move server has one (probe bounded by
/// `LEGACY_SESSION_PROBE_TIMEOUT`, timeout treated as absent), else
/// `socket_tmux`. A duplicate session on the legacy server is ignored
/// when the durable socket already has the coordinator.
///
/// Every coordinator lifecycle entry point (`ensure_for_attach`,
/// `restart_if_dead`, `recreate_after_confirmation`) takes a single `&Tmux`
/// and, before this routing existed, every caller always passed the socket
/// handle. That meant `session_exists(tmux, ...)` reported "absent" for a
/// coordinator the boot-time drain had adopted on the legacy server (it
/// lives on a different server entirely), so the supervisor's restart loop
/// would spawn a brand-new coordinator on the socket on top of the still-live
/// legacy one — two agents driving the same `state.db`. Calling this once,
/// before invoking any lifecycle function, and passing its result through
/// for that call routes every check (`session_exists`, `show_environment`,
/// `kill_session_verified`, `new_session`) at the server that actually holds
/// the session when only one exists, so a lone legacy coordinator is
/// recovered/replaced in place rather than shadowed by a second one.
///
/// `legacy_tmux` is `None` when the caller could not build a legacy handle
/// (e.g. no resolved tmux executable yet) — in that case this always
/// returns `socket_tmux`, matching the engine's pre-migration behavior.
pub async fn resolve_active_handle<'a>(socket_tmux: &'a Tmux, legacy_tmux: Option<&'a Tmux>) -> &'a Tmux {
    let Some(legacy) = legacy_tmux else {
        return socket_tmux;
    };
    // Once the durable server has the coordinator, an unrelated retired
    // server must not delay reset, supervisor recovery or app attachment.
    if matches!(session_exists(socket_tmux, COORDINATOR_SESSION_NAME).await, Ok(true)) {
        return socket_tmux;
    }
    match tokio::time::timeout(
        LEGACY_SESSION_PROBE_TIMEOUT,
        session_exists(legacy, COORDINATOR_SESSION_NAME),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow!("legacy -L boss server probe timed out")))
    {
        Ok(true) => {
            tracing::warn!(
                "coordinator tmux: a live coordinator session survives on the pre-move -L boss server; \
                 routing this lifecycle call through it instead of the durable socket so the engine does \
                 not spawn a second live coordinator on top of it",
            );
            legacy
        }
        Ok(false) => socket_tmux,
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "coordinator tmux: failed to probe the legacy -L boss server for a surviving coordinator \
                 session (best-effort); assuming it is not there",
            );
            socket_tmux
        }
    }
}

/// Read the detached coordinator pane's real pid for the engine's trust
/// root. A Ghostty surface attached to tmux is only a client and must not be
/// recorded here.
pub async fn pane_pid(tmux: &Tmux, record: &CoordinatorTmuxRecord) -> Result<libc::pid_t> {
    let raw = tmux
        .display_message(&record.session_name, DisplayField::PanePid)
        .await?;
    let pid = raw
        .parse::<libc::pid_t>()
        .with_context(|| format!("parsing coordinator pane pid {raw:?}"))?;
    if pid <= 0 {
        bail!("coordinator pane pid is not positive: {pid}");
    }
    Ok(pid)
}

/// [`pane_pid`], refusing any pane that fails the token-verified liveness
/// probe. Secondary panes run with `remain-on-exit`, so a pane whose process
/// exited still reports that PID, which the OS may since have given to an
/// unrelated process.
pub async fn live_pane_pid(tmux: &Tmux, record: &CoordinatorTmuxRecord) -> Result<libc::pid_t> {
    match boss_tmux::probe_pane(tmux, &record.session_name, &record.spawn_token).await {
        boss_tmux::PaneProbe::Alive => pane_pid(tmux, record).await,
        boss_tmux::PaneProbe::Absent => bail!("coordinator pane {} is absent", record.session_name),
        boss_tmux::PaneProbe::ForeignToken => {
            bail!("coordinator pane {} carries a foreign spawn token", record.session_name)
        }
        boss_tmux::PaneProbe::Dead { status } => {
            bail!(
                "coordinator pane {} is dead (status: {})",
                record.session_name,
                status.as_deref().unwrap_or("none")
            )
        }
        boss_tmux::PaneProbe::Unreadable { stage, error } => {
            Err(error).with_context(|| format!("probing coordinator pane {} ({stage})", record.session_name))
        }
    }
}

async fn confirm_existing_intent(
    work_db: &WorkDb,
    tmux: &Tmux,
    instance_id: &str,
    record: &CoordinatorTmuxRecord,
) -> Result<()> {
    tmux.set_option(&record.session_name, SPAWN_TOKEN_OPTION, &record.spawn_token)
        .await
        .context("repairing coordinator token mirror after interrupted creation")?;
    tmux.set_option(&record.session_name, "remain-on-exit", "on")
        .await
        .context("repairing coordinator remain-on-exit option")?;
    if !work_db.record_coordinator_tmux_session_created_for_instance(instance_id, &record.spawn_token)? {
        bail!("coordinator intent changed while repairing its creation record");
    }
    Ok(())
}

pub use chat_backend::{coordinator_adapter_update_available, probe_installed_adapter_version};

/// Tracks continuous idleness of secondary `device:<id>` coordinator instances
/// so the engine can reap quiet instances after `T_idle` when `client_api_limits`
/// is enabled. `main` is never tracked or returned as due.
#[derive(Debug, Default)]
pub struct SecondaryIdleTracker {
    entries: std::collections::BTreeMap<String, SecondaryIdleEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SecondaryIdleEntry {
    generation_id: String,
    idle_since: std::time::Instant,
    activity_marker: (u64, u64),
}

impl SecondaryIdleTracker {
    /// Clears all tracked idle windows (e.g. when `client_api_limits` is turned
    /// off so re-enabling starts a fresh window rather than reaping immediately).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Drops tracking for instances that are no longer live.
    pub fn retain_live(&mut self, live_ids: &std::collections::BTreeSet<String>) {
        self.entries.retain(|id, _| live_ids.contains(id));
    }

    /// Records one observation of `instance_id` and returns `true` when the
    /// same `generation_id` has remained continuously quiescent with an
    /// unchanged `(last_wire_seq, last_intent_seq)` marker for at least
    /// `idle_timeout`. Never returns `true` for `main`.
    pub fn observe(
        &mut self,
        instance_id: &str,
        generation_id: &str,
        quiescent: bool,
        activity_marker: (u64, u64),
        now: std::time::Instant,
        idle_timeout: Duration,
    ) -> bool {
        if instance_id == crate::work::MAIN_COORDINATOR_INSTANCE_ID || !quiescent {
            self.entries.remove(instance_id);
            return false;
        }
        match self.entries.get_mut(instance_id) {
            Some(entry) if entry.generation_id == generation_id && entry.activity_marker == activity_marker => {
                now.saturating_duration_since(entry.idle_since) >= idle_timeout
            }
            Some(entry) => {
                entry.generation_id.clear();
                entry.generation_id.push_str(generation_id);
                entry.idle_since = now;
                entry.activity_marker = activity_marker;
                false
            }
            None => {
                self.entries.insert(
                    instance_id.to_owned(),
                    SecondaryIdleEntry {
                        generation_id: generation_id.to_owned(),
                        idle_since: now,
                        activity_marker,
                    },
                );
                false
            }
        }
    }

    /// Removes a reaped instance so a later respawn starts a fresh idle window.
    pub fn remove(&mut self, instance_id: &str) {
        self.entries.remove(instance_id);
    }

    pub fn tracked_count(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod secondary_idle_tracker_tests {
    use super::SecondaryIdleTracker;
    use std::time::{Duration, Instant};

    #[test]
    fn never_reaps_main_and_resets_on_activity_generation_or_clear() {
        let start = Instant::now();
        let timeout = Duration::from_secs(60 * 60);
        let mut tracker = SecondaryIdleTracker::default();

        assert!(!tracker.observe("main", "gen-1", true, (1, 1), start, timeout));
        assert!(!tracker.observe("main", "gen-1", true, (1, 1), start + timeout * 2, timeout));

        assert!(!tracker.observe("device:a", "gen-1", true, (10, 2), start, timeout));
        assert!(!tracker.observe(
            "device:a",
            "gen-1",
            true,
            (10, 2),
            start + Duration::from_secs(59 * 60),
            timeout
        ));
        assert!(tracker.observe("device:a", "gen-1", true, (10, 2), start + timeout, timeout));

        // Replacing the generation with identical initial counters starts a fresh idle window.
        assert!(!tracker.observe("device:a", "gen-2", true, (10, 2), start + timeout * 2, timeout));
        assert!(!tracker.observe(
            "device:a",
            "gen-2",
            true,
            (10, 2),
            start + timeout * 2 + Duration::from_secs(10),
            timeout
        ));
        assert!(tracker.observe("device:a", "gen-2", true, (10, 2), start + timeout * 3, timeout));

        // Activity marker advancing between samples starts a fresh idle window.
        assert!(!tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 4, timeout));
        assert!(!tracker.observe(
            "device:a",
            "gen-2",
            true,
            (11, 2),
            start + timeout * 4 + Duration::from_secs(10),
            timeout
        ));
        assert!(tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 5, timeout));

        // Becoming busy or clearing resets the tracked window.
        assert!(!tracker.observe("device:a", "gen-2", false, (11, 2), start + timeout * 6, timeout));
        assert!(!tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 6, timeout));
        tracker.clear();
        assert!(!tracker.observe("device:a", "gen-2", true, (11, 2), start + timeout * 7, timeout));
    }
}

#[cfg(test)]
mod tests;
