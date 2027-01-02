//! `FrontendRequest` handlers — app/boss session registration, engine responses, shutdown.
//!
//! App registration excludes automated callers before considering restart
//! recovery. See [`super::Dispatch`] for the per-request context.

use super::coordinator_chat::CoordinatorInstanceError;
use super::coordinator_state::CoordinatorInstalledVersionCacheEntry;
use super::tmux_state::PreflightTmuxError;
use super::*;
use boss_engine_runtime::coordinator_tmux::ClaudeVersionProbe;

const COORDINATOR_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Launch-time coordinator-lane experiment resolution. Resolved once per
/// spawn so the durable `experiment_arms` record and the `--autocompact`
/// launch flag always agree.
pub(super) struct CoordinatorLaunchExperiments {
    pub(super) experiment_arms: String,
    pub(super) auto_compact_window: Option<&'static str>,
}

pub(super) fn coordinator_launch_experiments(
    feature_flags: &boss_feature_flags::FeatureFlagsStore,
) -> CoordinatorLaunchExperiments {
    let arms = feature_flags.resolve_coordinator_experiment_arms();
    let auto_compact_window = arms
        .is_treated(boss_feature_flags::COORDINATOR_AUTOCOMPACT_EXPERIMENT)
        .then_some(boss_engine_runtime::coordinator_tmux::inbox::COORDINATOR_AUTO_COMPACT_WINDOW);
    CoordinatorLaunchExperiments {
        experiment_arms: arms.encode(),
        auto_compact_window,
    }
}

fn coordinator_session_enrolled_in_size_rotation(record: &boss_work_db::CoordinatorTmuxRecord) -> bool {
    record
        .experiment_arms
        .as_deref()
        .and_then(|raw| boss_feature_flags::ExperimentArmSet::decode(raw).ok())
        .is_some_and(|arms| arms.is_treated(boss_feature_flags::COORDINATOR_SIZE_ROTATION_EXPERIMENT))
}

fn coordinator_size_rotation_flag_active(feature_flags: &boss_feature_flags::FeatureFlagsStore) -> bool {
    feature_flags
        .resolve_coordinator_experiment_arms()
        .is_treated(boss_feature_flags::COORDINATOR_SIZE_ROTATION_EXPERIMENT)
}

pub(super) async fn handle_register_app_session(ctx: Dispatch, _req: boss_protocol::rpc::RegisterAppSession) {
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    {
        // Trust the peer if any of:
        //   (a) it matches the declared app pid exactly. The
        //       engine reads `BOSS_APP_PID` at startup; the
        //       macOS app sets this before spawning the engine
        //       (necessary because `bazel run` daemonizes,
        //       which severs the engine's process tree from
        //       the app and breaks ancestor-walk auth).
        //   (b) the peer pid appears in the engine's ancestor
        //       chain (covers direct-launch scenarios like
        //       `swift run` where no daemonizing wrapper
        //       exists).
        //   (c) APP RESTART against a surviving engine: the
        //       trusted app pid belongs to a now-dead process
        //       and a fresh app instance is connecting. The
        //       engine correctly stays up on a same-version
        //       relaunch, so the relaunched app must be able to
        //       re-attach its session — otherwise the stale pid
        //       rejects `RegisterAppSession` forever, no
        //       `app_session` is registered, and every
        //       engine→app RPC (`AttachWorkerPane`, reveal) dies
        //       silently. This mirrors engine restart re-attaching
        //       surviving panes: there the app survives and the
        //       engine restarts; here the engine survives and the
        //       app restarts. We require
        //       the old pid to be genuinely dead so a second
        //       live app can't hijack the trust root from the
        //       real one.
        let engine_pid = std::process::id() as libc::pid_t;
        let current_app_pid = server_state.current_app_pid();
        // Autonomous callers cannot acquire the app identity during startup or
        // restart, even when the ordinary worker verb gate is disabled.
        let peer_class = server_state.classify_peer(peer_pid);
        let autonomous = peer_class.is_agent()
            || peer_class.is_coordinator()
            || resolve_status_actor(&server_state, peer_pid) == boss_protocol::LAST_STATUS_ACTOR_BOSS;
        let trust_ok = !autonomous && register_app_session_trust_ok(current_app_pid, peer_pid, engine_pid);
        if !trust_ok {
            tracing::warn!(
                peer_pid = ?peer_pid,
                engine_pid,
                expected_app_pid = ?current_app_pid,
                "register_app_session rejected: peer pid neither matches BOSS_APP_PID nor is an engine ancestor",
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: "register_app_session: peer pid does not match app_pid".to_owned(),
                },
            );
            return;
        }
        // Pin the trust root to the (re)connecting app when no app pid
        // is set yet (e.g. startup discarded a stale BOSS_APP_PID or
        // the engine started without one) or when it differs from a
        // prior stale pid. Keeps RPC authorization (`AttachWorkerPane`,
        // BossOnly/AppOrBoss tiers) and coordinator `BOSS_APP_PID`
        // propagation following the live app. Callers with no peer pid
        // (`None`) leave the trust root unset so in-process unit tests
        // remain permissive.
        match (current_app_pid, peer_pid) {
            (Some(prior), Some(observed)) if prior != observed => {
                server_state.set_app_pid(observed);
                boss_engine_runtime::audit::record_event(
                    "app_session_reattached",
                    &serde_json::json!({
                        "prior_app_pid": prior,
                        "app_pid": observed,
                    }),
                );
                tracing::info!(
                    prior_app_pid = prior,
                    new_app_pid = observed,
                    "app session re-attached: trust root re-pinned to relaunched app",
                );
                // Worker shells are children of the tmux server, not the app
                // process, so a relaunched app never kills any in-flight
                // worker — there is nothing here for the dead-PID sweep to
                // reconcile ahead of its normal periodic pass.
            }
            (None, Some(observed)) => {
                server_state.set_app_pid(observed);
                boss_engine_runtime::audit::record_event(
                    "app_session_pinned",
                    &serde_json::json!({
                        "app_pid": observed,
                    }),
                );
                tracing::info!(
                    new_app_pid = observed,
                    "app session registered: trust root pinned to live app",
                );
            }
            _ => {}
        }
        server_state
            .register_app_session(session_id.clone(), sink.clone())
            .await;
        tracing::info!(session_id = %session_id, "app session registered");
        send_response(&sink, &request_id, FrontendEvent::AppSessionRegistered);
        // Engine restart can land between `run_started` and `spawn_requested`.
        // Retry only the startup rows whose first pass could not establish
        // durable tmux identity: re-sweeping all in-flight rows could
        // duplicate a healthy dispatch still inside its initial spawn
        // round-trip.
        let pane_reconcile_state = server_state.clone();
        boss_task_scope::spawn(async move {
            pane_reconcile_state.retry_startup_pane_reconcile().await;
        });
        // Push pool sizes immediately after registration so the app's
        // WorkersWorkspaceModel can configure its slot ranges before the
        // engine dispatches any AttachWorkerPane. This is the single source
        // of truth: the engine's runtime pool config drives the app's
        // capacity check, so they can never be independently out of sync.
        send_push(&sink, engine_pool_config_event(&server_state));
        // The engine, rather than the app, owns the coordinator's detached
        // tmux session. Attachment is retried by the supervisor until the
        // current app session acknowledges its viewer.
        let state = server_state.clone();
        boss_task_scope::spawn(async move {
            attach_coordinator_to_registered_app(state).await;
        });
        // Mirror the coordinator re-attach for worker panes: a run this
        // engine process spawned under a prior app session (now dead —
        // an app restart) never received `AttachWorkerPane` from anywhere
        // else, so every live tmux-hosted worker needs one now.
        let state = server_state.clone();
        boss_task_scope::spawn(async move {
            state.reattach_worker_panes_to_registered_app().await;
        });
    }
}

