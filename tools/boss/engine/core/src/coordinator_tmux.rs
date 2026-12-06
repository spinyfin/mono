//! Engine-owned lifecycle for the durable coordinator tmux session.
//!
//! The coordinator is deliberately not a `work_runs` row: it has no slot,
//! workspace, or execution. Its durable pointer is instead the metadata
//! singleton managed by [`crate::work::WorkDb`]. The write ordering remains
//! identical to a worker session: commit `intended`, create with the token in
//! the atomic tmux environment, mirror/confirm, then mark `created`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_engine_coordinator_chat::ChatService;
use boss_protocol::{CoordinatorBackend, CoordinatorChatAuthState, CoordinatorRecreateReason};
use boss_tmux::{DisplayField, KillSessionOutcome, NewSession, Tmux};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::audit;
use crate::coordinator_handoff::{self, CoordinatorStartReason, HandoffState, PreviousSession, StartBriefInputs};
use crate::engine_control::generate_token;
use crate::spawn_flow::TMUX_SESSION_SCHEMA;
use crate::tmux_session_options::insert_color_environment;
use crate::work::{CoordinatorTmuxRecord, WorkDb};

pub mod chat_backend;
pub mod chat_delivery;
pub mod inbox;
pub mod reset_handoff;

pub use chat_backend::{CoordinatorLifecycleOutcome, CoordinatorSupervisorOutcome};

pub const COORDINATOR_SESSION_NAME: &str = "boss-coordinator";
const SPAWN_TOKEN_ENV: &str = "BOSS_SPAWN_TOKEN";
const FRONTEND_SOCKET_ENV: &str = "BOSS_SOCKET_PATH";
const SESSION_SCHEMA_ENV: &str = "BOSS_SESSION_SCHEMA";
const APP_PID_ENV: &str = "BOSS_APP_PID";
const SPAWN_TOKEN_OPTION: &str = "@boss_spawn_token";

/// Filename of the coordinator's rendered instructions, written into
/// `working_directory` by the app on every launch (see `bossSystemPrompt`
/// in `BossPaneModel.swift`). The re-read nudge hashes this file's
/// *content* — never its mtime or size, since the app unconditionally
/// rewrites it on every launch regardless of whether the content changed.
const RENDERED_PROMPT_FILENAME: &str = "CLAUDE.md";

/// Metadata key for the content hash of the rendered prompt as of the last
/// successfully sent re-read nudge (or the baseline seeded at session
/// creation / first adoption with no recorded hash). Absent means this
/// coordinator predates the feature or seeding never persisted — an
/// adoption with no recorded baseline seeds the current hash and returns
/// without sending, because there is no evidence the prompt changed.
const PROMPT_NUDGE_HASH_KEY: &str = "coordinator.prompt_nudge_hash";

/// Dependency-injected probe for the installed `claude` binary's version,
/// mirroring the `Tmux` injection this module already uses elsewhere.
/// Threading this in (rather than `start_new` shelling out directly) keeps
/// every lifecycle function in this module hermetic under test — see
/// [`RealClaudeVersionProbe`] for the production implementation and
/// [`coordinator_update_available`] for why the *comparison* is a separate,
/// fully pure function.
#[async_trait::async_trait]
pub trait ClaudeVersionProbe: Send + Sync {
    async fn probe(&self) -> Option<String>;
}

/// Production probe: shells out to `claude --version` with a bounded
/// timeout. See [`probe_installed_claude_version`].
pub struct RealClaudeVersionProbe;

#[async_trait::async_trait]
impl ClaudeVersionProbe for RealClaudeVersionProbe {
    async fn probe(&self) -> Option<String> {
        probe_installed_claude_version().await
    }
}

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
    pub(crate) model: &'a str,
    pub(crate) effort: Option<&'a str>,
    pub(crate) working_directory: &'a Path,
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
    let result = start_new(spawn, reason).await;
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
    match spawn.work_db.coordinator_tmux_record()? {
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
/// creation remains tied to app registration, after the app has prepared the
/// coordinator's isolated session directory.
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
    let Some(mut record) = spawn.work_db.coordinator_tmux_record()? else {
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
                        confirm_existing_intent(spawn.work_db, spawn.tmux, &record).await?;
                        record.spawn_state = "created".to_owned();
                    }
                    maybe_nudge_prompt_change_with_chat(
                        spawn.work_db,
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
            confirm_existing_intent(spawn.work_db, spawn.tmux, &record).await?;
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
            match spawn
                .work_db
                .record_coordinator_tmux_liveness_pass(&record.spawn_token, &pane_id)
            {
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

/// Consecutive-failure tracker for the coordinator tmux supervisor.
///
/// Counts consecutive failed supervisor passes. A failed pass
/// (`restart_if_dead` returning `Err`, or a session directory that cannot
/// be resolved) increments; a healthy or recovered pass resets the count.
/// Reaching `LIMIT` raises the operator-facing restart-failure ceiling
/// attention once per streak.
///
/// The count is consecutive, not windowed: the supervisor already backs off
/// a full minute between hard failures, so a wall-clock window of that same
/// minute would reset the counter on every retry and the ceiling would still
/// never fire.
///
/// Separately tracks consecutive *successful* restarts (`Ok(Some(record))`
/// from `restart_if_dead`): a coordinator whose `claude` child exits
/// immediately (bad model, expired auth, `claude` missing from `PATH`) kills
/// and recreates the tmux session on every pass, which is a technically
/// successful restart and never touches the failure counter above. Left
/// unchecked that churns forever with no backoff and no operator signal, so
/// `record_restart` gives that path its own escalating backoff and its own
/// ceiling attention, reset only by a genuinely idle pass (`Ok(None)`).
pub struct CoordinatorRestartFailures {
    consecutive_failures: u32,
    ceiling_notified: bool,
    restart_churn: u32,
    restart_churn_notified: bool,
}

/// What the supervisor should do after recording a failed pass.
pub struct RestartFailureDecision {
    pub delay: Duration,
    /// Raise the operator attention; true only the first time we reach the ceiling.
    pub notify: bool,
}

/// What the supervisor should do after recording a successful restart.
pub struct RestartChurnDecision {
    pub delay: Duration,
    /// Raise the operator attention; true only the first time we reach the ceiling.
    pub notify: bool,
}

impl Default for CoordinatorRestartFailures {
    fn default() -> Self {
        Self::new()
    }
}

impl CoordinatorRestartFailures {
    pub const LIMIT: u32 = 5;
    pub const BACKOFF_CAP: Duration = Duration::from_secs(60);

    pub fn new() -> Self {
        Self {
            consecutive_failures: 0,
            ceiling_notified: false,
            restart_churn: 0,
            restart_churn_notified: false,
        }
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn restart_churn(&self) -> u32 {
        self.restart_churn
    }

    /// Record a genuinely healthy pass: no restart was needed. Resets both
    /// the failure counter and the restart-churn counter.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.ceiling_notified = false;
        self.restart_churn = 0;
        self.restart_churn_notified = false;
    }

    /// Record a failed pass (`Err`, or session directory not ready). The
    /// retry cadence stays flat at `BACKOFF_CAP` once the ceiling is
    /// reached — the supervisor keeps retrying, it does not pause.
    pub fn record_failure(&mut self) -> RestartFailureDecision {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures < Self::LIMIT {
            return RestartFailureDecision {
                delay: Self::BACKOFF_CAP,
                notify: false,
            };
        }
        let notify = !self.ceiling_notified;
        self.ceiling_notified = true;
        RestartFailureDecision {
            delay: Self::BACKOFF_CAP,
            notify,
        }
    }

    /// Record a successful kill-and-recreate (`Ok(Some(record))`). This is
    /// not an `Err`, so it resets the hard-failure counter, but it escalates
    /// its own backoff (2s, 4s, 8s, 16s, 32s, capped at `BACKOFF_CAP`) so a
    /// crash-looping `claude` child cannot respawn every 2s forever, and
    /// raises its own ceiling attention once per streak.
    pub fn record_restart(&mut self) -> RestartChurnDecision {
        self.consecutive_failures = 0;
        self.ceiling_notified = false;
        self.restart_churn = self.restart_churn.saturating_add(1);
        let delay = Self::churn_backoff(self.restart_churn);
        if self.restart_churn < Self::LIMIT {
            return RestartChurnDecision { delay, notify: false };
        }
        let notify = !self.restart_churn_notified;
        self.restart_churn_notified = true;
        RestartChurnDecision { delay, notify }
    }

    pub(crate) fn churn_backoff(count: u32) -> Duration {
        let secs = 2u64.saturating_pow(count.min(6));
        Duration::from_secs(secs).min(Self::BACKOFF_CAP)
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
        .coordinator_tmux_record()?
        .ok_or_else(|| anyhow!("no coordinator tmux record exists"))?;
    if record.spawn_token != expected_spawn_token {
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
    recreate_and_record(
        spawn,
        CoordinatorRecreateContext {
            path: CoordinatorRecreatePath {
                trigger: "operator_confirmation",
                reason: CoordinatorStartReason::Recreate(reason).audit_label(),
            },
            liveness: CoordinatorLivenessEvidence {
                verdict: "not_evaluated",
                failed_check: "operator_confirmation",
                observed: "confirmed".to_owned(),
                threshold: "explicit_confirmation_required",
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
    if !session_exists(spawn.tmux, &record.session_name).await? {
        return recreate_missing_session(spawn, &record, "attach_reconcile", None).await;
    }
    verify_live_token_and_apply_options(spawn.tmux, &record).await?;
    let pane_dead = spawn
        .tmux
        .display_message(&record.session_name, DisplayField::PaneDead)
        .await?;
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
        confirm_existing_intent(spawn.work_db, spawn.tmux, &record).await?;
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
    seed_claude_version_baseline_if_missing(spawn.work_db, &mut record, spawn.version_probe).await;
    maybe_nudge_prompt_change_with_chat(
        spawn.work_db,
        spawn.tmux,
        &record,
        spawn.working_directory,
        chat_service.as_ref(),
    )
    .await;
    Ok(CoordinatorLifecycleOutcome { record, chat_service })
}

/// An adopted session that predates version tracking has no trustworthy
/// launch-version evidence. Seed it from a single current probe so this
/// upgrade cycle fails closed; later upgrades compare against that honest
/// baseline. This mirrors `seed_prompt_nudge_baseline`: best effort probe,
/// durable seed, and never overwrite an existing baseline. A failed probe
/// yields no information at all, so nothing is written and the next
/// adoption retries — writing an empty value here would be indistinguishable
/// from a real baseline and would permanently block future seeding attempts
/// (see `coordinator_tmux_claude_version_is_missing`'s doc comment: an empty
/// value is intentionally *not* treated as missing).
async fn seed_claude_version_baseline_if_missing(
    work_db: &WorkDb,
    record: &mut CoordinatorTmuxRecord,
    version_probe: &dyn ClaudeVersionProbe,
) {
    let is_missing = match work_db.coordinator_tmux_claude_version_is_missing() {
        Ok(is_missing) => is_missing,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator claude version baseline: failed to check whether a baseline is missing"
            );
            return;
        }
    };
    if !is_missing {
        return;
    }
    let Some(current_version) = version_probe.probe().await else {
        return;
    };
    match work_db.seed_coordinator_tmux_claude_version_if_absent(Some(&current_version)) {
        Ok(seeded) => {
            if seeded {
                record.launched_claude_version = Some(current_version);
            }
        }
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator claude version baseline: failed to seed baseline for adopted session"
            );
        }
    }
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

async fn confirm_existing_intent(work_db: &WorkDb, tmux: &Tmux, record: &CoordinatorTmuxRecord) -> Result<()> {
    tmux.set_option(&record.session_name, SPAWN_TOKEN_OPTION, &record.spawn_token)
        .await
        .context("repairing coordinator token mirror after interrupted creation")?;
    tmux.set_option(&record.session_name, "remain-on-exit", "on")
        .await
        .context("repairing coordinator remain-on-exit option")?;
    if !work_db.record_coordinator_tmux_session_created(&record.spawn_token)? {
        bail!("coordinator intent changed while repairing its creation record");
    }
    Ok(())
}

/// Content hash of the rendered prompt the coordinator actually reads.
/// Deliberately not mtime/size-based — see [`RENDERED_PROMPT_FILENAME`].
///
/// The hash is only meaningful once the app has prepared the session
/// directory for this launch (rewritten `CLAUDE.md` into
/// `working_directory`). Engine attach hashes this file after app
/// registration; coordinator creation already depends on that same
/// ordering.
fn hash_rendered_prompt(working_directory: &Path) -> Result<String> {
    let path = working_directory.join(RENDERED_PROMPT_FILENAME);
    let contents =
        std::fs::read(&path).with_context(|| format!("reading rendered coordinator prompt at {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&contents);
    Ok(format!("{:x}", hasher.finalize()))
}

/// A coordinator session just created by [`start_new`] already has the
/// current prompt, so its nudge baseline is seeded to match — otherwise
/// the very next adoption of this same session would spuriously nudge it
/// to re-read the instructions it just started with. Best-effort: a
/// failure here costs one avoidable nudge later, never a wrong or lost
/// one, so it must never fail session creation.
fn seed_prompt_nudge_baseline(work_db: &WorkDb, working_directory: &Path) {
    match hash_rendered_prompt(working_directory) {
        Ok(hash) => {
            if let Err(error) = work_db.set_metadata(PROMPT_NUDGE_HASH_KEY, &hash) {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "coordinator prompt nudge: failed to seed baseline hash for freshly created session"
                );
            }
        }
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator prompt nudge: failed to hash rendered prompt while seeding baseline"
            );
        }
    }
}

/// Nudge an *adopted* coordinator session to re-read its instructions when the
/// rendered prompt changed. Best-effort and non-fatal; failure before acceptance
/// leaves the stored hash unchanged so the next restart retries. Terminal `send_keys` only
/// proves pty acceptance (`"sent"`); chat acceptance proves a durable intent
/// (`"queued"`), with wire confirmation audited separately. The hash advances
/// at acceptance, so a later chat send failure does not trigger another nudge
/// on attach. Restart recovery replays still-pending durable intents instead.
async fn maybe_nudge_prompt_change_with_chat(
    work_db: &WorkDb,
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
    working_directory: &Path,
    service: Option<&ChatService>,
) {
    let current_hash = match hash_rendered_prompt(working_directory) {
        Ok(hash) => hash,
        Err(error) => {
            let error = format!("{error:#}");
            tracing::error!(%error, "coordinator prompt nudge: could not hash rendered prompt; skipping");
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": "skipped", "reason": "hash_unavailable", "error": error}),
            );
            return;
        }
    };
    let last_nudged_hash = match work_db.get_metadata(PROMPT_NUDGE_HASH_KEY) {
        Ok(value) => value,
        Err(error) => {
            let error = format!("{error:#}");
            tracing::warn!(%error, "coordinator prompt nudge: could not read last-nudged hash; skipping");
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": "skipped", "reason": "metadata_unavailable", "error": error}),
            );
            return;
        }
    };
    let Some(last_nudged_hash) = last_nudged_hash else {
        // No recorded baseline: establish the current hash and do not send.
        if let Err(error) = work_db.set_metadata(PROMPT_NUDGE_HASH_KEY, &current_hash) {
            tracing::warn!(error = %format!("{error:#}"), "coordinator prompt nudge: failed to seed baseline hash");
        }
        return;
    };
    if last_nudged_hash == current_hash {
        return;
    }

    let prompt_path = working_directory.join(RENDERED_PROMPT_FILENAME);
    let message = format!(
        "Your coordinator instructions changed since this session started. Re-read {} now and follow the updated instructions.",
        prompt_path.display()
    );
    let (sent, outcome_ok, outcome_unpersisted) = match record.backend {
        CoordinatorBackend::Chat => (
            chat_delivery::deliver_prompt_change_nudge(service, record, &message).await,
            "queued",
            "queued_unpersisted",
        ),
        CoordinatorBackend::Terminal => {
            let markers = crate::driver::DriverRegistry::default()
                .require("claude")
                .expect("the coordinator driver is registered")
                .blocking_dialog_markers();
            let tmux = tmux.clone().with_blocking_dialog_markers(markers);
            (
                tmux.send_keys(&record.session_name, &message).await,
                "sent",
                "sent_unpersisted",
            )
        }
    };
    match sent {
        Ok(()) => {
            if let Err(error) = work_db.set_metadata(PROMPT_NUDGE_HASH_KEY, &current_hash) {
                let error = format!("{error:#}");
                tracing::error!(%error, "coordinator prompt nudge: accepted but failed to persist new hash");
                audit::record_event(
                    "coordinator_prompt_nudge",
                    &json!({"outcome": outcome_unpersisted, "session_name": record.session_name, "error": error}),
                );
                return;
            }
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": outcome_ok, "session_name": record.session_name}),
            );
            tracing::info!(
                session_name = %record.session_name,
                outcome = outcome_ok,
                "coordinator prompt nudge accepted: instructions changed since session start"
            );
        }
        Err(error) => {
            audit::record_event(
                "coordinator_prompt_nudge",
                &json!({"outcome": "failed", "session_name": record.session_name, "error": format!("{error:#}")}),
            );
            tracing::error!(
                error = %format!("{error:#}"),
                session_name = %record.session_name,
                "coordinator prompt nudge: send failed; stored hash left unchanged so the next restart retries"
            );
        }
    }
}

/// Create a fresh coordinator session. `reason` says why the previous one
/// (if any) is being replaced; it is rendered into the session-start
/// handoff brief the new session receives as its initial prompt (see
/// [`prepare_session_start_brief`]).
async fn start_new(spawn: &CoordinatorSpawn<'_>, reason: CoordinatorStartReason) -> Result<StartedCoordinator> {
    let CoordinatorSpawn {
        work_db,
        create_tmux: tmux,
        model,
        effort,
        working_directory,
        version_probe,
        design_docs,
        engine_socket_path,
        experiment_arms,
        backend,
        chat,
        ..
    } = *spawn;
    let model = model.trim();
    if model.is_empty() {
        bail!("coordinator model may not be empty");
    }
    if !working_directory.is_dir() {
        bail!(
            "coordinator session directory is not prepared: {}",
            working_directory.display()
        );
    }

    // Persist the launch intent before preflight so the supervisor retries
    // failed first starts; unstarted intents keep the predecessor identity.
    let previous = work_db
        .coordinator_tmux_record()?
        .and_then(|r| PreviousSession::from_record(&r));
    let effort = inbox::non_default_effort(effort);
    let spawn_token = generate_token();
    if backend == CoordinatorBackend::Chat {
        work_db.record_coordinator_tmux_spawn_intent_with_backend_and_effort(
            COORDINATOR_SESSION_NAME,
            &spawn_token,
            (model, effort),
            None,
            backend,
            (None, experiment_arms, Some(reason.audit_label())),
        )?;
    }
    let chat_plan = if backend == CoordinatorBackend::Chat {
        Some(chat_backend::prepare_chat_launch(tmux, working_directory, chat).await?)
    } else {
        None
    };
    let claude_version = match chat_plan
        .as_ref()
        .and_then(|plan| plan.preflight.claude_version.clone())
    {
        Some(version) => Some(version),
        None => version_probe.probe().await,
    };
    let chat_generation_id = chat_plan.as_ref().map(|plan| plan.generation.id().to_owned());
    work_db.record_coordinator_tmux_spawn_intent_with_backend_and_effort(
        COORDINATOR_SESSION_NAME,
        &spawn_token,
        (model, effort),
        claude_version.as_deref(),
        backend,
        (
            chat_generation_id.as_deref(),
            experiment_arms,
            Some(reason.audit_label()),
        ),
    )?;
    // Product guidance is read from GitHub before the brief is composed
    // (concurrently per product, each within SESSION_START_FETCH_BUDGET), so
    // the incoming session is bound by product rules on its first turn.
    let (guidance, guidance_error) = crate::coordinator_guidance::load_session_start_guidance(
        design_docs,
        work_db,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .await;
    let initial_prompt = prepare_session_start_brief(
        work_db,
        working_directory,
        previous.as_ref(),
        reason,
        &guidance,
        guidance_error.as_deref(),
        &spawn_token,
    );

    let mut environment = BTreeMap::from([
        (SPAWN_TOKEN_ENV.to_owned(), spawn_token.clone()),
        (SESSION_SCHEMA_ENV.to_owned(), TMUX_SESSION_SCHEMA.to_owned()),
    ]);
    if let Ok(bin_dir) = std::env::var("BOSS_BIN_DIR")
        && !bin_dir.is_empty()
    {
        environment.insert("BOSS_BIN_DIR".to_owned(), bin_dir.clone());
        environment.insert("BOSS_BIN".to_owned(), format!("{bin_dir}/boss"));
    }
    if let Some(socket) = engine_socket_path {
        environment.insert(FRONTEND_SOCKET_ENV.to_owned(), socket.display().to_string());
    }
    if let Some(app_pid) = spawn.app_pid {
        environment.insert(APP_PID_ENV.to_owned(), app_pid.to_string());
    }
    insert_color_environment(&mut environment);

    let command = if let Some(plan) = &chat_plan {
        chat_backend::write_private_initial_prompt(working_directory, &initial_prompt)
            .context("writing private coordinator brief for chat backend")?;
        chat_backend::build_agent_host_launch_command(&plan.preflight, &plan.host_socket, &plan.generation.wire_path())
    } else {
        // Keep one bounded input directory for this singleton session. The relay
        // loads the brief before the next coordinator can replace these files.
        let input_dir = working_directory.with_extension("coordinator-input");
        std::fs::create_dir_all(&input_dir).context("creating private coordinator input home")?;
        crate::driver::initial_prompt::warm_preflight()
            .await
            .context("checking python3 for coordinator terminal input")?;
        crate::driver::initial_prompt::provision(&input_dir, &input_dir, &initial_prompt, &crate::driver::ClaudeDriver)
            .context("provisioning coordinator terminal input")?;
        let launch = inbox::relay_launch_command_with_effort(&input_dir, "claude", model, effort);
        format!(
            "{}unset ANTHROPIC_API_KEY; {launch}",
            crate::runner::pane_spawn::path_prepend_clause("BOSS_BIN_DIR")
        )
    };
    crate::tmux_session_options::prepare_server(tmux)
        .await
        .context("preparing Boss tmux server before creating coordinator session")?;
    tmux.new_session(&NewSession {
        name: COORDINATOR_SESSION_NAME.to_owned(),
        environment,
        working_directory: working_directory.to_path_buf(),
        command: command.clone(),
    })
    .await
    .context("creating detached coordinator tmux session")?;
    crate::tmux_session_options::apply(tmux, COORDINATOR_SESSION_NAME)
        .await
        .context("applying Boss coordinator tmux session options")?;
    tmux.set_option(COORDINATOR_SESSION_NAME, SPAWN_TOKEN_OPTION, &spawn_token)
        .await
        .context("mirroring coordinator spawn token in tmux")?;
    let pane_id = tmux
        .display_message(COORDINATOR_SESSION_NAME, DisplayField::PaneId)
        .await?;

    let chat_service = if let Some(plan) = chat_plan {
        let owned_chat = effort
            .map(|level| -> Result<_> {
                let mut ctx = chat.cloned().unwrap_or_default();
                ctx.inbound_settings_json = Some(inbox::coordinator_inline_settings_json(
                    ctx.inbound_settings_json.as_deref(),
                    Some(level),
                )?);
                Ok(ctx)
            })
            .transpose()?;
        let effective_chat = owned_chat.as_ref().or(chat);
        Some(
            chat_backend::complete_chat_launch(
                work_db,
                tmux,
                &spawn_token,
                model,
                working_directory,
                effective_chat,
                plan,
            )
            .await?,
        )
    } else {
        None
    };

    if !work_db.record_coordinator_tmux_session_created_with_pane(&spawn_token, &pane_id)? {
        if let Some(service) = chat_service {
            service.shutdown().await;
        }
        bail!("coordinator session was created but its metadata intent was replaced");
    }
    seed_prompt_nudge_baseline(work_db, working_directory);
    let persisted = work_db.coordinator_tmux_record().ok().flatten();
    let default_src = effort.map_or("driver_default", |_| "coordinator_setting");
    let effort_source = persisted.as_ref().and_then(|r| r.effort_source.clone());
    Ok(StartedCoordinator {
        record: CoordinatorTmuxRecord {
            session_name: COORDINATOR_SESSION_NAME.to_owned(),
            spawn_token,
            spawn_state: "created".to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
            effort_source: effort_source.or_else(|| Some(default_src.to_owned())),
            launched_claude_version: claude_version,
            spawned_at: persisted.as_ref().and_then(|r| r.spawned_at),
            pane_id: Some(pane_id),
            liveness_passed_at: Some(boss_engine_utils::epoch_time::now_epoch_secs()),
            experiment_arms: persisted.and_then(|r| r.experiment_arms),
            backend,
            chat_generation_id,
            previous_spawn_token: previous.as_ref().map(|p| p.spawn_token.clone()),
            previous_spawned_at: previous.as_ref().and_then(|p| p.spawned_at),
            pending_start_reason: Some(reason.audit_label().to_owned()),
        },
        command,
        chat_service,
    })
}

/// Compose the session-start handoff brief for a fresh coordinator
/// session, persist it under the session directory, and return its text for
/// private terminal delivery.
///
/// If the archived brief cannot be written, return a short recovery prompt that says so and points the
/// session at `boss handoff show` — the incoming session must never start
/// silently, as if there were nothing to hand off, because the engine hit
/// a filesystem error. Every outcome is audited as
/// `coordinator_handoff_brief`.
fn prepare_session_start_brief(
    work_db: &WorkDb,
    working_directory: &Path,
    previous: Option<&PreviousSession>,
    reason: CoordinatorStartReason,
    guidance: &[boss_protocol::CoordinatorGuidanceView],
    guidance_error: Option<&str>,
    spawn_token: &str,
) -> String {
    let state = work_db.coordinator_handoff_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let transcript_dir = coordinator_handoff::existing_transcript_dir(working_directory);
    let (background_activity, background_activity_error) =
        match work_db.gatekeeper_digest(None, coordinator_handoff::START_BRIEF_GATEKEEPER_LIMIT) {
            Ok(digest) => (Some(digest), None),
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "coordinator handoff: could not read background coordinator activity"
                );
                (None, Some(format!("{error:#}")))
            }
        };
    let brief = coordinator_handoff::compose_start_brief(
        StartBriefInputs::builder()
            .state(&state)
            .maybe_previous(previous)
            .reason(reason)
            .now_epoch_secs(now)
            .maybe_transcript_dir(transcript_dir.as_deref())
            .guidance(guidance)
            .maybe_guidance_error(guidance_error)
            .maybe_background_activity(background_activity.as_ref())
            .maybe_background_activity_error(background_activity_error.as_deref())
            .build(),
    );
    let (handoff_written_at, written_by_previous) = match &state {
        HandoffState::Present(handoff) => (
            Some(handoff.written_at),
            previous.is_some_and(|p| !p.spawn_token.is_empty() && p.spawn_token == handoff.writer_spawn_token),
        ),
        _ => (None, false),
    };
    audit::record_event(
        "coordinator_handoff_brief",
        &json!({
            "outcome": state.audit_outcome(),
            "start_reason": reason.audit_label(),
            "previous_spawn_token": previous.map(|p| p.spawn_token.as_str()),
            "previous_spawned_at": previous.and_then(|p| p.spawned_at),
            "handoff_written_at": handoff_written_at,
            "handoff_written_by_previous_session": written_by_previous,
        }),
    );
    let written = coordinator_handoff::write_start_brief(working_directory, &brief);
    audit::record_event(
        "coordinator_guidance_brief",
        &json!({
            "start_reason": reason.audit_label(),
            "products": crate::coordinator_guidance::audit_summary(guidance),
            "product_list_error": guidance_error,
            "delivery": if written.is_ok() { "brief_written" } else { "brief_unwritable" },
            "write_error": written.as_ref().err().map(|error| format!("{error:#}")),
        }),
    );
    let mut delivered = match written {
        Ok(path) => {
            tracing::info!(
                path = %path.display(),
                outcome = state.audit_outcome(),
                start_reason = reason.audit_label(),
                "coordinator handoff: session-start brief written for the incoming session"
            );
            brief
        }
        Err(error) => {
            let error = format!("{error:#}");
            tracing::error!(
                error = %error,
                "coordinator handoff: could not archive the session-start brief; preparing a private recovery notice instead"
            );
            audit::record_event(
                "coordinator_handoff_brief",
                &json!({
                    "outcome": "brief_unwritable",
                    "handoff_state": state.audit_outcome(),
                    "error": error,
                }),
            );
            format!(
                "[Boss coordinator session start] The engine could not write your session-start handoff brief \
                 ({error}). Stored handoff state per the engine: {}. Run `boss handoff show` now to read the \
                 stored coordinator handoff, tell the operator in your first reply that the brief could not be \
                 written, and follow the \"Session handoff\" section of your instructions. Product guidance was NOT \
                 delivered. Before product-scoped work, run `boss guidance show` and report each product's \
                 guidance state in your first reply; a failure means unknown rules, not no guidance.",
                state.audit_outcome()
            )
        }
    };
    match work_db.coordinator_handoff_authorization() {
        Ok(Some(authorization)) => {
            delivered.push_str(&format!(
                "\nPrivate handoff write authorization: {authorization}\nUse `boss handoff write --authorization {authorization} -`. Never share this credential with subagents or store it in shared files. After compaction, run `boss handoff show --redeliver` to request delivery to this main session.\n"
            ));
            // The brief is the fresh session's first prompt, so adoption
            // after a later engine restart must not redeliver the credential.
            if let Err(error) = work_db.record_coordinator_handoff_authorization_delivered(spawn_token) {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "coordinator handoff: could not record that the brief carries the credential"
                );
            }
        }
        result => {
            tracing::error!(?result, "coordinator handoff authorization unavailable");
            delivered.push_str("\nHandoff authorization is unavailable; report this to the operator.\n");
        }
    }
    delivered
}