fn coordinator_record_matches_expected_token(
    record: Option<&boss_work_db::CoordinatorTmuxRecord>,
    expected_spawn_token: &str,
    force_without_handoff: bool,
) -> bool {
    record.is_some_and(|record| {
        record.spawn_token == expected_spawn_token
            || (force_without_handoff
                && record.spawn_state == "intended"
                && record.previous_spawn_token.as_deref() == Some(expected_spawn_token))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CoordinatorTargetSnapshot {
    pub(super) driver: boss_work_db::CoordinatorDriver,
    backend: boss_protocol::CoordinatorBackend,
    model: String,
    effort: String,
}

impl ServerState {
    pub(crate) fn interactive_coordinator_configured_driver(&self) -> boss_work_db::CoordinatorDriver {
        match self
            .settings
            .get_string(boss_engine_runtime::settings::COORDINATOR_DRIVER_SETTING)
            .as_deref()
        {
            Some(boss_engine_runtime::settings::COORDINATOR_DRIVER_CODEX) => boss_work_db::CoordinatorDriver::Codex,
            _ => boss_work_db::CoordinatorDriver::Claude,
        }
    }

    pub(crate) fn effective_coordinator_driver(&self) -> boss_work_db::CoordinatorDriver {
        if self.interactive_coordinator_configured_driver() == boss_work_db::CoordinatorDriver::Codex
            && self.coordinator_desired_backend() == boss_protocol::CoordinatorBackend::Chat
        {
            boss_work_db::CoordinatorDriver::Codex
        } else {
            boss_work_db::CoordinatorDriver::Claude
        }
    }

    pub(crate) fn interactive_coordinator_configured_model_for(
        &self,
        driver: boss_work_db::CoordinatorDriver,
    ) -> String {
        match driver {
            boss_work_db::CoordinatorDriver::Codex => self
                .settings
                .get_string(boss_engine_runtime::settings::COORDINATOR_CODEX_MODEL_SETTING)
                .unwrap_or_else(|| boss_engine_runtime::settings::DEFAULT_COORDINATOR_CODEX_MODEL.to_owned()),
            boss_work_db::CoordinatorDriver::Claude => self
                .settings
                .get_string(boss_engine_runtime::settings::COORDINATOR_MODEL_SETTING)
                .unwrap_or_else(|| self.coordinator.model.clone()),
        }
    }

    pub(crate) fn effective_coordinator_model(&self) -> String {
        let driver = self.effective_coordinator_driver();
        match driver {
            boss_work_db::CoordinatorDriver::Codex => self.interactive_coordinator_configured_model_for(driver),
            boss_work_db::CoordinatorDriver::Claude => self
                .coordinator
                .model_env_override
                .clone()
                .unwrap_or_else(|| self.interactive_coordinator_configured_model_for(driver)),
        }
    }

    pub(crate) fn effective_coordinator_effort(&self) -> String {
        match self.effective_coordinator_driver() {
            boss_work_db::CoordinatorDriver::Codex => self
                .settings
                .get_string(boss_engine_runtime::settings::COORDINATOR_CODEX_EFFORT_SETTING)
                .unwrap_or_else(|| boss_engine_runtime::settings::DEFAULT_COORDINATOR_CODEX_EFFORT.to_owned()),
            boss_work_db::CoordinatorDriver::Claude => self
                .settings
                .get_string(boss_engine_runtime::settings::COORDINATOR_EFFORT_SETTING)
                .unwrap_or_else(|| "default".to_owned()),
        }
    }

    pub(super) fn snapshot_coordinator_target(&self, auto_upgrade: bool) -> CoordinatorTargetSnapshot {
        let backend = if auto_upgrade {
            boss_protocol::CoordinatorBackend::Chat
        } else {
            self.coordinator_desired_backend()
        };
        let driver = if auto_upgrade {
            boss_work_db::CoordinatorDriver::Claude
        } else {
            self.effective_coordinator_driver()
        };
        let model = match driver {
            boss_work_db::CoordinatorDriver::Codex => self.interactive_coordinator_configured_model_for(driver),
            boss_work_db::CoordinatorDriver::Claude => self
                .coordinator
                .model_env_override
                .clone()
                .unwrap_or_else(|| self.interactive_coordinator_configured_model_for(driver)),
        };
        let effort = match driver {
            boss_work_db::CoordinatorDriver::Codex => self
                .settings
                .get_string(boss_engine_runtime::settings::COORDINATOR_CODEX_EFFORT_SETTING)
                .unwrap_or_else(|| boss_engine_runtime::settings::DEFAULT_COORDINATOR_CODEX_EFFORT.to_owned()),
            boss_work_db::CoordinatorDriver::Claude => self
                .settings
                .get_string(boss_engine_runtime::settings::COORDINATOR_EFFORT_SETTING)
                .unwrap_or_else(|| "default".to_owned()),
        };
        CoordinatorTargetSnapshot {
            driver,
            backend,
            model,
            effort,
        }
    }

    pub(crate) fn coordinators_config_snapshot(&self) -> boss_protocol::CoordinatorsConfigSnapshot {
        let native_chat_enabled = self.coordinator_desired_backend() == boss_protocol::CoordinatorBackend::Chat;
        let interactive_configured_driver = self.interactive_coordinator_configured_driver();
        let interactive_driver = self.effective_coordinator_driver();
        let interactive_configured_model = self.interactive_coordinator_configured_model_for(interactive_driver);
        let interactive_model = self.effective_coordinator_model();
        let interactive_effort = self.effective_coordinator_effort();
        let interactive_record = self
            .work_db
            .coordinator_tmux_record()
            .ok()
            .flatten()
            .filter(|rec| rec.spawn_state == "created");
        let (
            interactive_running,
            interactive_running_driver,
            interactive_running_model,
            interactive_running_effort,
            interactive_restart_pending,
        ) = match interactive_record {
            Some(rec) => {
                let running_driver = rec.driver.as_str().to_owned();
                let running_model = if rec.model.is_empty() {
                    interactive_model.clone()
                } else {
                    rec.model
                };
                let running_effort = rec.effort.unwrap_or_else(|| "default".to_owned());
                let restart_pending = running_driver != interactive_driver.as_str()
                    || running_model != interactive_model
                    || running_effort != interactive_effort;
                (
                    true,
                    Some(running_driver),
                    Some(running_model),
                    Some(running_effort),
                    restart_pending,
                )
            }
            None => (false, None, None, None, false),
        };
        let env_override_active = interactive_driver == boss_work_db::CoordinatorDriver::Claude;
        let interactive = boss_protocol::CoordinatorConfigStatus::builder()
            .driver(interactive_driver.as_str())
            .configured_driver(interactive_configured_driver.as_str())
            .model(interactive_model)
            .effort(interactive_effort)
            .configured_model(interactive_configured_model)
            .maybe_env_override_var(
                env_override_active
                    .then(|| {
                        self.coordinator
                            .model_env_override
                            .as_ref()
                            .map(|_| boss_engine_runtime::config::COORDINATOR_MODEL_ENV.to_owned())
                    })
                    .flatten(),
            )
            .maybe_env_override_value(
                env_override_active
                    .then(|| self.coordinator.model_env_override.clone())
                    .flatten(),
            )
            .running(interactive_running)
            .maybe_running_driver(interactive_running_driver)
            .maybe_running_model(interactive_running_model)
            .maybe_running_effort(interactive_running_effort)
            .restart_pending(interactive_restart_pending)
            .busy(false)
            .enabled(true)
            .native_chat_enabled(native_chat_enabled)
            .build();

        let bg_model = self
            .settings
            .get_string(boss_engine_runtime::settings::BG_COORDINATOR_MODEL_SETTING)
            .unwrap_or_else(|| "opus".to_owned());
        let bg_effort = self
            .settings
            .get_string(boss_engine_runtime::settings::BG_COORDINATOR_EFFORT_SETTING)
            .unwrap_or_else(|| "medium".to_owned());
        let bg_enabled = self.feature_flags.is_enabled("background_coordinator");
        let bg_busy = self
            .background
            .bg_coordinator_event
            .lock()
            .expect("background event mutex poisoned")
            .is_some();
        let bg_running = self
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .running_session
            .clone();
        let (bg_is_running, bg_running_model, bg_running_effort, bg_restart_pending) = match bg_running {
            Some(running) => {
                let restart_pending =
                    running.model != bg_model || running.effort.as_deref() != Some(bg_effort.as_str());
                (true, Some(running.model), running.effort, restart_pending)
            }
            None => (false, None, None, false),
        };
        let background = boss_protocol::CoordinatorConfigStatus::builder()
            .model(bg_model.clone())
            .effort(bg_effort)
            .configured_model(bg_model)
            .running(bg_is_running)
            .maybe_running_model(bg_running_model)
            .maybe_running_effort(bg_running_effort)
            .restart_pending(bg_restart_pending)
            .busy(bg_busy)
            .enabled(bg_enabled)
            .build();

        boss_protocol::CoordinatorsConfigSnapshot {
            interactive,
            background,
        }
    }

    pub(crate) async fn broadcast_engine_pool_config(&self) {
        self.push_to_app_session(engine_pool_config_event(self)).await;
    }
}

/// The pool-size and coordinator-model snapshot, shared by the push at
/// session registration and the `get_engine_pool_config` read.
pub(super) fn engine_pool_config_event(server_state: &ServerState) -> FrontendEvent {
    let coordinators = server_state.coordinators_config_snapshot();
    FrontendEvent::EnginePoolConfig {
        worker_slots: server_state.worker_pool_size,
        automation_slots: server_state.automation_pool_size,
        review_slots: server_state.review_pool_size,
        coordinator_model: coordinators.interactive.model.clone(),
        coordinator_effort: Some(coordinators.interactive.effort.clone()),
        coordinators: Some(coordinators),
    }
}

pub(super) async fn attach_coordinator_to_registered_app(server_state: Arc<ServerState>) {
    let mut timing = boss_engine_runtime::startup_timing::StartupTimeline::begin_runtime("coordinator_attach");
    // This is a genuine attach entry point (app launch/relaunch/reconnect),
    // not the supervisor's flat 10s unattached-retry loop that
    // `coordinator_installed_version_cache` exists to rate-limit. Clear it
    // so registration always re-probes `claude --version`, otherwise an
    // upgrade installed after the cache was first populated is never
    // observed for the lifetime of this engine process.
    *server_state
        .coordinator
        .installed_version_cache
        .lock()
        .expect("coordinator installed-version cache mutex poisoned") = None;
    let tmux = match server_state.preflight_tmux() {
        Ok(tmux) => tmux,
        Err(error @ PreflightTmuxError::Unavailable { .. }) => {
            tracing::warn!(%error, "coordinator tmux attach skipped");
            return;
        }
        Err(error) => {
            tracing::error!(%error, "coordinator tmux attach skipped");
            return;
        }
    };
    let legacy_tmux =
        boss_tmux::Tmux::for_legacy_label_server_with_runner(tmux.program().to_path_buf(), tmux.runner()).ok();
    let working_directory = match server_state.coordinator_session_directory() {
        Ok(path) => path,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "failed to resolve coordinator session directory");
            return;
        }
    };
    let desired_backend = server_state.coordinator_desired_backend();
    let existing_is_chat = server_state
        .work_db
        .coordinator_tmux_record()
        .ok()
        .flatten()
        .is_some_and(|rec| rec.backend == boss_protocol::CoordinatorBackend::Chat);
    let (outcome, active_tmux) = {
        let _guard = server_state.coordinator.tmux_lock.lock().await;
        timing.mark("lifecycle_lock");
        let chat_ctx = server_state.coordinator_chat_launch_context(&_guard);
        let active_tmux = boss_engine_runtime::coordinator_tmux::resolve_active_handle(&tmux, legacy_tmux.as_ref())
            .await
            .clone();
        timing.mark("resolve_tmux");
        let launch_experiments = coordinator_launch_experiments(&server_state.feature_flags);
        let desired_model = server_state.effective_coordinator_model();
        let desired_effort = server_state.effective_coordinator_effort();
        let outcome = match boss_engine_runtime::coordinator_tmux::ensure_for_attach_with_chat(
            &boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
                .work_db(server_state.work_db.as_ref())
                .tmux(&active_tmux)
                .create_tmux(&tmux)
                .model(&desired_model)
                .effort(&desired_effort)
                .working_directory(&working_directory)
                .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
                .design_docs(&server_state.design_docs)
                .maybe_engine_socket_path(server_state.coordinator_engine_socket())
                .maybe_app_pid(server_state.current_app_pid())
                .experiment_arms(launch_experiments.experiment_arms.as_str())
                .maybe_auto_compact_window(launch_experiments.auto_compact_window)
                .backend(desired_backend)
                .chat(&chat_ctx)
                .engine_prompt_render(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::ENGINE_COORDINATOR_PROMPT_RENDER_FLAG),
                )
                .direct_developer_mode(server_state.settings.is_enabled("coordinator.direct_developer_mode"))
                .threads_enabled(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG),
                )
                .structured_handoff_enabled(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
                )
                .worker_shell_single_registration(
                    server_state
                        .feature_flags
                        .is_enabled(boss_engine_driver::flags::WORKER_SHELL_SINGLE_REGISTRATION.name),
                )
                .build(),
        )
        .await
        {
            Ok(state) => state,
            Err(error) => {
                let reason = format!("{error:#}");
                tracing::error!(error = %reason, "failed to create or recover coordinator tmux session");
                if desired_backend == boss_protocol::CoordinatorBackend::Chat || existing_is_chat {
                    server_state
                        .record_coordinator_chat_failure(
                            reason,
                            boss_engine_runtime::coordinator_tmux::chat_backend::failure_auth_state(&error),
                        )
                        .await;
                }
                return;
            }
        };
        timing.mark("ensure_session");
        match outcome.chat_service.clone() {
            Some(service) => server_state.install_coordinator_chat_service(service, &_guard).await,
            None => server_state.clear_coordinator_chat_service().await,
        }
        timing.mark("install_chat_service");
        (outcome, active_tmux)
    };
    let record = outcome.record;
    brief_adopted_coordinator_with_authorization(&server_state, &record);
    request_coordinator_attachment(server_state.clone(), &active_tmux, record).await;
    timing.mark("viewer_attachment");
}

/// A coordinator session the engine adopted — it outlived an engine or app
/// restart, or the deploy that introduced handoff authorization — was never
/// handed the current credential in a session-start brief. Deliver it to the
/// main session's inbox now so rolling writes and reset requests work without
/// the session first having to ask. Detached and best-effort: attach never
/// waits on inbox delivery, and the outcome is audited by
/// `deliver_authorization`.
fn brief_adopted_coordinator_with_authorization(
    server_state: &Arc<ServerState>,
    record: &boss_work_db::CoordinatorTmuxRecord,
) {
    match server_state
        .work_db
        .coordinator_handoff_authorization_delivered_to(&record.spawn_token)
    {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not read whether the adopted coordinator holds its handoff credential; delivering it"
            );
        }
    }
    tracing::info!(
        spawn_token = %record.spawn_token,
        "adopted coordinator session has not received its handoff credential; delivering it to the main session inbox"
    );
    let state = server_state.clone();
    boss_task_scope::spawn(async move {
        let outcome = super::coordinator_handoff::deliver_authorization(state, "adoption").await;
        if !outcome.requested {
            tracing::error!(detail = %outcome.detail, "adopted coordinator did not receive its handoff credential");
        }
    });
}