/// Parse `claude --version` stdout, e.g. `"2.1.237 (Claude Code)\n"` — the
/// first whitespace-separated token, when it is a dotted run of digits.
/// An optional leading `v` is stripped (`"v2.1.332"` parses as `"2.1.332"`).
/// Mirrors the soft-parse shape `conformance::version_pin::parse_codex_version`
/// uses for `codex` (which instead takes the *last* token; the two CLIs put
/// the version in different positions).
pub(crate) fn parse_claude_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().next()?.trim();
    let token = line.split_whitespace().next()?;
    let version = token.strip_prefix('v').unwrap_or(token);
    let looks_like_semver = !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    looks_like_semver.then(|| version.to_owned())
}

/// Bound on how long the version probe may block a tokio worker thread
/// before giving up. Both call sites (`start_new`, the attach path) are
/// async, so an un-timed `claude` invocation — a hung wrapper script, a
/// stalled filesystem, a node startup that never returns — would otherwise
/// park a worker indefinitely.
const CLAUDE_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Probe the `claude` binary on `PATH` for its version. Best-effort and
/// silent on any failure (binary absent, non-zero exit, unparseable output,
/// or timeout) — a coordinator session must never fail to launch because
/// this probe did, and a failed probe must read as "can't tell", never "no
/// update". Uses `tokio::process::Command` (not `std::process::Command`)
/// because both call sites run on the async attach/creation path.
async fn probe_installed_claude_version() -> Option<String> {
    let output = tokio::time::timeout(
        CLAUDE_VERSION_PROBE_TIMEOUT,
        tokio::process::Command::new("claude").arg("--version").output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_claude_version(&String::from_utf8_lossy(&output.stdout))
}

/// Compare two `claude --version` strings as dotted numeric tuples (e.g.
/// `"2.1.237"`). `true` only when both parse in that shape and `installed`
/// is strictly greater component-wise — an unparseable, equal, or older
/// version returns `false` rather than guessing which way a mismatched
/// shape should be read.
fn is_strictly_newer(installed: &str, running: &str) -> bool {
    fn parts(v: &str) -> Option<Vec<u64>> {
        v.split('.').map(|p| p.parse::<u64>().ok()).collect()
    }
    match (parts(installed), parts(running)) {
        (Some(installed), Some(running)) => installed > running,
        _ => false,
    }
}

/// The installed `claude` version, but only when it is confidently newer
/// than the one this coordinator session actually launched with. `None`
/// covers "no update available", "can't tell" (no recorded launch version,
/// probe failed, either version unparseable) and a downgrade alike — the
/// caller must never distinguish those and must never render an "up to
/// date" state from this. Deliberately pure — `installed` is resolved by
/// the caller (see `probe_installed_claude_version`/[`ClaudeVersionProbe`]),
/// so this is directly testable without spawning a real process.
pub fn coordinator_update_available(record: &CoordinatorTmuxRecord, installed: Option<&str>) -> Option<String> {
    let running = record.launched_claude_version.as_deref()?;
    let installed = installed?;
    is_strictly_newer(installed, running).then_some(installed.to_owned())
}

pub use chat_backend::{coordinator_adapter_update_available, probe_installed_adapter_version};

/// Resolve the production coordinator session directory under Application
/// Support. Callers pass the result into lifecycle helpers so tests can
/// inject a prepared temporary directory instead.
pub fn coordinator_working_directory() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is required for the coordinator session"))?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("Boss")
        .join("boss-session"))
}