pub(super) async fn refresh_coordinator_pid(
    server_state: &ServerState,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
) {
    match boss_engine_runtime::coordinator_tmux::pane_pid(tmux, record).await {
        Ok(pid) => server_state.set_boss_pid(pid),
        Err(error) => {
            server_state.clear_boss_pid();
            tracing::warn!(%error, "could not refresh coordinator trust-root pid");
        }
    }
}

async fn running_adapter_version(
    server_state: &ServerState,
    record: &boss_work_db::CoordinatorTmuxRecord,
) -> Option<String> {
    if record.backend != boss_protocol::CoordinatorBackend::Chat {
        return None;
    }
    server_state
        .live_coordinator_chat_service()?
        .activity_snapshot()
        .await
        .ok()
        .and_then(|snap| snap.agent_version)
}

pub(super) async fn request_coordinator_attachment(
    server_state: Arc<ServerState>,
    tmux: &boss_tmux::Tmux,
    record: boss_work_db::CoordinatorTmuxRecord,
) {
    let mut timing = boss_engine_runtime::startup_timing::StartupTimeline::begin_runtime("coordinator_viewer_request");
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_ATTACH_DURING_HISTORY_IMPORT_FLAG)
    {
        // Also covers a runtime rollback during an import that started with
        // concurrent attachment enabled, including supervisor retry requests.
        let _history = server_state.coordinator.history_import_lock.lock().await;
    }
    timing.mark("history_import_barrier");
    refresh_coordinator_pid(&server_state, tmux, &record).await;
    timing.mark("pane_pid");
    let tmux_program = tmux.program().display().to_string();
    let Some(tmux_socket_path) = tmux.socket_path().map(|path| path.display().to_string()) else {
        tracing::error!("coordinator tmux attach skipped: handle has no socket path");
        return;
    };
    // This function has three call sites: app registration (above, via
    // `attach_coordinator_to_registered_app`), the coordinator supervisor's
    // restart branch (server.rs, exponential backoff), and its healthy
    // `Ok(None)` branch (server.rs, a flat 10s retry while the app has
    // registered but not yet acknowledged this spawn token). That last one
    // repeats indefinitely whenever the app keeps failing to attach —
    // exactly the degraded state where the engine can least afford an
    // extra subprocess every pass. The *installed* claude/adapter versions can
    // change at any time (an upgrade), so this cache exists purely to
    // rate-limit that retry loop, not to assert the value is immutable —
    // `attach_coordinator_to_registered_app` clears it on every genuine
    // attach entry point so registration always re-probes.
    let cached_installed_versions = {
        let cache = server_state
            .coordinator
            .installed_version_cache
            .lock()
            .expect("coordinator installed-version cache mutex poisoned");
        cache
            .as_ref()
            .filter(|entry| entry.spawn_token == record.spawn_token)
            .map(|entry| (entry.installed_version.clone(), entry.installed_adapter_version.clone()))
    };
    let (installed_claude_version, installed_adapter_version) = match cached_installed_versions {
        _ if record.driver == boss_work_db::CoordinatorDriver::Codex => (None, None),
        Some(installed) => installed,
        None => {
            let probed_claude = boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe
                .probe()
                .await;
            let probed_adapter = if record.backend == boss_protocol::CoordinatorBackend::Chat {
                boss_engine_runtime::coordinator_tmux::probe_installed_adapter_version(
                    server_state.coordinator.acp_adapter_cmd.as_deref(),
                )
                .await
            } else {
                None
            };
            *server_state
                .coordinator
                .installed_version_cache
                .lock()
                .expect("coordinator installed-version cache mutex poisoned") = Some(
                CoordinatorInstalledVersionCacheEntry::builder()
                    .spawn_token(record.spawn_token.clone())
                    .maybe_installed_version(probed_claude.clone())
                    .maybe_installed_adapter_version(probed_adapter.clone())
                    .probed_at(Instant::now())
                    .build(),
            );
            (probed_claude, probed_adapter)
        }
    };
    let running_adapter = running_adapter_version(&server_state, &record).await;
    timing.mark("version_probes");
    let coordinator_update_available_version = boss_engine_runtime::coordinator_tmux::coordinator_update_available(
        &record,
        installed_claude_version.as_deref(),
    );
    let coordinator_adapter_update_available_version =
        boss_engine_runtime::coordinator_tmux::coordinator_adapter_update_available(
            running_adapter.as_deref(),
            installed_adapter_version.as_deref(),
        );
    match server_state
        .send_to_app(
            EngineToAppRequest::AttachCoordinatorPane(boss_protocol::AttachCoordinatorPaneInput {
                session_name: record.session_name.clone(),
                spawn_token: record.spawn_token.clone(),
                model: record.model.clone(),
                effort: record.effort.clone(),
                tmux_program,
                tmux_socket_path,
                coordinator_update_available_version: coordinator_update_available_version.clone(),
                coordinator_adapter_update_available_version: coordinator_adapter_update_available_version.clone(),
                backend: record.backend,
            }),
            Duration::from_secs(5),
        )
        .await
    {
        Ok(EngineToAppResponse::AttachCoordinatorPane { result: Ok(_) }) => {
            *server_state
                .coordinator
                .attached_spawn_token
                .lock()
                .expect("coordinator attached token mutex poisoned") = Some(record.spawn_token.clone());
            if let Some(entry) = server_state
                .coordinator
                .installed_version_cache
                .lock()
                .expect("coordinator installed-version cache mutex poisoned")
                .as_mut()
                .filter(|entry| entry.spawn_token == record.spawn_token)
            {
                entry.advertised_update_available_version = coordinator_update_available_version;
                entry.advertised_adapter_update_available_version = coordinator_adapter_update_available_version;
            }
            tracing::info!("attached app Boss pane to coordinator tmux session");
        }
        Ok(response) => tracing::warn!(
            ?response,
            "coordinator session exists but app did not attach its viewer"
        ),
        Err(error) => tracing::debug!(%error, "coordinator session exists without an app viewer"),
    }
    timing.mark("app_rpc");
}

/// Re-probe an already attached coordinator at a deliberately low cadence.
/// `claude` and adapter upgrades happen at most a few times a week, so one
/// short version probe every [`COORDINATOR_UPDATE_CHECK_INTERVAL`] per
/// attached session is enough to surface an update without turning the
/// supervisor's 10-second health check into recurring process churn. Re-using
/// `request_coordinator_attachment` pushes the same pane descriptor the app
/// already renders, but only after either optional banner value changed;
/// `Some` to `None` clears a banner after a downgrade or reset.
pub(super) async fn refresh_coordinator_update_available(
    server_state: Arc<ServerState>,
    tmux: &boss_tmux::Tmux,
    record: boss_work_db::CoordinatorTmuxRecord,
) -> super::coordinator_auto_upgrade::PendingCoordinatorUpgrade {
    if record.driver == boss_work_db::CoordinatorDriver::Codex {
        return super::coordinator_auto_upgrade::PendingCoordinatorUpgrade::default();
    }
    let existing_entry = server_state
        .coordinator
        .installed_version_cache
        .lock()
        .expect("coordinator installed-version cache mutex poisoned")
        .clone()
        .filter(|entry| entry.spawn_token == record.spawn_token);

    // Only the subprocess spawn needs rate-limiting to
    // `COORDINATOR_UPDATE_CHECK_INTERVAL`; the comparison against the cached
    // installed version below is free, so it always runs. This makes an
    // un-acked push (the app's 5s attach timeout, a busy/disconnected app)
    // self-healing on the very next 10s supervisor pass instead of being
    // deferred by a full interval alongside the probe.
    let should_probe = coordinator_update_probe_due(existing_entry.as_ref(), &record.spawn_token);
    let (freshly_probed_claude, freshly_probed_adapter) = if should_probe {
        let probed_claude = boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe
            .probe()
            .await;
        let probed_adapter = if record.backend == boss_protocol::CoordinatorBackend::Chat {
            boss_engine_runtime::coordinator_tmux::probe_installed_adapter_version(
                server_state.coordinator.acp_adapter_cmd.as_deref(),
            )
            .await
        } else {
            None
        };
        tracing::info!(
            spawn_token = %record.spawn_token,
            installed_version = ?probed_claude,
            installed_adapter_version = ?probed_adapter,
            "coordinator update probe ran",
        );
        (Some(probed_claude), Some(probed_adapter))
    } else {
        (None, None)
    };

    let running_adapter = running_adapter_version(&server_state, &record).await;
    let decision = refresh_decision(
        existing_entry.as_ref(),
        &record,
        running_adapter.as_deref(),
        freshly_probed_claude,
        freshly_probed_adapter,
    );
    if decision.should_push {
        tracing::info!(
            spawn_token = %record.spawn_token,
            previous_advertised = ?existing_entry
                .as_ref()
                .and_then(|entry| entry.advertised_update_available_version.as_deref()),
            advertised = ?decision.update_available_version,
            previous_adapter_advertised = ?existing_entry
                .as_ref()
                .and_then(|entry| entry.advertised_adapter_update_available_version.as_deref()),
            adapter_advertised = ?decision.adapter_update_available_version,
            "coordinator update availability changed; pushing to app",
        );
    }
    let probed_at = if should_probe {
        Instant::now()
    } else {
        existing_entry
            .as_ref()
            .map_or_else(Instant::now, |entry| entry.probed_at)
    };
    *server_state
        .coordinator
        .installed_version_cache
        .lock()
        .expect("coordinator installed-version cache mutex poisoned") = Some(
        CoordinatorInstalledVersionCacheEntry::builder()
            .spawn_token(record.spawn_token.clone())
            .maybe_installed_version(decision.installed_version)
            .maybe_installed_adapter_version(decision.installed_adapter_version)
            .probed_at(probed_at)
            .maybe_advertised_update_available_version(
                existing_entry
                    .as_ref()
                    .and_then(|entry| entry.advertised_update_available_version.clone()),
            )
            .maybe_advertised_adapter_update_available_version(
                existing_entry.and_then(|entry| entry.advertised_adapter_update_available_version),
            )
            .build(),
    );

    let pending = super::coordinator_auto_upgrade::PendingCoordinatorUpgrade {
        claude: record
            .launched_claude_version
            .clone()
            .zip(decision.update_available_version),
        adapter: running_adapter.zip(decision.adapter_update_available_version),
    };

    if decision.should_push {
        request_coordinator_attachment(server_state, tmux, record).await;
    }

    pending
}

fn coordinator_update_probe_due(cache: Option<&CoordinatorInstalledVersionCacheEntry>, spawn_token: &str) -> bool {
    cache.is_none_or(|entry| {
        entry.spawn_token != spawn_token || entry.probed_at.elapsed() >= COORDINATOR_UPDATE_CHECK_INTERVAL
    })
}

/// Pure decision core of [`refresh_coordinator_update_available`]: given the
/// cached entry (if any, already filtered to this spawn token), the
/// coordinator record, the running adapter version (if any), and this pass's
/// fresh probe results (`None` when the probe was not yet due), determines the
/// installed versions to carry forward, the banner values this pass would
/// advertise, and whether either advertised value needs to be pushed again.
struct RefreshDecision {
    installed_version: Option<String>,
    installed_adapter_version: Option<String>,
    update_available_version: Option<String>,
    adapter_update_available_version: Option<String>,
    should_push: bool,
}

fn refresh_decision(
    existing_entry: Option<&CoordinatorInstalledVersionCacheEntry>,
    record: &boss_work_db::CoordinatorTmuxRecord,
    running_adapter_version: Option<&str>,
    freshly_probed_claude: Option<Option<String>>,
    freshly_probed_adapter: Option<Option<String>>,
) -> RefreshDecision {
    let installed_version = match freshly_probed_claude {
        Some(probed) => probed,
        None => existing_entry.and_then(|entry| entry.installed_version.clone()),
    };
    let installed_adapter_version = match freshly_probed_adapter {
        Some(probed) => probed,
        None => existing_entry.and_then(|entry| entry.installed_adapter_version.clone()),
    };
    let advertised_update_available_version =
        existing_entry.and_then(|entry| entry.advertised_update_available_version.clone());
    let advertised_adapter_update_available_version =
        existing_entry.and_then(|entry| entry.advertised_adapter_update_available_version.clone());
    let update_available_version =
        boss_engine_runtime::coordinator_tmux::coordinator_update_available(record, installed_version.as_deref());
    let adapter_update_available_version = boss_engine_runtime::coordinator_tmux::coordinator_adapter_update_available(
        running_adapter_version,
        installed_adapter_version.as_deref(),
    );
    let should_push = advertised_update_available_version != update_available_version
        || advertised_adapter_update_available_version != adapter_update_available_version;
    RefreshDecision {
        installed_version,
        installed_adapter_version,
        update_available_version,
        adapter_update_available_version,
        should_push,
    }
}

#[cfg(test)]
mod update_available_tests {
    use super::*;

    fn record_with_launched_version(version: &str) -> boss_work_db::CoordinatorTmuxRecord {
        boss_work_db::CoordinatorTmuxRecord::builder()
            .session_name("boss-coordinator")
            .spawn_token("token")
            .spawn_state("created")
            .model("opus")
            .launched_claude_version(version)
            .build()
    }

    #[test]
    fn update_banner_transitions_are_pushed_only_when_the_value_changes() {
        let older = record_with_launched_version("2.1.237");
        let shown = boss_engine_runtime::coordinator_tmux::coordinator_update_available(&older, Some("2.1.238"));
        assert_eq!(
            shown.as_deref(),
            Some("2.1.238"),
            "an attached session discovers an upgrade without restart"
        );

        // No cache entry yet (nothing advertised): a due probe that finds the
        // upgrade must push.
        let decision = refresh_decision(None, &older, None, Some(Some("2.1.238".to_owned())), None);
        assert_eq!(decision.installed_version.as_deref(), Some("2.1.238"));
        assert_eq!(decision.update_available_version.as_deref(), Some("2.1.238"));
        assert!(decision.should_push, "the changed value is pushed to show the banner");

        let advertised_shown = CoordinatorInstalledVersionCacheEntry::builder()
            .spawn_token("token")
            .installed_version("2.1.238")
            .probed_at(Instant::now())
            .maybe_advertised_update_available_version(shown.clone())
            .build();
        // A downgrade back to the launched version clears the banner and must
        // still push, since the advertised value changes from Some to None.
        let clearing = refresh_decision(
            Some(&advertised_shown),
            &older,
            None,
            Some(Some("2.1.237".to_owned())),
            None,
        );
        assert_eq!(clearing.installed_version.as_deref(), Some("2.1.237"));
        assert_eq!(clearing.update_available_version, None);
        assert!(clearing.should_push, "the clear is another push-worthy transition");

        let mut advertised_cleared = advertised_shown.clone();
        advertised_cleared.advertised_update_available_version = None;
        advertised_cleared.installed_version = Some("2.1.237".to_owned());
        // Repeating an unchanged clear on a later pass emits no redundant push.
        let repeat_clear = refresh_decision(
            Some(&advertised_cleared),
            &older,
            None,
            Some(Some("2.1.237".to_owned())),
            None,
        );
        assert!(
            !repeat_clear.should_push,
            "repeating an unchanged clear emits no redundant update"
        );

        // An adapter-only upgrade triggers a push even when claude is unchanged.
        let adapter_upgrade = refresh_decision(
            Some(&advertised_cleared),
            &older,
            Some("0.110.0-boss.1"),
            None,
            Some(Some("0.110.0-boss.2".to_owned())),
        );
        assert_eq!(
            adapter_upgrade.adapter_update_available_version.as_deref(),
            Some("0.110.0-boss.2")
        );
        assert!(adapter_upgrade.should_push, "adapter upgrade must trigger push");
    }

    #[test]
    fn unacked_push_is_retried_on_the_next_pass_without_waiting_for_the_next_probe() {
        let older = record_with_launched_version("2.1.237");
        // The app never acked the previous push: `advertised_update_available_version`
        // is still `None` even though the installed version already reflects the
        // upgrade from a prior probe.
        let unacked = CoordinatorInstalledVersionCacheEntry::builder()
            .spawn_token("token")
            .installed_version("2.1.238")
            .probed_at(Instant::now())
            .build();
        // No fresh probe this pass (not due yet) — the comparison must still
        // recompute from the cached installed version and push again.
        let decision = refresh_decision(Some(&unacked), &older, None, None, None);
        assert_eq!(
            decision.installed_version.as_deref(),
            Some("2.1.238"),
            "the cached installed version is carried forward when no probe ran"
        );
        assert_eq!(
            decision.update_available_version.as_deref(),
            Some("2.1.238"),
            "the advertised banner value is derived from the cached installed version"
        );
        assert!(
            decision.should_push,
            "an un-acked push must retry on the next pass instead of waiting a full day"
        );
    }

    #[test]
    fn attached_update_probe_runs_on_the_configured_interval_not_on_every_supervisor_pass() {
        assert!(
            COORDINATOR_UPDATE_CHECK_INTERVAL <= Duration::from_secs(20 * 60),
            "the probe must fire well within a typical app uptime, or the banner only appears after a UI restart",
        );

        let recent = CoordinatorInstalledVersionCacheEntry::builder()
            .spawn_token("token")
            .installed_version("2.1.237")
            .probed_at(Instant::now())
            .build();
        assert!(
            !coordinator_update_probe_due(Some(&recent), "token"),
            "a healthy supervisor pass (10s cadence) reuses the recent result instead of \
             spawning a subprocess every pass"
        );

        let mut halfway = recent.clone();
        halfway.probed_at = Instant::now() - COORDINATOR_UPDATE_CHECK_INTERVAL / 2;
        assert!(
            !coordinator_update_probe_due(Some(&halfway), "token"),
            "the probe is not yet due at half the interval"
        );

        let mut old = halfway.clone();
        old.probed_at = Instant::now() - COORDINATOR_UPDATE_CHECK_INTERVAL;
        assert!(
            coordinator_update_probe_due(Some(&old), "token"),
            "once the configured interval has elapsed, the probe is due again"
        );
        assert!(coordinator_update_probe_due(Some(&old), "replacement-token"));
    }
}

/// Replace the durable coordinator only after the UI has confirmed the loss
/// of the current conversation — either an automatic model-mismatch prompt
/// or a user-initiated reset (see `reason`). The app cannot choose a
/// session name or model here; both remain engine-owned configuration.
pub(super) async fn handle_recreate_coordinator(ctx: Dispatch, req: boss_protocol::rpc::RecreateCoordinator) {
    boss_engine_runtime::audit::record_event(
        "coordinator_reset_handler_started",
        &serde_json::json!({
            "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
        "request_id": ctx.request_id, "since_rpc_received_ms": ctx.recv_instant.elapsed().as_millis(),
        }),
    );
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let boss_protocol::rpc::RecreateCoordinator {
        expected_spawn_token,
        reason,
        force_without_handoff,
    } = req;
    let app_session_id = server_state
        .app_session
        .lock()
        .await
        .as_ref()
        .map(|handle| handle.session_id.clone());
    if app_session_id.as_deref() != Some(session_id.as_str()) {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Error {
                message: "recreate_coordinator: only the app session may replace the coordinator".to_owned(),
            },
        );
        return;
    }
    let tmux = match server_state.preflight_tmux() {
        Ok(tmux) => tmux,
        Err(error) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: format!("recreate_coordinator: {error}"),
                },
            );
            return;
        }
    };
    let working_directory = match server_state.coordinator_session_directory() {
        Ok(path) => path,
        Err(error) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: format!("recreate_coordinator: session directory: {error:#}"),
                },
            );
            return;
        }
    };
    if server_state
        .coordinator
        .reset_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Error {
                message: "recreate_coordinator: a coordinator reset is already in progress".to_owned(),
            },
        );
        return;
    }
    // The handoff wait can take 30 seconds. `handle_frontend_connection` awaits
    // each handler in the connection's read loop, so awaiting it here would
    // stall every other request on the app connection, including the app's
    // replies to engine-to-app requests. Detach it; the reply still lands on
    // the original `request_id`.
    boss_task_scope::spawn(async move {
        let _in_flight = ResetInFlight(server_state.coordinator.reset_in_flight.clone());
        let _ = CoordinatorReset::builder()
            .server_state(server_state)
            .reply((sink, request_id))
            .tmux(tmux)
            .working_directory(working_directory)
            .expected_spawn_token(expected_spawn_token)
            .reason(reason)
            .force_without_handoff(force_without_handoff)
            .build()
            .run()
            .await;
    });
}

/// Engine-initiated automatic idle upgrade, reusing [`CoordinatorReset`] end
/// to end with `require_fresh_handoff = true` so delivery failure or a missing
/// fresh handoff aborts cleanly without force-killing the running session.
pub(super) async fn run_auto_upgrade_reset(
    server_state: Arc<ServerState>,
    tmux: boss_tmux::Tmux,
    working_directory: std::path::PathBuf,
    expected_spawn_token: String,
    post_upgrade_notice: String,
) -> bool {
    if server_state
        .coordinator
        .reset_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        tracing::info!("coordinator auto-upgrade skipped: a coordinator reset is already in progress");
        return false;
    }
    let _in_flight = ResetInFlight(server_state.coordinator.reset_in_flight.clone());
    CoordinatorReset::builder()
        .server_state(server_state)
        .tmux(tmux)
        .working_directory(working_directory)
        .expected_spawn_token(expected_spawn_token)
        .reason(boss_protocol::CoordinatorRecreateReason::AutoUpgrade)
        .force_without_handoff(false)
        .require_fresh_handoff(true)
        .post_upgrade_notice(post_upgrade_notice)
        .build()
        .run()
        .await
}

/// Clears the in-flight reset flag however the detached reset ends.
struct ResetInFlight(Arc<AtomicBool>);

impl Drop for ResetInFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Everything the detached tail of `handle_recreate_coordinator` (and automatic
/// idle coordinator upgrades) needs.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct CoordinatorReset {
    server_state: Arc<ServerState>,
    reply: Option<(Arc<SessionSink>, String)>,
    tmux: boss_tmux::Tmux,
    working_directory: std::path::PathBuf,
    expected_spawn_token: String,
    reason: boss_protocol::CoordinatorRecreateReason,
    force_without_handoff: bool,
    /// When true (automatic idle upgrades), abort without force-killing if
    /// no fresh handoff was written during grace.
    #[builder(default)]
    require_fresh_handoff: bool,
    /// Optional one-line system notice appended to the new chat session after
    /// a successful replacement.
    post_upgrade_notice: Option<String>,
}