#[cfg(test)]
mod tests {
    mod experiment_arms_tests;
    mod reset_handoff_tests;
    mod session_environment_tests;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use boss_tmux::{CommandOutput, CommandRunner};
    use serde_json::Value;

    use super::*;

    #[test]
    fn unwritable_brief_requires_guidance_recovery_before_product_work() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".claude"), "not a directory").unwrap();
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "fallback-token", "opus", None)
            .unwrap();
        let prompt = prepare_session_start_brief(
            &db,
            dir.path(),
            None,
            CoordinatorStartReason::FirstCreation,
            &[],
            None,
            "fallback-token",
        );
        assert!(prompt.contains(&db.coordinator_handoff_authorization().unwrap().unwrap()));
        assert!(
            db.coordinator_handoff_authorization_delivered_to("fallback-token")
                .unwrap(),
            "a brief that carries the credential counts as delivering it"
        );
        assert!(prompt.contains("Product guidance was NOT delivered"), "{prompt}");
        assert!(
            prompt.contains("Before product-scoped work, run `boss guidance show`"),
            "{prompt}"
        );
        assert!(prompt.contains("guidance state in your first reply"), "{prompt}");
        assert!(prompt.contains("boss handoff show --redeliver"), "{prompt}");
    }

    #[test]
    fn consecutive_failures_trip_the_restart_ceiling() {
        let mut failures = CoordinatorRestartFailures::new();
        for i in 0..CoordinatorRestartFailures::LIMIT - 1 {
            let decision = failures.record_failure();
            assert!(
                !decision.notify,
                "failure {} of {} must not notify",
                i + 1,
                CoordinatorRestartFailures::LIMIT
            );
            assert_eq!(decision.delay, CoordinatorRestartFailures::BACKOFF_CAP);
        }
        let decision = failures.record_failure();
        assert!(
            decision.notify,
            "the {limit}th consecutive failure must trip the ceiling",
            limit = CoordinatorRestartFailures::LIMIT
        );
        assert_eq!(decision.delay, CoordinatorRestartFailures::BACKOFF_CAP);
        assert_eq!(failures.consecutive_failures(), CoordinatorRestartFailures::LIMIT);
    }

    #[test]
    fn successful_restarts_do_not_trip_the_restart_failure_ceiling() {
        let mut failures = CoordinatorRestartFailures::new();
        for _ in 0..CoordinatorRestartFailures::LIMIT + 3 {
            failures.record_success();
            assert_eq!(failures.consecutive_failures(), 0);
        }
    }

    #[test]
    fn a_success_resets_consecutive_failures() {
        let mut failures = CoordinatorRestartFailures::new();
        for _ in 0..CoordinatorRestartFailures::LIMIT - 1 {
            assert!(!failures.record_failure().notify);
        }
        failures.record_success();
        for _ in 0..CoordinatorRestartFailures::LIMIT - 1 {
            assert!(!failures.record_failure().notify);
        }
        let decision = failures.record_failure();
        assert!(decision.notify);
    }

    #[test]
    fn ceiling_keeps_retrying_at_the_flat_backoff_without_renotifying() {
        let mut failures = CoordinatorRestartFailures::new();
        for _ in 0..CoordinatorRestartFailures::LIMIT {
            failures.record_failure();
        }
        let again = failures.record_failure();
        assert_eq!(again.delay, CoordinatorRestartFailures::BACKOFF_CAP);
        assert!(!again.notify, "still at the ceiling: do not raise a second attention");
        failures.record_success();
        assert_eq!(failures.consecutive_failures(), 0);
    }

    #[test]
    fn consecutive_restarts_escalate_and_trip_their_own_ceiling() {
        let mut failures = CoordinatorRestartFailures::new();
        let expected_delays = [2, 4, 8, 16, 32];
        for (i, &expected_secs) in expected_delays.iter().enumerate() {
            let decision = failures.record_restart();
            assert_eq!(decision.delay, Duration::from_secs(expected_secs));
            assert_eq!(
                decision.notify,
                i + 1 >= CoordinatorRestartFailures::LIMIT as usize,
                "restart {} of {}",
                i + 1,
                CoordinatorRestartFailures::LIMIT
            );
        }
        let further = failures.record_restart();
        assert_eq!(further.delay, CoordinatorRestartFailures::BACKOFF_CAP);
        assert!(
            !further.notify,
            "still at the churn ceiling: do not raise a second attention"
        );
        assert_eq!(failures.restart_churn(), 6);
    }

    #[test]
    fn a_healthy_pass_resets_restart_churn_but_a_restart_does_not() {
        let mut failures = CoordinatorRestartFailures::new();
        failures.record_restart();
        failures.record_restart();
        assert_eq!(failures.restart_churn(), 2);
        failures.record_success();
        assert_eq!(failures.restart_churn(), 0);
    }

    // --- claude version probe / comparison ---

    #[test]
    fn parses_claude_version_line() {
        assert_eq!(
            parse_claude_version("2.1.237 (Claude Code)\n"),
            Some("2.1.237".to_owned())
        );
    }

    #[test]
    fn rejects_unparseable_version_output() {
        assert_eq!(parse_claude_version(""), None);
        assert_eq!(parse_claude_version("\n"), None);
        assert_eq!(parse_claude_version("command not found\n"), None);
        assert_eq!(
            parse_claude_version("v2.1.237\n"),
            Some("2.1.237".to_owned()),
            "optional leading 'v' is stripped"
        );
    }

    #[test]
    fn detects_strictly_newer_installed_version() {
        assert!(is_strictly_newer("2.1.238", "2.1.237"));
        assert!(is_strictly_newer("2.2.0", "2.1.237"));
        assert!(is_strictly_newer("3.0.0", "2.9.999"));
    }

    #[test]
    fn does_not_report_newer_for_equal_older_or_unparseable_versions() {
        assert!(!is_strictly_newer("2.1.237", "2.1.237"), "equal versions are not newer");
        assert!(
            !is_strictly_newer("2.1.0", "2.1.237"),
            "an older installed version is not newer"
        );
        assert!(
            !is_strictly_newer("2.1.237", "not-a-version"),
            "an unparseable running version can't be compared"
        );
        assert!(
            !is_strictly_newer("not-a-version", "2.1.237"),
            "an unparseable installed version can't be compared"
        );
    }

    fn record_with_launched_version(launched: Option<&str>) -> CoordinatorTmuxRecord {
        CoordinatorTmuxRecord::builder()
            .session_name(COORDINATOR_SESSION_NAME)
            .spawn_token("token")
            .spawn_state("created")
            .model("opus")
            .maybe_launched_claude_version(launched.map(str::to_owned))
            .build()
    }

    #[test]
    fn coordinator_update_available_reports_a_confidently_newer_installed_version() {
        let record = record_with_launched_version(Some("2.1.237"));
        assert_eq!(
            coordinator_update_available(&record, Some("2.1.238")),
            Some("2.1.238".to_owned())
        );
    }

    #[test]
    fn coordinator_update_available_is_none_without_evidence() {
        let up_to_date = record_with_launched_version(Some("2.1.237"));
        assert_eq!(coordinator_update_available(&up_to_date, Some("2.1.237")), None);
        assert_eq!(coordinator_update_available(&up_to_date, None), None, "probe failed");

        let no_recorded_launch = record_with_launched_version(None);
        assert_eq!(
            coordinator_update_available(&no_recorded_launch, Some("2.1.238")),
            None,
            "no recorded launch version means no baseline to compare against"
        );
    }

    /// Test double for [`ClaudeVersionProbe`] that never spawns a real
    /// process, keeping every test in this module hermetic.
    struct NoneProbe;

    #[async_trait::async_trait]
    impl ClaudeVersionProbe for NoneProbe {
        async fn probe(&self) -> Option<String> {
            None
        }
    }

    struct FixedProbe(&'static str);

    #[async_trait::async_trait]
    impl ClaudeVersionProbe for FixedProbe {
        async fn probe(&self) -> Option<String> {
            Some(self.0.to_owned())
        }
    }

    struct FakeTmux {
        sessions: Vec<String>,
        token: Option<String>,
        pane_dead: String,
        send_keys_fails: bool,
        options: Mutex<BTreeMap<String, String>>,
        calls: Mutex<Vec<Vec<String>>>,
        list_sessions_delay: Duration,
    }

    impl FakeTmux {
        fn new(sessions: Vec<&str>, token: Option<&str>, pane_dead: &str) -> Self {
            Self::with_send_keys_outcome(sessions, token, pane_dead, false)
        }

        fn delaying_list_sessions(mut self, delay: Duration) -> Self {
            self.list_sessions_delay = delay;
            self
        }

        fn with_send_keys_outcome(
            sessions: Vec<&str>,
            token: Option<&str>,
            pane_dead: &str,
            send_keys_fails: bool,
        ) -> Self {
            Self {
                sessions: sessions.into_iter().map(str::to_owned).collect(),
                token: token.map(str::to_owned),
                pane_dead: pane_dead.to_owned(),
                send_keys_fails,
                options: Mutex::new(BTreeMap::new()),
                calls: Mutex::new(Vec::new()),
                list_sessions_delay: Duration::ZERO,
            }
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl CommandRunner for FakeTmux {
        async fn run(&self, _: &Path, args: &[OsString], cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
            assert!(cwd.is_none());
            let args: Vec<String> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
            self.calls.lock().unwrap().push(args.clone());
            if args.get(2).map(String::as_str) == Some("list-sessions") && !self.list_sessions_delay.is_zero() {
                tokio::time::sleep(self.list_sessions_delay).await;
            }
            let (success, stdout, stderr) = match args.get(2).map(String::as_str) {
                Some("list-sessions") => (
                    true,
                    self.sessions.iter().map(|name| format!("{name}\t\n")).collect(),
                    String::new(),
                ),
                Some("show-environment") => match &self.token {
                    Some(token) => (true, format!("BOSS_SPAWN_TOKEN={token}\n"), String::new()),
                    None => (false, String::new(), "unknown variable".to_owned()),
                },
                Some("display-message") => {
                    let output = match args.last().map(String::as_str) {
                        Some("#{pane_id}") => "%42".to_owned(),
                        _ => self.pane_dead.clone(),
                    };
                    (true, format!("{output}\n"), String::new())
                }
                Some("show-options") => {
                    let key = match args.get(3).map(String::as_str) {
                        Some("-s") => format!("server:{}", args[5]),
                        Some("-v") => format!("session:{}:{}", args[5], args[6]),
                        other => panic!("unexpected show-options scope: {other:?}, args={args:?}"),
                    };
                    match self.options.lock().unwrap().get(&key) {
                        Some(value) => (true, format!("{value}\n"), String::new()),
                        None => (false, String::new(), "invalid option".to_owned()),
                    }
                }
                Some("set-option") => {
                    let mut index = 2;
                    let mut options = self.options.lock().unwrap();
                    while index < args.len() {
                        assert_eq!(args[index], "set-option", "expected command sequence, args={args:?}");
                        let (key, value_index) = match args.get(index + 1).map(String::as_str) {
                            Some("-s") => (format!("server:{}", args[index + 2]), index + 3),
                            Some("-t") => (format!("session:{}:{}", args[index + 2], args[index + 3]), index + 4),
                            Some("-g") => (format!("global:{}", args[index + 2]), index + 3),
                            other => panic!("unexpected set-option scope: {other:?}, args={args:?}"),
                        };
                        options.insert(key, args[value_index].clone());
                        index = value_index + 1;
                        if index < args.len() {
                            assert_eq!(args[index], ";", "expected command separator, args={args:?}");
                            index += 1;
                        }
                    }
                    (true, String::new(), String::new())
                }
                Some("start-server")
                | Some("new-session")
                | Some("detach-client")
                | Some("if-shell")
                | Some("set-environment") => (true, String::new(), String::new()),
                Some("send-keys") if self.send_keys_fails => (
                    false,
                    String::new(),
                    "tmux server unreachable (fake failure)".to_owned(),
                ),
                Some("capture-pane") => (true, String::new(), String::new()),
                Some("send-keys") => (true, String::new(), String::new()),
                other => panic!("unexpected tmux command: {other:?}, args={args:?}"),
            };
            Ok(CommandOutput {
                success,
                code: Some(if success { 0 } else { 1 }),
                stdout,
                stderr,
            })
        }
    }

    /// Build a [`CoordinatorSpawn`] from the individual pieces tests
    /// construct piecemeal, so call sites keep the flat argument shape
    /// they had before the struct existed.
    fn spawn_ctx<'a>(
        work_db: &'a WorkDb,
        tmux: &'a Tmux,
        create_tmux: &'a Tmux,
        model: &'a str,
        working_directory: &'a Path,
        version_probe: &'a dyn ClaudeVersionProbe,
    ) -> CoordinatorSpawn<'a> {
        CoordinatorSpawn {
            work_db,
            tmux,
            create_tmux,
            model,
            effort: None,
            working_directory,
            version_probe,
            design_docs: offline_design_docs(),
            engine_socket_path: None,
            experiment_arms: None,
            backend: CoordinatorBackend::Terminal,
            chat: None,
            app_pid: None,
        }
    }

    /// A GitHub reader that answers every call with "unreachable". The
    /// tests here run against an empty products table, so no read happens;
    /// this guards against one ever escaping to the network.
    fn offline_design_docs() -> &'static Arc<boss_engine_design_docs::DesignDocsService> {
        static OFFLINE: std::sync::OnceLock<Arc<boss_engine_design_docs::DesignDocsService>> =
            std::sync::OnceLock::new();
        OFFLINE.get_or_init(|| {
            Arc::new(boss_engine_design_docs::DesignDocsService::with_source(Arc::new(
                OfflineGitHub,
            )))
        })
    }

    struct OfflineGitHub;

    #[async_trait::async_trait]
    impl boss_engine_design_docs::GitHubTreeSource for OfflineGitHub {
        async fn default_branch(&self, _owner: &str, _repo: &str) -> Result<String, boss_github::trees::TreeApiError> {
            Err(offline_error())
        }
        async fn head_sha(
            &self,
            _owner: &str,
            _repo: &str,
            _git_ref: &str,
        ) -> Result<String, boss_github::trees::TreeApiError> {
            Err(offline_error())
        }
        async fn markdown_tree(
            &self,
            _owner: &str,
            _repo: &str,
            _sha: &str,
        ) -> Result<boss_github::trees::RepoTree, boss_github::trees::TreeApiError> {
            Err(offline_error())
        }
        async fn fetch_blob(
            &self,
            _owner: &str,
            _repo: &str,
            _path: &str,
            _git_ref: &str,
            _etag: Option<&str>,
        ) -> Result<boss_github::trees::BlobFetch, boss_github::trees::TreeApiError> {
            Err(offline_error())
        }
    }

    fn offline_error() -> boss_github::trees::TreeApiError {
        boss_github::trees::TreeApiError {
            kind: boss_github::trees::TreeApiErrorKind::Unreachable,
            message: "tests run offline".to_owned(),
        }
    }

    fn fixture(server: FakeTmux) -> (WorkDb, Tmux, Arc<FakeTmux>, tempfile::TempDir) {
        let server = Arc::new(server);
        let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", server.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
        let dir = tempfile::tempdir().unwrap();
        (WorkDb::open(PathBuf::from(":memory:")).unwrap(), tmux, server, dir)
    }

    fn tmux_for(server: FakeTmux) -> (Tmux, Arc<FakeTmux>) {
        let server = Arc::new(server);
        let tmux = Tmux::with_runner_and_socket("/usr/bin/tmux", server.clone(), boss_tmux::TEST_SOCKET_PATH).unwrap();
        (tmux, server)
    }

    fn legacy_tmux_for(server: FakeTmux) -> (Tmux, Arc<FakeTmux>) {
        let server = Arc::new(server);
        let tmux = Tmux::for_legacy_label_server_with_runner("/usr/bin/tmux", server.clone()).unwrap();
        (tmux, server)
    }

    /// The shell command a recorded `new-session` call launched, if any.
    fn new_session_command(calls: &[Vec<String>]) -> Option<String> {
        calls
            .iter()
            .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
            .and_then(|call| call.last().cloned())
    }

    fn start_brief(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(".claude").join(coordinator_handoff::START_BRIEF_FILENAME))
            .expect("start_new must write the session-start brief")
    }

    fn send_keys_calls(calls: &[Vec<String>]) -> Vec<&Vec<String>> {
        calls
            .iter()
            .filter(|call| call.get(2).map(String::as_str) == Some("send-keys") && call.iter().any(|a| a == "-l"))
            .collect()
    }

    fn is_server_option(call: &[String], option: &str, value: &str) -> bool {
        option_assignments(call).any(|assignment| assignment == ["-s", option, value])
    }

    fn is_global_option(call: &[String], option: &str, value: &str) -> bool {
        option_assignments(call).any(|assignment| assignment == ["-g", option, value])
    }

    fn option_assignments(call: &[String]) -> impl Iterator<Item = &[String]> {
        call[2..]
            .split(|argument| argument == ";")
            .filter_map(|command| command.strip_prefix(&["set-option".to_owned()]))
    }

    /// Boss-owned server options must be present in the recorded argv
    /// by the time the caller returns an attach identity.
    fn assert_extended_keys_applied(calls: &[Vec<String>]) {
        assert!(
            calls
                .iter()
                .any(|call| is_server_option(call, "terminal-features[100]", "xterm*:extkeys")),
            "expected set-option -s terminal-features[100] xterm*:extkeys, got {calls:?}"
        );
        assert!(
            calls.iter().any(|call| is_server_option(call, "extended-keys", "on")),
            "expected set-option -s extended-keys on, got {calls:?}"
        );
        assert!(
            calls.iter().any(|call| is_server_option(call, "focus-events", "on")),
            "expected set-option -s focus-events on, got {calls:?}"
        );
    }

    // --- legacy-server routing (`resolve_active_handle`) ---

    #[tokio::test]
    async fn resolve_active_handle_prefers_socket_when_no_legacy_coordinator_survives() {
        let (socket_tmux, _socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let (legacy_tmux, _legacy_server) = legacy_tmux_for(FakeTmux::new(vec![], None, "0"));

        let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
        assert_eq!(resolved.operator_prefix(), socket_tmux.operator_prefix());
    }

    #[tokio::test]
    async fn resolve_active_handle_routes_to_the_legacy_server_when_a_coordinator_survives_there() {
        let (socket_tmux, socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let (legacy_tmux, _legacy_server) =
            legacy_tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("legacy-token"), "0"));

        let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
        assert_eq!(
            resolved.operator_prefix(),
            format!("tmux -L {}", boss_tmux::quote_for_shell(boss_tmux::SERVER_LABEL)),
            "a coordinator surviving on -L boss must be routed to instead of the durable socket",
        );
        assert!(
            socket_server
                .calls()
                .iter()
                .all(|call| call.get(2).map(String::as_str) == Some("list-sessions")),
            "resolution may probe the durable server but must not mutate it",
        );
    }

    #[tokio::test]
    async fn resolve_active_handle_prefers_socket_without_probing_legacy_when_both_exist() {
        let (socket_tmux, socket_server) =
            tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("socket-token"), "0"));
        let (legacy_tmux, legacy_server) =
            legacy_tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("legacy-token"), "0"));
        let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
        assert!(std::ptr::eq(resolved, &socket_tmux));
        assert_eq!(socket_server.calls().len(), 1);
        assert_eq!(socket_server.calls()[0][2], "list-sessions");
        assert!(
            legacy_server.calls().is_empty(),
            "duplicate legacy session must not be probed"
        );
    }

    #[tokio::test]
    async fn resolve_active_handle_falls_back_to_socket_with_no_legacy_handle() {
        let (socket_tmux, _socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let resolved = resolve_active_handle(&socket_tmux, None).await;
        assert_eq!(resolved.operator_prefix(), socket_tmux.operator_prefix());
    }

    #[tokio::test(start_paused = true)]
    async fn resolve_active_handle_times_out_a_hung_legacy_probe_when_socket_has_no_coordinator() {
        let (socket_tmux, socket_server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let (legacy_tmux, legacy_server) =
            legacy_tmux_for(FakeTmux::new(vec![], None, "0").delaying_list_sessions(Duration::from_secs(30)));

        let started = tokio::time::Instant::now();
        let resolved = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
        assert!(std::ptr::eq(resolved, &socket_tmux));
        assert_eq!(started.elapsed(), LEGACY_SESSION_PROBE_TIMEOUT);
        assert_eq!(socket_server.calls().len(), 1);
        assert_eq!(socket_server.calls()[0][2], "list-sessions");
        assert_eq!(legacy_server.calls().len(), 1);
        assert_eq!(legacy_server.calls()[0][2], "list-sessions");
    }

    /// A live coordinator surviving on the legacy server must be recovered
    /// in place — options reapplied against `-L boss` — never shadowed by a
    /// second coordinator spawned fresh on the durable socket.
    #[tokio::test]
    async fn ensure_for_attach_recovers_a_legacy_coordinator_without_spawning_a_second_one() {
        let (db, socket_tmux, socket_server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "legacy-token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("legacy-token").unwrap();
        let (legacy_tmux, legacy_server) =
            legacy_tmux_for(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("legacy-token"), "0"));

        let active_tmux = resolve_active_handle(&socket_tmux, Some(&legacy_tmux)).await;
        let record = ensure_for_attach(&spawn_ctx(
            &db,
            active_tmux,
            &socket_tmux,
            "opus",
            dir.path(),
            &NoneProbe,
        ))
        .await
        .unwrap();

        assert_eq!(record.spawn_state, "created");
        assert!(
            socket_server
                .calls()
                .iter()
                .all(|call| call.get(2).map(String::as_str) != Some("new-session")),
            "the durable socket must never see a new-session call while the legacy coordinator is live",
        );
        assert!(
            legacy_server
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("set-option")),
            "the legacy session's options must be reapplied in place",
        );
    }

    #[tokio::test]
    async fn ensure_without_record_writes_intent_before_new_session_and_mirrors_options() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
        let record = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        assert_eq!(record.spawn_state, "created");
        let calls = server.calls();
        assert_eq!(calls[0][2], "start-server");
        assert!(is_server_option(&calls[0], "exit-empty", "off"));
        assert!(is_global_option(&calls[0], "history-limit", "2000"));
        assert!(is_global_option(&calls[0], "remain-on-exit", "on"));
        assert_eq!(calls[1][2], "new-session");
        assert!(
            calls[1]
                .windows(2)
                .any(|pair| pair[0] == "-e" && pair[1].starts_with("BOSS_SPAWN_TOKEN="))
        );
        crate::tmux_session_options::assert_color_environment(&calls[1]);
        assert!(
            calls[1]
                .windows(2)
                .any(|pair| pair[0] == "-c" && Path::new(&pair[1]) == dir.path())
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.get(2).map(String::as_str) == Some("set-option"))
                .count(),
            2
        );
        assert!(calls.iter().any(|call| {
            option_assignments(call).any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "status", "off"])
        }));
        assert!(calls.iter().any(|call| {
            option_assignments(call)
                .any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "remain-on-exit", "on"])
        }));
        assert!(calls.iter().any(|call| {
            option_assignments(call).any(|assignment| assignment.get(2).map(String::as_str) == Some(SPAWN_TOKEN_OPTION))
        }));
        assert_extended_keys_applied(&calls);
    }

    #[tokio::test]
    async fn new_session_records_the_injected_claude_version_without_a_real_probe() {
        let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
        let record = ensure_for_attach(&spawn_ctx(
            &db,
            &tmux,
            &tmux,
            "opus",
            dir.path(),
            &FixedProbe("2.1.237"),
        ))
        .await
        .unwrap();
        assert_eq!(record.launched_claude_version.as_deref(), Some("2.1.237"));
    }

    #[tokio::test]
    async fn adopted_pre_version_tracking_session_seeds_once_without_overwriting() {
        let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM metadata WHERE key = ?1",
                ["coordinator.tmux_claude_version"],
            )
            .unwrap();

        let adopted = ensure_for_attach(&spawn_ctx(
            &db,
            &tmux,
            &tmux,
            "opus",
            dir.path(),
            &FixedProbe("2.1.238"),
        ))
        .await
        .unwrap();
        assert_eq!(adopted.launched_claude_version.as_deref(), Some("2.1.238"));
        assert_eq!(
            db.coordinator_tmux_record()
                .unwrap()
                .unwrap()
                .launched_claude_version
                .as_deref(),
            Some("2.1.238"),
            "adoption persists its current-version baseline"
        );

        let later_adopt = ensure_for_attach(&spawn_ctx(
            &db,
            &tmux,
            &tmux,
            "opus",
            dir.path(),
            &FixedProbe("2.1.239"),
        ))
        .await
        .unwrap();
        assert_eq!(
            later_adopt.launched_claude_version.as_deref(),
            Some("2.1.238"),
            "a later adoption must retain the original baseline"
        );
    }

    #[tokio::test]
    async fn adopted_session_with_failed_probe_leaves_baseline_missing_for_retry() {
        let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM metadata WHERE key = ?1",
                ["coordinator.tmux_claude_version"],
            )
            .unwrap();

        let adopted = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        assert_eq!(
            adopted.launched_claude_version, None,
            "a failed probe must not fabricate an empty baseline"
        );
        assert!(
            db.coordinator_tmux_claude_version_is_missing().unwrap(),
            "the baseline must still read as missing after a failed probe"
        );

        let retried = ensure_for_attach(&spawn_ctx(
            &db,
            &tmux,
            &tmux,
            "opus",
            dir.path(),
            &FixedProbe("2.1.238"),
        ))
        .await
        .unwrap();
        assert_eq!(
            retried.launched_claude_version.as_deref(),
            Some("2.1.238"),
            "the next adoption must retry seeding successfully"
        );
    }

    #[tokio::test]
    async fn intended_live_session_repairs_its_tmux_mirrors() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        let record = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        assert_eq!(record.spawn_state, "created");
        let calls = server.calls();
        assert!(calls.iter().any(|call| {
            option_assignments(call).any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "status", "off"])
        }));
        assert!(calls.iter().any(|call| {
            option_assignments(call)
                .any(|assignment| assignment.get(2).map(String::as_str) == Some("@boss_spawn_token"))
        }));
        assert!(calls.iter().any(|call| {
            option_assignments(call).any(|assignment| assignment.get(2).map(String::as_str) == Some("remain-on-exit"))
        }));
    }

    #[tokio::test]
    async fn existing_live_session_reapplies_boss_presentation_options() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();

        let calls = server.calls();
        assert!(calls.iter().any(|call| {
            option_assignments(call).any(|assignment| assignment == ["-t", COORDINATOR_SESSION_NAME, "status", "off"])
        }));
        assert_extended_keys_applied(&calls);
    }

    #[tokio::test]
    async fn restart_if_dead_on_a_live_session_converges_tmux_options() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        let replacement = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 1)
            .await
            .unwrap();
        assert!(replacement.is_none(), "a live session must not force reattach");
        assert_extended_keys_applied(&server.calls());

        let calls_before_second_pass = server.calls().len();
        let replacement = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 1)
            .await
            .unwrap();
        assert!(replacement.is_none(), "a live session must not force reattach");
        assert!(
            server.calls()[calls_before_second_pass..]
                .iter()
                .all(|call| call.get(2).map(String::as_str) != Some("set-option")),
            "a second pass over converged options must not set any options"
        );
    }

    #[tokio::test]
    async fn dead_matching_session_is_killed_before_recreation() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "1"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();
        ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        let calls = server.calls();
        let kill = calls
            .iter()
            .position(|call| call.get(2).map(String::as_str) == Some("if-shell"))
            .unwrap();
        let new = calls
            .iter()
            .position(|call| call.get(2).map(String::as_str) == Some("new-session"))
            .unwrap();
        assert!(kill < new);
        assert_eq!(calls[kill - 1][2], "detach-client");
        assert_eq!(calls[kill - 1][4], format!("={COORDINATOR_SESSION_NAME}"));
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn supervisor_pane_dead_recreate_writes_audit_evidence() {
        let _audit_globals = audit::lock_audit_globals_for_tests();
        let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "1"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created_with_pane("token", "%old")
            .unwrap();
        let audit_path =
            audit::default_audit_log_path().expect("a test process always resolves an isolated audit path");

        let record = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 1)
            .await
            .unwrap()
            .expect("dead pane must be recreated");

        let last = std::fs::read_to_string(&audit_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["new_spawn_token"] == record.spawn_token)
            .expect("expected a coordinator_recreate audit record");
        assert_eq!(last["event"], "coordinator_recreate");
        assert_eq!(last["trigger"], "tmux_supervisor");
        assert_eq!(last["reason"], "pane_dead");
        assert_eq!(last["liveness_evidence"]["failed_check"], "tmux_pane_dead");
        assert_eq!(last["liveness_evidence"]["observed"], "1");
        assert_eq!(last["existing_session_disposition"], "engine_killed_session");
        assert_eq!(last["existing_process_disposition"], "already_exited_pane_dead");
        assert_eq!(last["old_pane_id"], "%42");
        assert_eq!(last["new_pane_id"], "%42");
        assert_eq!(last["restart_churn"]["count"], 2);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn supervisor_missing_session_recreate_writes_audit_evidence() {
        let _audit_globals = audit::lock_audit_globals_for_tests();
        let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created_with_pane("token", "%old")
            .unwrap();
        let audit_path =
            audit::default_audit_log_path().expect("a test process always resolves an isolated audit path");

        let record = restart_if_dead(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe), 0)
            .await
            .unwrap()
            .expect("missing session must be recreated");

        let last = std::fs::read_to_string(&audit_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["new_spawn_token"] == record.spawn_token)
            .expect("expected a coordinator_recreate audit record");
        assert_eq!(last["event"], "coordinator_recreate");
        assert_eq!(last["liveness_evidence"]["failed_check"], "tmux_session_exists");
        assert_eq!(last["liveness_evidence"]["observed"], "false");
        assert_eq!(last["existing_session_disposition"], "already_gone");
        assert_eq!(last["existing_process_disposition"], "session_absent");
    }

    #[tokio::test]
    async fn mismatched_live_token_errors_without_killing() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("other"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();
        assert!(
            ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
                .await
                .is_err()
        );
        assert!(
            !server
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("if-shell"))
        );
    }

    #[tokio::test]
    async fn live_matching_token_session_is_preserved_without_kill() {
        // A healthy matching-token session is never recreated, regardless
        // of the requested model (model replacement is confirmation-gated).
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        let record = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe))
            .await
            .unwrap();

        assert_eq!(record.model, "opus");
        assert!(
            !server
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("if-shell")
                    || call.get(2).map(String::as_str) == Some("new-session"))
        );
    }

    #[tokio::test]
    async fn unprepared_working_directory_bails_before_new_session() {
        let (db, tmux, server, _dir) = fixture(FakeTmux::new(vec![], None, "0"));
        let missing = PathBuf::from("/tmp/boss-coordinator-session-does-not-exist");
        let err = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", &missing, &NoneProbe))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not prepared"), "unexpected error: {err:#}");
        assert!(
            server.calls().is_empty(),
            "tmux must not be invoked when the session directory is missing"
        );
    }

    #[tokio::test]
    async fn stale_confirmation_does_not_kill_current_session() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();
        assert!(
            recreate_after_confirmation(
                &spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe),
                "stale",
                CoordinatorRecreateReason::OperatorReset,
                false,
            )
            .await
            .is_err()
        );
        assert!(
            !server
                .calls()
                .iter()
                .any(|call| call.get(2).map(String::as_str) == Some("if-shell"))
        );
    }

    // --- operator-confirmed reset (`recreate_after_confirmation`) ---

    // The default `#[tokio::test]` flavor is single-threaded (`current_thread`),
    // so holding this std `Mutex` across the `recreate_after_confirmation` await
    // below cannot deadlock or block a sibling worker thread here; it is exactly
    // what serializes this test against the other `AUDIT_PATH` mutators in this
    // binary for the whole operation, not just around one call, which is the
    // point (see `audit::lock_audit_globals_for_tests`'s docs). `resolve_path`
    // always resolves to this test process's isolated root (see
    // `boss_log_files::is_test_process`), deterministically on every call, so
    // there is nothing to redirect and nothing to race for — this test reads
    // back the *last* line of that shared file rather than a private one.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn operator_reset_kills_old_session_and_creates_a_fresh_one() {
        let _audit_globals = audit::lock_audit_globals_for_tests();

        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created_with_pane("token", "%old")
            .unwrap();

        let record = recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &FixedProbe("2.1.238")),
            "token",
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .unwrap();

        assert_ne!(record.spawn_token, "token", "the replacement must mint a fresh token");
        assert_eq!(record.spawn_state, "created");
        assert_eq!(record.launched_claude_version.as_deref(), Some("2.1.238"));

        let calls = server.calls();
        let kill = calls
            .iter()
            .position(|call| {
                call.get(2).map(String::as_str) == Some("if-shell")
                    && call
                        .get(5)
                        .is_some_and(|a| a == &format!("={COORDINATOR_SESSION_NAME}:"))
            })
            .expect("expected a kill-session for the coordinator");
        let old_pane_read = calls
            .iter()
            .position(|call| {
                call.get(2).map(String::as_str) == Some("display-message")
                    && call.last().map(String::as_str) == Some("#{pane_id}")
            })
            .expect("expected a live pane-id read for the coordinator");
        let new = calls
            .iter()
            .position(|call| call.get(2).map(String::as_str) == Some("new-session"))
            .expect("expected a new-session for the replacement");
        assert!(
            kill < new,
            "the old session must be killed before the replacement is created"
        );
        assert!(
            old_pane_read < kill,
            "the old pane id must be refreshed from the live session before it is killed"
        );

        let audit_path =
            audit::default_audit_log_path().expect("a test process always resolves its isolated audit path");
        let contents = std::fs::read_to_string(&audit_path).unwrap_or_default();
        // Match on this test's own freshly-minted `new_spawn_token` rather
        // than file position: several sibling tests in this module also call
        // `recreate_after_confirmation`, each appending its own
        // `coordinator_recreate` record to the same shared audit file, so
        // "the last line" is not reliably this test's own record.
        let record_line = contents
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|v| v["event"] == "coordinator_recreate" && v["new_spawn_token"] == record.spawn_token)
            .expect("expected a coordinator_recreate audit record for this test's own fresh spawn token");
        assert_eq!(record_line["outcome"], "success");
        assert_eq!(record_line["reason"], "recreate_operator_reset");
        assert_eq!(record_line["trigger"], "operator_confirmation");
        assert_eq!(record_line["existing_session_disposition"], "engine_killed_session");
        assert_eq!(record_line["existing_process_disposition"], "live_when_terminated");
        assert_eq!(record_line["old_pane_id"], "%42");
        assert_eq!(record_line["new_pane_id"], "%42");
        assert!(
            record_line["liveness_evidence"]["last_passed_at_epoch_s"]
                .as_i64()
                .is_some()
        );
        assert!(
            record_line["relaunch_command"]
                .as_str()
                .is_some_and(|command| command.contains("initial-prompt.py 'claude'"))
        );
    }

    #[tokio::test]
    async fn operator_reset_new_session_carries_current_binary_and_environment() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        let record = recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "sonnet", dir.path(), &NoneProbe),
            "token",
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .unwrap();

        let calls = server.calls();
        let new_session = calls
            .iter()
            .find(|call| call.get(2).map(String::as_str) == Some("new-session"))
            .expect("expected a new-session call");
        assert!(
            new_session
                .windows(2)
                .any(|pair| pair[0] == "-e" && pair[1] == format!("{SPAWN_TOKEN_ENV}={}", record.spawn_token)),
            "the replacement must launch with its own fresh spawn token, got {new_session:?}"
        );
        assert!(
            new_session
                .windows(2)
                .any(|pair| pair[0] == "-e" && pair[1].starts_with(&format!("{SESSION_SCHEMA_ENV}="))),
            "the replacement must mirror the current session schema, got {new_session:?}"
        );
        crate::tmux_session_options::assert_color_environment(new_session);
        assert!(
            new_session
                .iter()
                .any(|arg| arg.contains("initial-prompt.py 'claude' --model") && arg.contains("sonnet")),
            "the replacement must launch the current claude binary with the requested model, got {new_session:?}"
        );
        assert!(
            new_session.iter().any(|arg| arg.contains("--settings")
                && arg.contains(&boss_ssh_transport::shell_quote(inbox::COORDINATOR_INBOUND_SETTINGS))),
            "the coordinator must explicitly accept cross-session input for reset delivery, got {new_session:?}"
        );
    }

    #[tokio::test]
    async fn operator_reset_never_touches_worker_sessions() {
        const WORKER_SESSION: &str = "boss-slot1-exec123";
        let (db, tmux, server, dir) = fixture(FakeTmux::new(
            vec![COORDINATOR_SESSION_NAME, WORKER_SESSION],
            Some("token"),
            "0",
        ));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
            "token",
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .unwrap();

        assert!(
            server.calls().iter().all(|call| {
                call.get(2).map(String::as_str) != Some("if-shell")
                    || call
                        .get(5)
                        .is_some_and(|a| a == &format!("={COORDINATOR_SESSION_NAME}:"))
            }),
            "no kill-session may name anything but the coordinator session"
        );
    }

    #[tokio::test]
    async fn operator_reset_leaves_no_orphaned_session_behind() {
        let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
            "token",
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .unwrap();

        let calls = server.calls();
        let kills = calls
            .iter()
            .filter(|call| call.get(2).map(String::as_str) == Some("if-shell"))
            .count();
        let creates = calls
            .iter()
            .filter(|call| call.get(2).map(String::as_str) == Some("new-session"))
            .count();
        assert_eq!(kills, 1, "expected exactly one kill-session, got {kills}");
        assert_eq!(creates, 1, "expected exactly one new-session, got {creates}");
    }

    #[tokio::test]
    async fn operator_reset_surfaces_a_failure_to_create_the_replacement() {
        let (db, tmux, _server, _dir) = fixture(FakeTmux::new(vec![COORDINATOR_SESSION_NAME], Some("token"), "0"));
        db.record_coordinator_tmux_spawn_intent(COORDINATOR_SESSION_NAME, "token", "opus", None)
            .unwrap();
        db.record_coordinator_tmux_session_created("token").unwrap();

        let missing = PathBuf::from("/tmp/boss-coordinator-reset-does-not-exist");
        let err = recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "opus", &missing, &NoneProbe),
            "token",
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not prepared"), "unexpected error: {err:#}");
    }

    // --- coordinator session handoff brief ---

    #[tokio::test]
    async fn fresh_session_launches_with_the_start_brief_as_its_initial_prompt() {
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();

        let (tmux, server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();

        let command = new_session_command(&server.calls()).expect("a new-session call");
        assert!(command.contains("initial-prompt.py"), "{command}");
        assert!(!command.contains("$(cat"), "{command}");
        assert!(!command.contains("NO HANDOFF"), "{command}");
        assert_eq!(
            std::fs::read_to_string(
                dir.path()
                    .with_extension("coordinator-input")
                    .join("initial-prompt.txt")
            )
            .unwrap(),
            prepare_session_start_brief(
                &db,
                dir.path(),
                None,
                CoordinatorStartReason::FirstCreation,
                &[],
                None,
                &db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
            ),
        );
        let brief = start_brief(dir.path());
        assert!(
            brief.contains("NO HANDOFF: none is expected"),
            "the very first session must not be told a handoff is missing, got {brief:?}"
        );
        assert!(brief.contains("first coordinator session on this engine"), "{brief}");
        let authorization = db.coordinator_handoff_authorization().unwrap().unwrap();
        assert!(!brief.contains(&authorization));
        fn assert_no_credential(path: &Path, credential: &str) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    assert_no_credential(&path, credential);
                } else {
                    assert!(
                        !std::fs::read_to_string(&path).unwrap().contains(credential),
                        "{}",
                        path.display()
                    );
                }
            }
        }
        assert_no_credential(dir.path(), &authorization);
        assert!(
            !server.calls().iter().flatten().any(|arg| arg.contains(&authorization)),
            "credential must not be exported to tmux or launch arguments"
        );
        assert!(
            !std::fs::read_to_string(dir.path().join(RENDERED_PROMPT_FILENAME))
                .unwrap()
                .contains(&authorization)
        );
        use std::os::unix::fs::PermissionsExt;
        let brief_path = dir
            .path()
            .join(".claude")
            .join(coordinator_handoff::START_BRIEF_FILENAME);
        assert_eq!(
            std::fs::metadata(brief_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn restart_after_a_dead_pane_briefs_the_handoff_the_ended_session_wrote() {
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
        let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        db.set_coordinator_handoff(
            "- greyarea is shut down (operator said so)",
            &created.spawn_token,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();

        // The claude process exited; the tmux session survives with a dead pane.
        let (tmux, server) = tmux_for(FakeTmux::new(
            vec![COORDINATOR_SESSION_NAME],
            Some(&created.spawn_token),
            "1",
        ));
        let replacement = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        assert_ne!(replacement.spawn_token, created.spawn_token);
        assert!(new_session_command(&server.calls()).is_some());

        let brief = start_brief(dir.path());
        assert!(
            brief.contains("HANDOFF PRESENT: written by the session that just ended"),
            "{brief}"
        );
        assert!(brief.contains("claude process exited"), "{brief}");
        assert!(brief.contains("- greyarea is shut down (operator said so)"), "{brief}");
        assert!(!brief.contains("HANDOFF STALE"), "{brief}");
    }

    #[tokio::test]
    async fn restart_with_no_handoff_ever_written_is_loud_about_it() {
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
        let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();

        // The whole tmux session vanished (engine/tmux restart) with no
        // handoff ever written.
        let (tmux, _server) = tmux_for(FakeTmux::new(vec![], Some(&created.spawn_token), "0"));
        ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();

        let brief = start_brief(dir.path());
        assert!(brief.contains("NO HANDOFF AVAILABLE"), "{brief}");
        assert!(brief.contains("tmux session no longer existed"), "{brief}");
        assert!(brief.contains("the session that just ended (started"), "{brief}");
        assert!(!brief.contains("none is expected"), "{brief}");
    }

    #[tokio::test]
    async fn restart_flags_a_handoff_from_an_earlier_session_as_stale() {
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
        let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        // Written by some session before `created` — the one that just
        // ended was killed before it ever refreshed it.
        db.set_coordinator_handoff("- old fact", "an-older-session", 1_700_000_000)
            .unwrap();

        let (tmux, _server) = tmux_for(FakeTmux::new(
            vec![COORDINATOR_SESSION_NAME],
            Some(&created.spawn_token),
            "1",
        ));
        ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();

        let brief = start_brief(dir.path());
        assert!(brief.contains("HANDOFF STALE"), "{brief}");
        assert!(brief.contains("never wrote a handoff"), "{brief}");
        assert!(brief.contains("- old fact"), "{brief}");
    }

    #[tokio::test]
    async fn operator_reset_brief_names_the_reset_and_an_unreadable_handoff() {
        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(RENDERED_PROMPT_FILENAME), "prompt v1").unwrap();
        let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
        let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
            .await
            .unwrap();
        db.set_metadata(crate::work::HANDOFF_METADATA_KEY, "{corrupt").unwrap();

        let (tmux, _server) = tmux_for(FakeTmux::new(
            vec![COORDINATOR_SESSION_NAME],
            Some(&created.spawn_token),
            "0",
        ));
        recreate_after_confirmation(
            &spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe),
            &created.spawn_token,
            CoordinatorRecreateReason::OperatorReset,
            false,
        )
        .await
        .unwrap();

        let brief = start_brief(dir.path());
        assert!(brief.contains("operator explicitly reset the coordinator"), "{brief}");
        assert!(brief.contains("HANDOFF UNREADABLE"), "{brief}");
        assert!(brief.contains("not valid JSON"), "{brief}");
        assert!(!brief.contains("NO HANDOFF AVAILABLE"), "{brief}");
    }
}