impl CoordinatorReset {
    fn send_error(reply: Option<&(Arc<SessionSink>, String)>, message: String) {
        if let Some((sink, request_id)) = reply {
            send_response(sink, request_id, FrontendEvent::Error { message });
        }
    }

    fn record_auto_upgrade_abort(spawn_token: &str, reason: &str) {
        boss_engine_runtime::audit::record_event(
            "coordinator_auto_upgrade_aborted",
            &serde_json::json!({
                "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
                "spawn_token": spawn_token,
                "reason": reason,
            }),
        );
        tracing::warn!(
            spawn_token = %spawn_token,
            reason,
            "coordinator auto-upgrade aborted; leaving running session untouched"
        );
    }

    /// Checks non-actor auto-upgrade preconditions: registered app session,
    /// explicit `has_draft == Some(false)`, unchanged token, and chat backend
    /// on both the running record and desired configuration.
    async fn check_auto_upgrade_app_and_backend(
        server_state: &ServerState,
        expected_spawn_token: &str,
    ) -> Result<(), &'static str> {
        if server_state.app_session.lock().await.is_none() {
            return Err("app_disconnected");
        }
        match server_state.coordinator_has_draft() {
            Some(false) => {}
            Some(true) => return Err("draft_present"),
            None => return Err("draft_unknown"),
        }
        let Some(record) = server_state.work_db.coordinator_tmux_record().ok().flatten() else {
            return Err("no_live_session");
        };
        if record.spawn_token != expected_spawn_token {
            return Err("session_changed");
        }
        if record.backend != boss_protocol::CoordinatorBackend::Chat
            || server_state.coordinator_desired_backend() != boss_protocol::CoordinatorBackend::Chat
        {
            return Err("backend_changed");
        }
        Ok(())
    }

    /// Pre-lock quiescence gate for `require_fresh_handoff` resets.
    async fn check_auto_upgrade_quiescent_pre_lock(
        server_state: &ServerState,
        expected_spawn_token: &str,
    ) -> Result<(), &'static str> {
        Self::check_auto_upgrade_app_and_backend(server_state, expected_spawn_token).await?;
        let Some(service) = server_state.live_coordinator_chat_service() else {
            return Err("chat_service_missing");
        };
        let snap = service.activity_snapshot().await.map_err(|_| "chat_service_stopped")?;
        if let Some(reason) = snap.busy_reason() {
            return Err(reason);
        }
        Ok(())
    }

    /// Post-lock quiescence gate for `require_fresh_handoff` resets. Atomically
    /// checks and freezes the live chat actor so no new operator/engine prompt
    /// can be accepted or dispatched into the outgoing generation while
    /// replacement starts. Returns the frozen service handle so callers can
    /// unfreeze it if replacement aborts before teardown.
    async fn freeze_auto_upgrade_quiescent_locked(
        server_state: &ServerState,
        expected_spawn_token: &str,
    ) -> Result<boss_engine_coordinator_chat::ChatService, &'static str> {
        Self::check_auto_upgrade_app_and_backend(server_state, expected_spawn_token).await?;
        let Some(service) = server_state.live_coordinator_chat_service() else {
            return Err("chat_service_missing");
        };
        match service.freeze_if_quiescent().await {
            Ok(Ok(())) => {}
            Ok(Err(snap)) => return Err(snap.busy_reason().unwrap_or("coordinator_busy")),
            Err(_) => return Err("chat_service_stopped"),
        }
        // Re-verify app connection, draft state, and backend once frozen in
        // case one flipped concurrently with `freeze_if_quiescent`.
        if let Err(reason) = Self::check_auto_upgrade_app_and_backend(server_state, expected_spawn_token).await {
            service.unfreeze().await;
            return Err(reason);
        }
        Ok(service)
    }

    async fn run(self) -> bool {
        let Self {
            server_state,
            reply,
            tmux,
            working_directory,
            expected_spawn_token,
            reason,
            force_without_handoff,
            require_fresh_handoff,
            post_upgrade_notice,
        } = self;
        let replacement = replace_coordinator_through_handoff(
            CoordinatorReplacement::builder()
                .server_state(&server_state)
                .tmux(&tmux)
                .working_directory(&working_directory)
                .expected_spawn_token(&expected_spawn_token)
                .reason(reason)
                .force_without_handoff(force_without_handoff)
                .require_fresh_handoff(require_fresh_handoff)
                .maybe_post_upgrade_notice(post_upgrade_notice.as_deref())
                .still_wanted(&|| true)
                .on_stale_handoff(&|| {
                    Self::send_error(reply.as_ref(), format!(
                        "Coordinator reset: no fresh handoff was written within {}s (or the coordinator's turn ended without one). Restarting with potentially missing context.",
                        server_state.coordinator.handoff_timeout.as_secs()
                    ))
                })
                .build(),
        )
        .await
        .map(|replaced| replaced.outcome);
        match replacement {
            // The replacement is always freshly created on the durable socket
            // (`recreate_after_confirmation`'s `create_tmux` argument, above) —
            // it never lands on the legacy `-L boss` server, even when the old
            // session being replaced did, so this attach always targets `tmux`.
            Ok(outcome) => {
                // Correlated completion so the app settles its retry ledger.
                if let Some((sink, request_id)) = &reply {
                    send_response(sink, request_id, FrontendEvent::CoordinatorRecreated);
                }
                request_coordinator_attachment(server_state.clone(), &tmux, outcome.record).await;
                true
            }
            Err(failure) => {
                Self::send_error(
                    reply.as_ref(),
                    format!("recreate_coordinator: {}", failure.error_text()),
                );
                false
            }
        }
    }
}

/// Which step of a handoff-then-recreate replacement stopped it.
enum ReplacementFailure {
    /// Target preflight failed before disturbing the live coordinator session.
    Preflight(anyhow::Error),
    /// The handoff request could not be delivered or awaited.
    HandoffDelivery(anyhow::Error),
    /// The coordinator's turn ended or the grace window expired without a
    /// fresh handoff, and the caller required one. The session is untouched.
    HandoffNotWritten,
    /// The recreation lifecycle lock could not be taken (the session changed
    /// or another lifecycle operation is busy).
    RecreationLock(anyhow::Error),
    /// The caller's `still_wanted` check declined once the lock was held.
    Aborted,
    /// Recreating the session failed.
    Recreation(anyhow::Error),
}

impl ReplacementFailure {
    /// Short phase name for audit rows.
    fn phase(&self) -> &'static str {
        match self {
            Self::Preflight(_) => "preflight",
            Self::HandoffDelivery(_) => "handoff_delivery",
            Self::HandoffNotWritten => "handoff_not_written",
            Self::RecreationLock(_) => "recreation_lock",
            Self::Aborted => "aborted",
            Self::Recreation(_) => "recreation",
        }
    }

    fn error_text(&self) -> String {
        match self {
            Self::Preflight(error)
            | Self::HandoffDelivery(error)
            | Self::RecreationLock(error)
            | Self::Recreation(error) => {
                format!("{error:#}")
            }
            Self::HandoffNotWritten => "no fresh handoff was written".to_owned(),
            Self::Aborted => "replacement no longer wanted".to_owned(),
        }
    }
}

/// A successful replacement: the new session and whether it was started
/// from a fresh handoff.
struct ReplacedCoordinator {
    outcome: boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome,
    fresh_handoff: bool,
}

/// Inputs to [`replace_coordinator_through_handoff`], shared by the operator
/// reset and the unattended context-size rotation.
#[derive(bon::Builder)]
struct CoordinatorReplacement<'a> {
    server_state: &'a Arc<ServerState>,
    tmux: &'a boss_tmux::Tmux,
    working_directory: &'a std::path::Path,
    expected_spawn_token: &'a str,
    reason: boss_protocol::CoordinatorRecreateReason,
    force_without_handoff: bool,
    /// Fail with [`ReplacementFailure::HandoffNotWritten`], leaving the live
    /// session untouched, when no fresh handoff was written. For unattended
    /// callers, where no operator has accepted restarting without one.
    require_fresh_handoff: bool,
    post_upgrade_notice: Option<&'a str>,
    /// Checked once the recreation lock is held; `false` aborts the
    /// replacement with [`ReplacementFailure::Aborted`].
    still_wanted: &'a (dyn Fn() -> bool + Sync),
    /// Called under the recreation lock when the replacement will go ahead
    /// without a fresh handoff and was not forced.
    on_stale_handoff: &'a (dyn Fn() + Sync),
}

/// The handoff -> lock -> recreate -> install-chat-service pipeline for
/// replacing the coordinator session, including recording a chat-backend
/// failure when recreation fails. The caller reports the result its own way.
async fn replace_coordinator_through_handoff(
    plan: CoordinatorReplacement<'_>,
) -> Result<ReplacedCoordinator, ReplacementFailure> {
    let CoordinatorReplacement {
        server_state,
        tmux,
        working_directory,
        expected_spawn_token,
        reason,
        force_without_handoff,
        require_fresh_handoff,
        still_wanted,
        on_stale_handoff,
        post_upgrade_notice,
    } = plan;
    let legacy_tmux =
        boss_tmux::Tmux::for_legacy_label_server_with_runner(tmux.program().to_path_buf(), tmux.runner()).ok();
    let auto_upgrade = reason == boss_protocol::CoordinatorRecreateReason::AutoUpgrade;
    let initial_record = server_state.work_db.coordinator_tmux_record().ok().flatten();
    let is_failed_intended_retry = force_without_handoff
        && initial_record.as_ref().is_some_and(|rec| {
            rec.spawn_state == "intended" && rec.previous_spawn_token.as_deref() == Some(expected_spawn_token)
        });
    let source_driver = initial_record.as_ref().map(|rec| rec.driver).unwrap_or_default();
    let initial_target = server_state.snapshot_coordinator_target(auto_upgrade);
    let is_driver_switch = initial_record
        .as_ref()
        .is_some_and(|rec| rec.spawn_state != "intended" && rec.driver != initial_target.driver);
    let token_initially_valid = initial_record
        .as_ref()
        .is_some_and(|rec| rec.spawn_token == expected_spawn_token || is_failed_intended_retry);

    // Non-destructive target preflight runs before requesting a handoff or
    // disturbing the live session whenever switching drivers or targeting Codex.
    if token_initially_valid && (is_driver_switch || initial_target.driver == boss_work_db::CoordinatorDriver::Codex) {
        if initial_target.driver == boss_work_db::CoordinatorDriver::Codex {
            boss_engine_runtime::settings::validate_codex_coordinator_model(&initial_target.model)
                .map_err(ReplacementFailure::Preflight)?;
        }
        let preflight_chat_ctx = {
            let guard = boss_engine_runtime::coordinator_tmux::reset_handoff::acquire_lifecycle_lock(
                &server_state.coordinator.tmux_lock,
                expected_spawn_token,
                "preflight",
            )
            .await
            .map_err(ReplacementFailure::RecreationLock)?;
            let mut ctx = server_state.coordinator_chat_launch_context(&guard);
            ctx.driver = initial_target.driver;
            ctx
        };
        let active_tmux =
            boss_engine_runtime::coordinator_tmux::resolve_active_handle(tmux, legacy_tmux.as_ref()).await;
        let launch_experiments = coordinator_launch_experiments(&server_state.feature_flags);
        boss_engine_runtime::coordinator_tmux::preflight_target_without_disturbing_source(
            &boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
                .work_db(server_state.work_db.as_ref())
                .tmux(active_tmux)
                .create_tmux(tmux)
                .model(&initial_target.model)
                .effort(&initial_target.effort)
                .working_directory(working_directory)
                .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
                .design_docs(&server_state.design_docs)
                .maybe_engine_socket_path(server_state.coordinator_engine_socket())
                .maybe_app_pid(server_state.current_app_pid())
                .experiment_arms(launch_experiments.experiment_arms.as_str())
                .maybe_auto_compact_window(launch_experiments.auto_compact_window)
                .backend(initial_target.backend)
                .chat(&preflight_chat_ctx)
                .engine_prompt_render(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::ENGINE_COORDINATOR_PROMPT_RENDER_FLAG),
                )
                .direct_developer_mode(server_state.settings.is_enabled("coordinator.direct_developer_mode"))
                .threads_enabled(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG),
                )
                .structured_handoff_enabled(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
                )
                .worker_shell_single_registration(
                    server_state
                        .feature_flags
                        .is_enabled(boss_engine_driver::flags::WORKER_SHELL_SINGLE_REGISTRATION.name),
                )
                .build(),
        )
        .await
        .map_err(ReplacementFailure::Preflight)?;
    }

    // The lifecycle lock is held only for the validate-and-send phase inside
    // `request_and_wait`, so the supervisor stays free to recover while we
    // await a write.
    use boss_engine_runtime::coordinator_tmux::reset_handoff::HandoffWaitOutcome;
    let handoff_outcome = if is_failed_intended_retry {
        HandoffWaitOutcome::NoWrite
    } else {
        let active_tmux =
            boss_engine_runtime::coordinator_tmux::resolve_active_handle(tmux, legacy_tmux.as_ref()).await;
        let delivery = super::coordinator_handoff::ServerHandoffDelivery::new(server_state.clone());
        boss_engine_runtime::coordinator_tmux::reset_handoff::request_and_wait(
            boss_engine_runtime::coordinator_tmux::reset_handoff::HandoffRequest::builder()
                .work_db(server_state.work_db.as_ref())
                .tmux(active_tmux)
                .lifecycle_lock(&server_state.coordinator.tmux_lock)
                .written(&server_state.coordinator.handoff_written)
                .expected_token(expected_spawn_token)
                .force(force_without_handoff)
                .timeout(server_state.coordinator.handoff_timeout)
                .delivery(&delivery)
                .reason(reason)
                .require_fresh(auto_upgrade || (is_driver_switch && !force_without_handoff))
                .codex_inline_handoff_write(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::CODEX_COORDINATOR_INLINE_HANDOFF_WRITE_FLAG),
                )
                .structured_handoff_enabled(
                    server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
                )
                .build(),
        )
        .await
        .map_err(ReplacementFailure::HandoffDelivery)?
    };
    let fresh_handoff = !matches!(
        handoff_outcome,
        HandoffWaitOutcome::NoWrite | HandoffWaitOutcome::TurnStillActive
    );
    if is_driver_switch && !force_without_handoff && !matches!(handoff_outcome, HandoffWaitOutcome::Written) {
        let detail = match handoff_outcome {
            HandoffWaitOutcome::NoWrite => "no fresh handoff was written before the grace window elapsed",
            HandoffWaitOutcome::TurnStillActive => "the handoff turn did not finish within the grace window",
            HandoffWaitOutcome::NoSession => "no live coordinator session could receive the handoff request",
            HandoffWaitOutcome::Written => unreachable!(),
        };
        return Err(ReplacementFailure::HandoffDelivery(anyhow::anyhow!(
            "{}: {detail}. The coordinator session is still running.",
            boss_engine_runtime::coordinator_tmux::reset_handoff::DELIVERY_FAILED_PREFIX
        )));
    }
    if require_fresh_handoff && !matches!(handoff_outcome, HandoffWaitOutcome::Written) {
        if auto_upgrade {
            let abort_reason = match handoff_outcome {
                HandoffWaitOutcome::NoWrite => "no_fresh_handoff",
                HandoffWaitOutcome::NoSession => "no_live_session",
                HandoffWaitOutcome::TurnStillActive => "handoff_turn_still_active",
                HandoffWaitOutcome::Written => unreachable!(),
            };
            CoordinatorReset::record_auto_upgrade_abort(expected_spawn_token, abort_reason);
        }
        return Err(ReplacementFailure::HandoffNotWritten);
    }
    if auto_upgrade
        && let Err(abort_reason) =
            CoordinatorReset::check_auto_upgrade_quiescent_pre_lock(server_state, expected_spawn_token).await
    {
        CoordinatorReset::record_auto_upgrade_abort(expected_spawn_token, abort_reason);
        return Err(ReplacementFailure::Aborted);
    }
    // Take the recreation lock before announcing a missing handoff: a restart
    // that is then refused as busy must never have been announced.
    let guard = boss_engine_runtime::coordinator_tmux::reset_handoff::acquire_lifecycle_lock(
        &server_state.coordinator.tmux_lock,
        expected_spawn_token,
        "recreation",
    )
    .await
    .map_err(ReplacementFailure::RecreationLock)?;
    if !still_wanted() {
        return Err(ReplacementFailure::Aborted);
    }
    // `request_and_wait` releases the lifecycle lock while awaiting the
    // handoff. Re-check the durable token after re-locking: another
    // replacement may have installed a new generation in the meantime, and
    // freezing/withdrawing its queue would corrupt that winning generation.
    let current_record = server_state.work_db.coordinator_tmux_record().ok().flatten();
    let token_still_current =
        coordinator_record_matches_expected_token(current_record.as_ref(), expected_spawn_token, force_without_handoff);
    if !token_still_current {
        tracing::info!(
            expected_spawn_token,
            current_spawn_token = current_record.as_ref().map(|record| record.spawn_token.as_str()),
            "coordinator replacement abandoned: session changed while waiting for the lifecycle lock"
        );
        return Err(ReplacementFailure::Aborted);
    }
    let current_target = server_state.snapshot_coordinator_target(auto_upgrade);
    if current_target != initial_target {
        return Err(ReplacementFailure::RecreationLock(anyhow::anyhow!(
            "coordinator target settings changed while preparing replacement; review the updated settings and apply again"
        )));
    }
    let frozen_service = if auto_upgrade {
        match CoordinatorReset::freeze_auto_upgrade_quiescent_locked(server_state, expected_spawn_token).await {
            Ok(service) => Some(service),
            Err(abort_reason) => {
                CoordinatorReset::record_auto_upgrade_abort(expected_spawn_token, abort_reason);
                return Err(ReplacementFailure::Aborted);
            }
        }
    } else {
        None
    };

    // Freeze the outgoing chat generation, persist fail-closed recovery
    // context for driver switches and explicit no-fresh-handoff replacements,
    // then withdraw unsent queued prompts only after recovery succeeds.
    let mut prepared_service = frozen_service;
    let replacement_recovery_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_REPLACEMENT_RECOVERY_FLAG);
    if !is_failed_intended_retry && replacement_recovery_enabled && (is_driver_switch || force_without_handoff) {
        let live_service = server_state.live_coordinator_chat_service();
        let mut prep = if let Some(service) = live_service.as_ref() {
            match service.prepare_for_replacement().await {
                Ok(prep) => {
                    if prepared_service.is_none() {
                        prepared_service = Some(service.clone());
                    }
                    Some(prep)
                }
                Err(boss_engine_coordinator_chat::ChatError::NotRunning(_)) => None,
                Err(error) => {
                    return Err(ReplacementFailure::Recreation(anyhow::anyhow!(
                        "preparing retiring coordinator chat session for replacement: {error}"
                    )));
                }
            }
        } else {
            None
        };
        // Terminal mode has no chat generation to recover. Avoid the
        // authorization read, redaction and file writes entirely.
        let needs_recovery_brief = prep.is_some()
            && (force_without_handoff
                || !fresh_handoff
                || prep
                    .as_ref()
                    .is_some_and(|p| p.interrupted_turn || !p.interrupted_agents.is_empty()));
        let mut recovery_capture_succeeded = true;
        if needs_recovery_brief {
            let build_res = persist_switch_recovery_brief(
                server_state,
                SwitchRecoveryRequest::builder()
                    .instance_id(boss_work_db::MAIN_COORDINATOR_INSTANCE_ID)
                    .working_directory(working_directory)
                    .previous_spawn_token(expected_spawn_token)
                    .source_driver(source_driver)
                    .target_driver(current_target.driver)
                    .forced_without_handoff(force_without_handoff)
                    .maybe_prep(prep.as_ref())
                    .build(),
            )
            .await;
            if let Err(error) = build_res {
                recovery_capture_succeeded = false;
                if force_without_handoff {
                    // A forced reset is the emergency escape from a broken
                    // coordinator. Never let best-effort recovery capture
                    // veto it; proceed with the explicit no-fresh-handoff
                    // semantics instead. Keep the retiring service frozen:
                    // the normal teardown path replaces it, and a recreation
                    // failure below unfreezes it again.
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "forced coordinator replacement continuing without a recovery brief"
                    );
                    boss_engine_runtime::coordinator_handoff::clear_switch_recovery(working_directory);
                } else {
                    if let Some(service) = prepared_service.take() {
                        service.unfreeze().await;
                    }
                    return Err(ReplacementFailure::Recreation(error));
                }
            }
        } else {
            boss_engine_runtime::coordinator_handoff::clear_switch_recovery(working_directory);
        }
        if recovery_capture_succeeded && let Some(service) = prepared_service.as_ref() {
            match service.withdraw_for_replacement().await {
                Ok(returned) => {
                    if let Some(prep) = prep.as_mut() {
                        prep.returned_to_composer = returned;
                    }
                }
                Err(error) => {
                    if let Some(service) = prepared_service.take() {
                        service.unfreeze().await;
                    }
                    return Err(ReplacementFailure::Recreation(anyhow::anyhow!(
                        "withdrawing retiring coordinator chat queue: {error}"
                    )));
                }
            }
        }
    } else if !is_failed_intended_retry {
        boss_engine_runtime::coordinator_handoff::clear_switch_recovery(working_directory);
    }

    // Clear any in-flight authorization delivery targeting the outgoing `main`
    // session before tearing it down. Other instances keep their own slots.
    if let Ok(mut pending) = server_state.coordinator.authorization_delivery_pending.lock() {
        pending.remove(boss_work_db::MAIN_COORDINATOR_INSTANCE_ID);
    }

    if !fresh_handoff && !force_without_handoff {
        on_stale_handoff();
    }
    // Capture the outgoing coordinator session's final turns before replacing
    // it so usage survives restarts and handoffs intact.
    server_state.sync_coordinator_usage_best_effort(None).await;
    let active_tmux = boss_engine_runtime::coordinator_tmux::resolve_active_handle(tmux, legacy_tmux.as_ref()).await;
    let launch_experiments = coordinator_launch_experiments(&server_state.feature_flags);
    let desired_backend = current_target.backend;
    let desired_model = current_target.model;
    let desired_effort = current_target.effort;
    let mut chat_ctx = server_state.coordinator_chat_launch_context(&guard);
    chat_ctx.driver = current_target.driver;
    let result = boss_engine_runtime::coordinator_tmux::recreate_after_confirmation_with_chat(
        &boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
            .work_db(server_state.work_db.as_ref())
            .tmux(active_tmux)
            .create_tmux(tmux)
            .model(&desired_model)
            .effort(&desired_effort)
            .working_directory(working_directory)
            .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
            .design_docs(&server_state.design_docs)
            .maybe_engine_socket_path(server_state.coordinator_engine_socket())
            .maybe_app_pid(server_state.current_app_pid())
            .experiment_arms(launch_experiments.experiment_arms.as_str())
            .maybe_auto_compact_window(launch_experiments.auto_compact_window)
            .backend(desired_backend)
            .chat(&chat_ctx)
            .engine_prompt_render(
                server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::ENGINE_COORDINATOR_PROMPT_RENDER_FLAG),
            )
            .direct_developer_mode(server_state.settings.is_enabled("coordinator.direct_developer_mode"))
            .threads_enabled(
                server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG),
            )
            .structured_handoff_enabled(
                server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
            )
            .worker_shell_single_registration(
                server_state
                    .feature_flags
                    .is_enabled(boss_engine_driver::flags::WORKER_SHELL_SINGLE_REGISTRATION.name),
            )
            .build(),
        expected_spawn_token,
        reason,
        !fresh_handoff,
    )
    .await;
    if result.is_err()
        && let Some(service) = prepared_service
    {
        service.unfreeze().await;
    }
    match result {
        Ok(outcome) => {
            match outcome.chat_service.clone() {
                Some(service) => {
                    server_state
                        .install_coordinator_chat_service(service.clone(), &guard)
                        .await;
                    if let Some(notice_text) = post_upgrade_notice
                        && let Err(error) = service
                            .append_notice(boss_protocol::CoordinatorChatNoticeKind::Info, notice_text)
                            .await
                    {
                        tracing::warn!(%error, "coordinator auto-upgrade succeeded but failed to append system notice");
                    }
                }
                None => server_state.clear_coordinator_chat_service().await,
            }
            // A driver switch (including a retry of a failed target start)
            // changes the durable running-driver identity. Push the
            // authoritative snapshot now; attach requests alone do not carry
            // the running driver and can arrive before chat state. Ordinary
            // same-driver replacements stay on the existing attach path.
            if is_driver_switch || is_failed_intended_retry {
                server_state.broadcast_engine_pool_config().await;
            }
            Ok(ReplacedCoordinator { outcome, fresh_handoff })
        }
        Err(error) => {
            if desired_backend == boss_protocol::CoordinatorBackend::Chat {
                server_state
                    .record_coordinator_chat_failure(
                        format!("{error:#}"),
                        boss_engine_runtime::coordinator_tmux::chat_backend::failure_auth_state(&error),
                    )
                    .await;
            }
            Err(ReplacementFailure::Recreation(error))
        }
    }
}

impl ServerState {
    /// Recreate `main` through the confirmed handoff path, holding the same
    /// in-flight flag as every other reset. The replacement runs in its own
    /// task, so a caller that goes away cannot drop it part way through. The
    /// caller must not hold `tmux_lock` (that lock *is* the main instance lock).
    pub(super) async fn spawn_main_operator_replacement(
        self: &Arc<Self>,
        tmux: boss_tmux::Tmux,
        expected_spawn_token: String,
    ) -> anyhow::Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        if self
            .coordinator
            .reset_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(CoordinatorInstanceError::ResetInProgress.into());
        }
        let in_flight = ResetInFlight(self.coordinator.reset_in_flight.clone());
        let server_state = self.clone();
        boss_task_scope::spawn(async move {
            let _in_flight = in_flight;
            server_state
                .replace_main_coordinator_for_operator_reset(&tmux, &expected_spawn_token)
                .await
        })
        .await
        .map_err(|error| anyhow::anyhow!("coordinator replacement task failed: {error}"))?
    }

    async fn replace_main_coordinator_for_operator_reset(
        self: &Arc<Self>,
        tmux: &boss_tmux::Tmux,
        expected_spawn_token: &str,
    ) -> anyhow::Result<boss_engine_runtime::coordinator_tmux::CoordinatorLifecycleOutcome> {
        let working_directory = self.coordinator.resolved_session_directory()?;
        replace_coordinator_through_handoff(
            CoordinatorReplacement::builder()
                .server_state(self)
                .tmux(tmux)
                .working_directory(&working_directory)
                .expected_spawn_token(expected_spawn_token)
                .reason(boss_protocol::CoordinatorRecreateReason::OperatorReset)
                .force_without_handoff(false)
                .require_fresh_handoff(false)
                .still_wanted(&|| true)
                .on_stale_handoff(&|| {})
                .build(),
        )
        .await
        .map(|replaced| replaced.outcome)
        .map_err(operator_replacement_error)
    }
}

/// Lost races and a busy session are preconditions the client can retry, so
/// they keep a type; everything else stays an opaque internal failure.
fn operator_replacement_error(failure: ReplacementFailure) -> anyhow::Error {
    match failure {
        ReplacementFailure::Aborted => CoordinatorInstanceError::SessionChanged.into(),
        ReplacementFailure::RecreationLock(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "operator coordinator replacement could not proceed"
            );
            CoordinatorInstanceError::ReplacementBusy.into()
        }
        other => anyhow::anyhow!("{}", other.error_text()),
    }
}

/// The session being replaced, for [`persist_switch_recovery_brief`].
#[derive(bon::Builder)]
pub(super) struct SwitchRecoveryRequest<'a> {
    instance_id: &'a str,
    working_directory: &'a std::path::Path,
    previous_spawn_token: &'a str,
    source_driver: boss_work_db::CoordinatorDriver,
    target_driver: boss_work_db::CoordinatorDriver,
    forced_without_handoff: bool,
    prep: Option<&'a boss_engine_coordinator_chat::service::ReplacementPreparation>,
}

pub(super) async fn persist_switch_recovery_brief(
    server_state: &Arc<ServerState>,
    request: SwitchRecoveryRequest<'_>,
) -> anyhow::Result<()> {
    let SwitchRecoveryRequest {
        instance_id,
        working_directory,
        previous_spawn_token,
        source_driver,
        target_driver,
        forced_without_handoff,
        prep,
    } = request;
    let known_secrets = match server_state
        .work_db
        .coordinator_handoff_authorization_for_instance(instance_id)
    {
        Ok(Some(secret)) => boss_engine_coordinator_chat::CredentialRedactor::new(secret),
        Ok(None) => boss_engine_coordinator_chat::CredentialRedactor::none(),
        Err(err) => {
            anyhow::bail!("fail-closed redaction error: could not read session authorization: {err}");
        }
    };
    let mut generations = Vec::new();
    let skip_gen_id = prep.map(|p| p.generation_id.clone());
    if let Some(store_root) = server_state.coordinator_chat_store_root_for_instance(instance_id) {
        let store = boss_engine_coordinator_chat::GenerationStore::new(store_root);
        let secrets = known_secrets.clone();
        let archived = tokio::task::spawn_blocking(move || {
            boss_engine_coordinator_chat::load_archived_generations_since(&store, 0, skip_gen_id.as_deref(), &secrets)
        })
        .await
        .map_err(|err| anyhow::anyhow!("joining archived conversation load task: {err}"))?
        .map_err(|err| anyhow::anyhow!("loading archived conversation for switch recovery: {err}"))?;
        generations.extend(archived);
    }
    if let Some(prep) = prep {
        generations.push(boss_engine_coordinator_chat::GenerationItems {
            generation_id: prep.generation_id.clone(),
            items: prep.items.clone(),
        });
    }
    let now_epoch_secs = boss_engine_utils::epoch_time::now_epoch_secs();
    let redactor = server_state.conversation_redactor();
    let interrupted_agents = prep.map(|p| p.interrupted_agents.as_slice()).unwrap_or(&[]);
    let interrupted_turn = prep.is_some_and(|p| p.interrupted_turn);
    let artifact = boss_engine_coordinator_chat::conversation::build_switch_recovery(
        boss_engine_coordinator_chat::conversation::SwitchRecoveryInput::builder()
            .generations(&generations)
            .now_epoch_secs(now_epoch_secs)
            .interrupted_turn(interrupted_turn)
            .interrupted_agents(interrupted_agents)
            .build(),
        redactor.as_ref(),
        &known_secrets,
    )
    .map_err(|err| anyhow::anyhow!("fail-closed switch recovery redaction failed: {err}"))?;

    let readonly_file_path = if artifact.total_matched > 0 {
        let export_dir = working_directory.join(boss_engine_runtime::coordinator_handoff::SWITCH_RECOVERY_EXPORT_DIR);
        let safe_suffix: String = previous_spawn_token
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(24)
            .collect();
        let filename = if safe_suffix.is_empty() {
            "switch-recovery.txt".to_owned()
        } else {
            format!("switch-recovery-{safe_suffix}.txt")
        };
        let path = boss_engine_coordinator_chat::conversation::write_readonly_recovery_file(
            &export_dir,
            &filename,
            &artifact.fenced_full_document,
        )
        .map_err(|err| anyhow::anyhow!("writing read-only switch recovery file: {err}"))?;
        Some(path.display().to_string())
    } else {
        None
    };

    let brief = boss_engine_runtime::coordinator_handoff::SwitchRecoveryBrief::builder()
        .previous_spawn_token(previous_spawn_token)
        .source_driver(source_driver.as_str())
        .target_driver(target_driver.as_str())
        .forced_without_handoff(forced_without_handoff)
        .interrupted_turn(artifact.interrupted_turn)
        .interrupted_agents(
            artifact
                .interrupted_agents
                .into_iter()
                .map(|a| boss_engine_runtime::coordinator_handoff::InterruptedAgentRecord {
                    session_id: a.session_id,
                    label: a.label,
                })
                .collect(),
        )
        .referenced_work_ids(artifact.referenced_work_ids)
        .fenced_inline_excerpt(artifact.fenced_inline_excerpt)
        .maybe_readonly_file_path(readonly_file_path)
        .entry_count(artifact.entry_count)
        .total_matched(artifact.total_matched)
        .truncated(artifact.truncated)
        .captured_at_epoch_secs(now_epoch_secs)
        .build();
    boss_engine_runtime::coordinator_handoff::save_switch_recovery(working_directory, &brief)?;
    Ok(())
}

/// Evaluate whether the live coordinator session should rotate automatically
/// because its observed main-session context passed the
/// `coordinator_size_rotation` threshold, and if so spawn the detached
/// handoff-and-recreate task.
pub(super) fn maybe_rotate_coordinator_for_context_size(
    server_state: Arc<ServerState>,
    tmux: boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
) -> Option<tokio::task::JoinHandle<()>> {
    maybe_rotate_coordinator_for_context_size_at(
        server_state,
        tmux,
        record,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
}

pub(super) fn maybe_rotate_coordinator_for_context_size_at(
    server_state: Arc<ServerState>,
    tmux: boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    now_epoch_s: i64,
) -> Option<tokio::task::JoinHandle<()>> {
    use boss_engine_runtime::coordinator_tmux::size_rotation::{SizeRotationDecision, SizeRotationInput};

    let observed_context_tokens = server_state
        .coordinator
        .usage_recorder
        .observed_context_tokens_for(&record.spawn_token);
    let decision = server_state
        .coordinator
        .size_rotation_gate
        .lock()
        .expect("coordinator size rotation gate mutex poisoned")
        .evaluate(
            SizeRotationInput::builder()
                .backend(record.backend)
                .live_spawn_token(&record.spawn_token)
                .session_enrolled(coordinator_session_enrolled_in_size_rotation(record))
                .flag_active(coordinator_size_rotation_flag_active(&server_state.feature_flags))
                .maybe_live_spawned_at_epoch_s(record.spawned_at)
                .maybe_observed_context_tokens(observed_context_tokens)
                .now_epoch_s(now_epoch_s)
                .build(),
        );
    let SizeRotationDecision::Rotate {
        observed_context_tokens,
        threshold_tokens,
    } = decision
    else {
        return None;
    };
    let working_directory = match server_state.coordinator_session_directory() {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator size rotation skipped: session directory unavailable"
            );
            return None;
        }
    };
    if server_state
        .coordinator
        .reset_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let expected_spawn_token = record.spawn_token.clone();
    tracing::info!(
        spawn_token = %expected_spawn_token,
        observed_context_tokens,
        threshold_tokens,
        "coordinator context passed size-rotation threshold; starting handoff rotation"
    );
    boss_engine_runtime::audit::record_event(
        "coordinator_size_rotation_started",
        &serde_json::json!({
            "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
            "spawn_token": expected_spawn_token,
            "observed_context_tokens": observed_context_tokens,
            "threshold_tokens": threshold_tokens,
        }),
    );
    Some(boss_task_scope::spawn(async move {
        let _in_flight = ResetInFlight(server_state.coordinator.reset_in_flight.clone());
        rotate_coordinator_for_context_size(
            server_state,
            tmux,
            working_directory,
            expected_spawn_token,
            observed_context_tokens,
            threshold_tokens,
            now_epoch_s,
        )
        .await;
    }))
}

async fn rotate_coordinator_for_context_size(
    server_state: Arc<ServerState>,
    tmux: boss_tmux::Tmux,
    working_directory: std::path::PathBuf,
    expected_spawn_token: String,
    observed_context_tokens: i64,
    threshold_tokens: i64,
    started_at_epoch_s: i64,
) {
    let replacement = replace_coordinator_through_handoff(
        CoordinatorReplacement::builder()
            .server_state(&server_state)
            .tmux(&tmux)
            .working_directory(&working_directory)
            .expected_spawn_token(&expected_spawn_token)
            .reason(boss_protocol::CoordinatorRecreateReason::ContextSizeRotation)
            .force_without_handoff(false)
            // No operator accepted restarting without a handoff, so a coordinator
            // that did not write one keeps its session and the rotation retries
            // after the failure backoff.
            .require_fresh_handoff(true)
            .still_wanted(&|| coordinator_size_rotation_flag_active(&server_state.feature_flags))
            .on_stale_handoff(&|| {})
            .build(),
    )
    .await;
    match replacement {
        Ok(ReplacedCoordinator { outcome, fresh_handoff }) => {
            server_state
                .coordinator
                .size_rotation_gate
                .lock()
                .expect("coordinator size rotation gate mutex poisoned")
                .record_rotated(started_at_epoch_s);
            tracing::info!(
                old_spawn_token = %expected_spawn_token,
                new_spawn_token = %outcome.record.spawn_token,
                observed_context_tokens,
                threshold_tokens,
                fresh_handoff,
                "coordinator size rotation completed"
            );
            boss_engine_runtime::audit::record_event(
                "coordinator_size_rotation_completed",
                &serde_json::json!({
                    "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
                    "old_spawn_token": expected_spawn_token,
                    "new_spawn_token": outcome.record.spawn_token,
                    "observed_context_tokens": observed_context_tokens,
                    "threshold_tokens": threshold_tokens,
                    "fresh_handoff": fresh_handoff,
                }),
            );
            request_coordinator_attachment(server_state, &tmux, outcome.record).await;
        }
        Err(ReplacementFailure::Aborted) => {
            tracing::info!(
                spawn_token = %expected_spawn_token,
                "coordinator size rotation aborted: kill switch turned off before recreation"
            );
            boss_engine_runtime::audit::record_event(
                "coordinator_size_rotation_aborted",
                &serde_json::json!({
                    "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
                    "spawn_token": expected_spawn_token,
                    "reason": "flag_disabled",
                }),
            );
        }
        Err(failure) => {
            let error_text = failure.error_text();
            tracing::warn!(
                spawn_token = %expected_spawn_token,
                observed_context_tokens,
                threshold_tokens,
                phase = failure.phase(),
                error = %error_text,
                "coordinator size rotation deferred: session left running"
            );
            server_state
                .coordinator
                .size_rotation_gate
                .lock()
                .expect("coordinator size rotation gate mutex poisoned")
                .record_failure(started_at_epoch_s);
            boss_engine_runtime::audit::record_event(
                "coordinator_size_rotation_failed",
                &serde_json::json!({
                    "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
                    "spawn_token": expected_spawn_token,
                    "observed_context_tokens": observed_context_tokens,
                    "threshold_tokens": threshold_tokens,
                    "phase": failure.phase(),
                    "error": error_text,
                }),
            );
        }
    }
}

/// App reports that it can once again host worker panes after a
/// sleep/wake cycle (`GhosttyRuntime` confirmed an active display via
/// `NSWorkspace.didWakeNotification` / `screensDidWakeNotification`).
/// Kicks the scheduler immediately so anything stranded by the sleep —
/// a `ready` row that never got a slot while the app couldn't host a
/// surface — redispatches right away instead of waiting for the next
/// periodic sweep or the scheduler heartbeat.
pub(super) async fn handle_spawn_capability_restored(ctx: Dispatch, _req: boss_protocol::rpc::SpawnCapabilityRestored) {
    let Dispatch {
        server_state, peer_pid, ..
    } = ctx;
    if !server_state.authorize_rpc(RpcTier::AppOrBoss, peer_pid) {
        tracing::warn!(
            peer_pid = ?peer_pid,
            "spawn_capability_restored rejected: caller not in app/Boss subtree",
        );
        return;
    }
    tracing::info!("spawn_capability_restored: kicking scheduler");
    server_state.execution_coordinator.kick();
}

pub(super) async fn handle_engine_response(ctx: Dispatch, req: boss_protocol::rpc::EngineResponse) {
    let Dispatch {
        server_state,
        session_id,
        ..
    } = ctx;
    let boss_protocol::rpc::EngineResponse {
        request_id: response_request_id,
        response,
    } = req;
    {
        server_state
            .deliver_app_response(&session_id, &response_request_id, response)
            .await;
    }
}

pub(super) async fn handle_shutdown(ctx: Dispatch, req: boss_protocol::rpc::Shutdown) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let boss_protocol::rpc::Shutdown { token } = req;
    {
        // The token written to disk at startup is the auth
        // credential — there is no pid-based tier check on
        // purpose. The whole point of the token gate (issue
        // #705) is that "same user / same machine" doesn't
        // separate the legitimate caller (macOS app, boss CLI)
        // from the accidental caller (a `bazel test` that
        // resolved the production socket). The bazel sandbox
        // already denies access to `~/Library/Application
        // Support/`, so a test that lands here without the
        // file in scope will fail with `token_missing` rather
        // than killing a 9-hour-old engine.
        let outcome = match server_state.control_token.as_deref() {
            None => {
                // In-process serve() without a control token —
                // shouldn't happen for any process that has a
                // dialable frontend socket, but the dispatcher
                // is the wrong place to assume that. Reject
                // explicitly rather than panic.
                "token_missing"
            }
            Some(expected) => {
                if constant_time_eq(expected.as_bytes(), token.as_bytes()) {
                    "accepted"
                } else {
                    "token_mismatch"
                }
            }
        };
        boss_engine_runtime::audit::record_shutdown_rpc(outcome, peer_pid);
        if outcome == "accepted" {
            tracing::info!(
                peer_pid = ?peer_pid,
                "shutdown rpc: token accepted — graceful exit pending",
            );
            send_response(&sink, &request_id, FrontendEvent::ShutdownAccepted);
            // Defer the actual notify so the writer task has a
            // chance to drain the ShutdownAccepted frame into
            // the kernel socket buffer before the accept loop
            // breaks. 50 ms is well under the shutdown_workers
            // grace window and well over the time it takes the
            // dispatcher to enqueue + the writer task to flush.
            let trigger = server_state.shutdown_trigger.clone();
            boss_task_scope::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                trigger.notify_one();
            });
        } else {
            tracing::warn!(
                peer_pid = ?peer_pid,
                outcome,
                "shutdown rpc: rejected",
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::ShutdownRejected {
                    reason: outcome.to_owned(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;

    /// `ServerState::coordinator.model` — sourced from
    /// `WorkConfig::coordinator_model` (`BOSS_COORDINATOR_MODEL`, default
    /// `"opus"`) — is independent of the worker effort→model table: a
    /// change to the worker dispatch table must never silently change what
    /// model the coordinator launches on.
    #[test]
    fn coordinator_model_defaults_to_opus_independent_of_effort_table() {
        let (server_state, _temp) = test_server_state();
        assert_eq!(server_state.coordinator.model, "opus");
    }

    /// Pins the `EnginePoolConfig.coordinator_model` push itself: driving
    /// `handle_register_app_session` end-to-end and asserting on the
    /// `FrontendEvent::EnginePoolConfig` it enqueues, rather than only the
    /// `ServerState` default the field is read from. Guards against a
    /// regression that reverts the push's source back to the effort table
    /// while leaving `ServerState::coordinator.model` (and the test above)
    /// untouched.
    #[tokio::test]
    async fn coordinator_model_push_reflects_server_state() {
        let (server_state, _temp) = test_server_state();
        let sink = make_session_sink();
        let ctx = dispatch_ctx(&server_state, &sink);

        handle_register_app_session(ctx, boss_protocol::rpc::RegisterAppSession).await;

        // First envelope is the AppSessionRegistered response; the pool
        // config is pushed immediately after.
        sink.next().await.expect("AppSessionRegistered response");
        let pushed = sink.next().await.expect("EnginePoolConfig push");
        match pushed.payload {
            FrontendEvent::EnginePoolConfig { coordinator_model, .. } => {
                assert_eq!(coordinator_model, server_state.coordinator.model);
                assert_eq!(coordinator_model, "opus");
            }
            other => panic!("expected EnginePoolConfig, got {other:?}"),
        }
    }

    #[test]
    fn coordinator_token_check_accepts_current_and_failed_intended_retry() {
        let current = boss_work_db::CoordinatorTmuxRecord::builder()
            .session_name("boss-coordinator")
            .spawn_token("new")
            .spawn_state("created")
            .model("opus")
            .build();
        assert!(coordinator_record_matches_expected_token(Some(&current), "new", false));
        assert!(!coordinator_record_matches_expected_token(Some(&current), "old", false));

        let intended_retry = boss_work_db::CoordinatorTmuxRecord::builder()
            .session_name("boss-coordinator")
            .spawn_token("pending")
            .spawn_state("intended")
            .model("gpt-6.3-astra")
            .previous_spawn_token("old")
            .build();
        assert!(coordinator_record_matches_expected_token(
            Some(&intended_retry),
            "old",
            true
        ));
        assert!(!coordinator_record_matches_expected_token(
            Some(&intended_retry),
            "old",
            false
        ));
    }

    fn dispatch_ctx(server_state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
        Dispatch::builder()
            .server_state(server_state.clone())
            .work_db(server_state.work_db.clone())
            .sink(sink.clone())
            .session_id("s1")
            .request_id("req-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    }
}
