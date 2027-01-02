//! Startup and supervisor attention publication.

use super::*;
use crate::app::tmux_state::PreflightTmuxError;

/// Spawn the background coordinator supervisor task that watches the singleton
/// coordinator session, adopts a surviving chat session after an engine
/// restart, recreates a dead or failed session with backoff/churn accounting,
/// and keeps the registered app attached.
pub(super) fn spawn_coordinator_supervisor(coordinator_supervisor_state: Arc<ServerState>) {
    use boss_engine_callback_loops as callbacks;
    let restart_failures = Arc::new(tokio::sync::Mutex::new(
        boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::new(),
    ));
    callbacks::spawn_custom(
        callbacks::TaskScope,
        callbacks::RegistrationSpec::new(
            "coordinator_supervisor",
            callbacks::CallbackKind::Sweep,
            callbacks::Schedule::Adaptive {
                initial_delay: Duration::from_millis(500),
                cadence_poll_interval: Duration::from_secs(60),
            },
        ),
        (),
        move |()| {
            let coordinator_supervisor_state = coordinator_supervisor_state.clone();
            let restart_failures = restart_failures.clone();
            async move {
                let mut restart_failures = restart_failures.lock().await;
                let delay;
                let tmux = match coordinator_supervisor_state.preflight_tmux() {
                    Ok(tmux) => tmux,
                    Err(PreflightTmuxError::Unavailable { .. }) => {
                        return Some(boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::BACKOFF_CAP);
                    }
                    Err(error) => {
                        tracing::error!(%error, "coordinator tmux supervisor stopped");
                        return None;
                    }
                };
                let legacy_tmux = boss_tmux::Tmux::for_legacy_label_server(tmux.program().to_path_buf()).ok();
                let desired_backend = coordinator_supervisor_state.coordinator_desired_backend();
                let existing_is_chat = coordinator_supervisor_state
                    .work_db
                    .coordinator_tmux_record()
                    .ok()
                    .flatten()
                    .is_some_and(|rec| rec.backend == boss_protocol::CoordinatorBackend::Chat);
                let (restart, active_tmux) = {
                    let _guard = coordinator_supervisor_state.coordinator.tmux_lock.lock().await;
                    let chat_ctx = coordinator_supervisor_state.coordinator_chat_launch_context(&_guard);
                    let working_directory = match coordinator_supervisor_state.coordinator_session_directory() {
                        Ok(path) => Some(path),
                        Err(error) => {
                            tracing::warn!(
                                error = %format!("{error:#}"),
                                "coordinator tmux supervisor: session directory not ready"
                            );
                            None
                        }
                    };
                    let active_tmux =
                        boss_engine_runtime::coordinator_tmux::resolve_active_handle(&tmux, legacy_tmux.as_ref())
                            .await
                            .clone();
                    let launch_experiments = crate::app::sessions::coordinator_launch_experiments(
                        &coordinator_supervisor_state.feature_flags,
                    );
                    let desired_model = coordinator_supervisor_state.effective_coordinator_model();
                    let desired_effort = coordinator_supervisor_state.effective_coordinator_effort();
                    let restart = match working_directory {
                        Some(working_directory) => Some(
                            boss_engine_runtime::coordinator_tmux::restart_if_dead_with_chat(
                                &boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
                                    .work_db(coordinator_supervisor_state.work_db.as_ref())
                                    .tmux(&active_tmux)
                                    .create_tmux(&tmux)
                                    .model(&desired_model)
                                    .effort(&desired_effort)
                                    .working_directory(&working_directory)
                                    .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
                                    .design_docs(&coordinator_supervisor_state.design_docs)
                                    .maybe_engine_socket_path(coordinator_supervisor_state.coordinator_engine_socket())
                                    .maybe_app_pid(coordinator_supervisor_state.current_app_pid())
                                    .experiment_arms(launch_experiments.experiment_arms.as_str())
                                    .maybe_auto_compact_window(launch_experiments.auto_compact_window)
                                    .backend(desired_backend)
                                    .chat(&chat_ctx)
                                    .engine_prompt_render(
                                        coordinator_supervisor_state
                                            .feature_flags
                                            .is_enabled(boss_feature_flags::ENGINE_COORDINATOR_PROMPT_RENDER_FLAG),
                                    )
                                    .direct_developer_mode(
                                        coordinator_supervisor_state
                                            .settings
                                            .is_enabled("coordinator.direct_developer_mode"),
                                    )
                                    .threads_enabled(
                                        coordinator_supervisor_state
                                            .feature_flags
                                            .is_enabled(boss_feature_flags::COORDINATOR_THREADS_FLAG),
                                    )
                                    .structured_handoff_enabled(
                                        coordinator_supervisor_state
                                            .feature_flags
                                            .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG),
                                    )
                                    .worker_shell_single_registration(
                                        coordinator_supervisor_state.feature_flags.is_enabled(
                                            boss_engine_driver::flags::WORKER_SHELL_SINGLE_REGISTRATION.name,
                                        ),
                                    )
                                    .build(),
                                restart_failures.restart_churn(),
                            )
                            .await,
                        ),
                        None => None,
                    };
                    use boss_engine_runtime::coordinator_tmux::CoordinatorSupervisorOutcome;
                    match &restart {
                        Some(Ok(CoordinatorSupervisorOutcome::Recreated(outcome))) => {
                            match outcome.chat_service.clone() {
                                Some(service) => {
                                    coordinator_supervisor_state
                                        .install_coordinator_chat_service(service, &_guard)
                                        .await
                                }
                                None => coordinator_supervisor_state.clear_coordinator_chat_service().await,
                            }
                        }
                        Some(Ok(CoordinatorSupervisorOutcome::AdoptedChat { chat_service, .. })) => {
                            coordinator_supervisor_state
                                .install_coordinator_chat_service(chat_service.clone(), &_guard)
                                .await;
                        }
                        Some(Err(error))
                            if desired_backend == boss_protocol::CoordinatorBackend::Chat || existing_is_chat =>
                        {
                            coordinator_supervisor_state
                                .record_coordinator_chat_failure(
                                    format!("{error:#}"),
                                    boss_engine_runtime::coordinator_tmux::chat_backend::failure_auth_state(error),
                                )
                                .await;
                        }
                        _ => {}
                    }
                    (restart, active_tmux)
                };
                // Secondary pane PIDs are independent of `main`'s health: refresh them
                // on every pass so surviving device instances keep Coordinator trust
                // while `main` is adopted, recreated, or failing.
                coordinator_supervisor_state
                    .refresh_secondary_coordinator_pids(&tmux)
                    .await;
                match restart {
                    None => {
                        delay = note_coordinator_restart_failure(&mut restart_failures, &coordinator_supervisor_state)
                            .await;
                    }
                    Some(Ok(boss_engine_runtime::coordinator_tmux::CoordinatorSupervisorOutcome::Recreated(
                        outcome,
                    ))) => {
                        let churn = restart_failures.record_restart();
                        if churn.notify {
                            raise_coordinator_restart_churn_attention(&coordinator_supervisor_state).await;
                        }
                        tracing::warn!(
                            restart_churn = restart_failures.restart_churn(),
                            delay_secs = churn.delay.as_secs(),
                            backend = outcome.record.backend.as_str(),
                            "coordinator tmux supervisor: recreated a dead coordinator session"
                        );
                        crate::app::sessions::request_coordinator_attachment(
                            coordinator_supervisor_state.clone(),
                            &tmux,
                            outcome.record,
                        )
                        .await;
                        delay = churn.delay;
                    }
                    Some(Ok(boss_engine_runtime::coordinator_tmux::CoordinatorSupervisorOutcome::AdoptedChat {
                        record,
                        chat_service: _,
                    })) => {
                        restart_failures.record_success();
                        clear_coordinator_restart_health_notices(&coordinator_supervisor_state).await;
                        delay = Duration::from_secs(10);
                        crate::app::sessions::refresh_coordinator_pid(
                            &coordinator_supervisor_state,
                            &active_tmux,
                            &record,
                        )
                        .await;
                        coordinator_supervisor_state.spawn_coordinator_usage_refresh();
                        let app_registered = coordinator_supervisor_state.app_session.lock().await.is_some();
                        if app_registered {
                            let attached = coordinator_supervisor_state
                                .coordinator
                                .attached_spawn_token
                                .lock()
                                .expect("coordinator attached token mutex poisoned")
                                .clone();
                            if attached.as_deref() != Some(record.spawn_token.as_str()) {
                                crate::app::sessions::request_coordinator_attachment(
                                    coordinator_supervisor_state.clone(),
                                    &active_tmux,
                                    record,
                                )
                                .await;
                            }
                        }
                    }
                    Some(Ok(boss_engine_runtime::coordinator_tmux::CoordinatorSupervisorOutcome::Healthy)) => {
                        restart_failures.record_success();
                        clear_coordinator_restart_health_notices(&coordinator_supervisor_state).await;
                        delay = Duration::from_secs(10);
                        let app_registered = coordinator_supervisor_state.app_session.lock().await.is_some();
                        let record = coordinator_supervisor_state
                            .work_db
                            .coordinator_tmux_record()
                            .ok()
                            .flatten();
                        if let Some(record) = record.as_ref() {
                            crate::app::sessions::refresh_coordinator_pid(
                                &coordinator_supervisor_state,
                                &active_tmux,
                                record,
                            )
                            .await;
                        } else {
                            coordinator_supervisor_state.clear_boss_pid();
                        }
                        // Capture runs in the background so a slow transcript read
                        // never delays attach and liveness handling.
                        coordinator_supervisor_state.spawn_coordinator_usage_refresh();
                        if let Some(record) = record.as_ref() {
                            crate::app::sessions::maybe_rotate_coordinator_for_context_size(
                                coordinator_supervisor_state.clone(),
                                tmux.clone(),
                                record,
                            );
                        }
                        if let (true, Some(record)) = (app_registered, record) {
                            let attached = coordinator_supervisor_state
                                .coordinator
                                .attached_spawn_token
                                .lock()
                                .expect("coordinator attached token mutex poisoned")
                                .clone();
                            if attached.as_deref() != Some(record.spawn_token.as_str()) {
                                crate::app::sessions::request_coordinator_attachment(
                                    coordinator_supervisor_state.clone(),
                                    &active_tmux,
                                    record,
                                )
                                .await;
                            } else {
                                let pending = crate::app::sessions::refresh_coordinator_update_available(
                                    coordinator_supervisor_state.clone(),
                                    &active_tmux,
                                    record.clone(),
                                )
                                .await;
                                crate::app::coordinator_auto_upgrade::maybe_trigger_idle_auto_upgrade(
                                    &coordinator_supervisor_state,
                                    &tmux,
                                    &record,
                                    &pending,
                                )
                                .await;
                            }
                        }
                    }
                    Some(Err(error)) => {
                        let reason = format!("{error:#}");
                        tracing::warn!(error = %reason, "coordinator tmux supervisor pass failed");
                        delay = note_coordinator_restart_failure(&mut restart_failures, &coordinator_supervisor_state)
                            .await;
                    }
                }
                Some(delay)
            }
        },
        move |callback| async move {
            let mut delay = Duration::from_millis(500);
            loop {
                tokio::time::sleep(delay).await;
                let Some(next) = callback.invoke(()).await else {
                    return;
                };
                delay = next;
            }
        },
    );
}

/// Record a failed coordinator-supervisor pass: increment the consecutive
/// failure counter, raise the ceiling attention the first time it trips,
/// and return the delay until the next attempt.
pub(super) async fn note_coordinator_restart_failure(
    restart_failures: &mut boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures,
    server_state: &Arc<ServerState>,
) -> Duration {
    let decision = restart_failures.record_failure();
    if decision.notify {
        raise_coordinator_restart_ceiling_attention(server_state).await;
    }
    if restart_failures.consecutive_failures()
        >= boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::LIMIT
    {
        tracing::error!(
            restart_failures = restart_failures.consecutive_failures(),
            "coordinator restart limit reached; still retrying every 60s"
        );
    }
    decision.delay
}

/// Surface an engine-health condition as at most one product-level operational
/// alert (`work_attention_items`, `work_item_id = product.id`) per active
/// product. Never creates per-project `question` attention groups and never
/// attaches to projects (active, finished, or archived).
///
/// Paired with [`clear_engine_health_notice`] so the notice expires as soon as
/// a later healthy state is observed.
pub(super) async fn raise_product_engine_health_notice(
    server_state: &Arc<ServerState>,
    kind: &str,
    title: &str,
    body_markdown: String,
    log_context: &str,
) {
    let products = match server_state.work_db.list_products() {
        Ok(products) => products,
        Err(err) => {
            tracing::warn!(?err, "{log_context}: failed to list products for health notice");
            return;
        }
    };
    for product in products.into_iter().filter(|product| product.status == "active") {
        match server_state
            .work_db
            .upsert_work_item_attention(&product.id, kind, title, &body_markdown)
        {
            Ok(id) => {
                if let Ok(item) = server_state.work_db.get_attention_item(&id) {
                    server_state
                        .publisher
                        .publish_frontend_event_on_product(
                            &product.id,
                            boss_protocol::FrontendEvent::AttentionItemCreated { item },
                        )
                        .await;
                }
            }
            Err(err) => {
                tracing::warn!(
                    product_id = %product.id,
                    kind,
                    ?err,
                    "{log_context}: failed to upsert product-level health notice"
                );
            }
        }
    }
}

/// Expire (resolve) all open product-level engine-health notices of `kind`
/// once a later healthy state is observed, publishing live updates for each
/// resolved item.
pub(super) async fn clear_engine_health_notice(server_state: &Arc<ServerState>, kind: &str, log_context: &str) {
    match server_state.work_db.resolve_open_work_item_attention_kind(kind) {
        Ok(resolved) => {
            for item in resolved {
                if let Some(product_id) = item.work_item_id.as_deref() {
                    server_state
                        .publisher
                        .publish_frontend_event_on_product(
                            product_id,
                            boss_protocol::FrontendEvent::AttentionItemUpdated { item: item.clone() },
                        )
                        .await;
                }
            }
        }
        Err(err) => {
            tracing::warn!(kind, ?err, "{log_context}: failed to clear health notices");
        }
    }
}

/// Clear both coordinator-restart engine-health notices once the coordinator
/// supervisor observes a healthy or adopted coordinator pass.
pub(in crate::app) async fn clear_coordinator_restart_health_notices(server_state: &Arc<ServerState>) {
    clear_engine_health_notice(
        server_state,
        boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_COORDINATOR_RESTART_ATTENTION_KIND,
        "coordinator restart ceiling",
    )
    .await;
    clear_engine_health_notice(
        server_state,
        boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_COORDINATOR_RESTART_CHURN_ATTENTION_KIND,
        "coordinator restart churn",
    )
    .await;
}

/// Clear the tmux-preflight engine-health notice once tmux probes healthy.
pub(in crate::app) async fn clear_tmux_preflight_health_notices(server_state: &Arc<ServerState>) {
    clear_engine_health_notice(
        server_state,
        boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_TMUX_ATTENTION_KIND,
        "tmux preflight",
    )
    .await;
}

/// Surface a latched coordinator restart ceiling as one product-level
/// engine-health notice per active product. The supervisor keeps retrying at
/// the flat `BACKOFF_CAP` cadence after the ceiling and clears the notice when
/// a later pass observes a healthy coordinator.
pub(in crate::app) async fn raise_coordinator_restart_ceiling_attention(server_state: &Arc<ServerState>) {
    let detail = server_state
        .coordinator_chat_failure_reason()
        .map(|reason| format!(" Latest chat backend error: {reason}"))
        .unwrap_or_default();
    raise_product_engine_health_notice(
        server_state,
        boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_COORDINATOR_RESTART_ATTENTION_KIND,
        "Coordinator recovery hit repeated restart failures",
        format!(
            "Coordinator recovery has hit repeated restart failures. \
             The engine keeps retrying every 60s; check the coordinator model, \
             auth, and (when `coordinator_native_chat` is enabled) ACP adapter \
             if the session keeps failing to come back.{detail}"
        ),
        "coordinator restart ceiling",
    )
    .await;
}

/// Surface a coordinator that is successfully recreated over and over — the
/// tmux session comes back up each pass, but the `claude` child or ACP chat
/// session inside it keeps dying immediately (bad model, expired auth,
/// `claude` or adapter missing), so the supervisor churns kill-and-recreate
/// cycles with no restart-failure counted. Distinct kind/notice from
/// [`raise_coordinator_restart_ceiling_attention`] so the two conditions
/// read as different incidents; clears automatically when a later pass is
/// healthy.
pub(in crate::app) async fn raise_coordinator_restart_churn_attention(server_state: &Arc<ServerState>) {
    raise_product_engine_health_notice(
        server_state,
        boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_COORDINATOR_RESTART_CHURN_ATTENTION_KIND,
        "Coordinator keeps dying and being recreated",
        "The coordinator keeps dying and being recreated: the tmux session comes back \
         each pass but the Claude process or chat session inside it exits immediately. \
         Check the coordinator model, auth, and backend configuration."
            .to_owned(),
        "coordinator restart churn",
    )
    .await;
}

/// Surface a failed required-runtime check as one product-level operational
/// notice per active product; expires automatically once tmux probes healthy.
pub(in crate::app) async fn raise_tmux_preflight_attention(server_state: &Arc<ServerState>, reason: &str) {
    raise_product_engine_health_notice(
        server_state,
        boss_engine_storage_values::attention_kinds::ENGINE_HEALTH_TMUX_ATTENTION_KIND,
        "Local dispatch is blocked: tmux is unavailable",
        format!("Local dispatch is blocked because tmux is unavailable: {reason}"),
        "tmux preflight",
    )
    .await;
}

/// Surface each Planner run interrupted by the previous engine as an
/// actionable follow-up. Design-triggered runs reuse Populator's stable group
/// key so the restart outcome appears with the other outcomes for that design.
pub(super) async fn raise_recovered_planner_run_attentions(
    server_state: &Arc<ServerState>,
    recovered: &[boss_protocol::PlannerRun],
) {
    for run in recovered {
        let title = "Planner run interrupted by engine restart";
        let body = format!(
            "Planner run {} for project {} was interrupted by an engine restart. Investigate and re-run the populate.",
            run.id, run.project_id
        );
        let input = match &run.design_task_id {
            Some(design_task_id) => boss_protocol::CreateAttentionInput::builder()
                .kind("followup")
                .group_key(format!(
                    "{}|{design_task_id}",
                    boss_engine_runtime::populator::ATTENTION_GROUP_KEY_PREFIX
                ))
                .association_task_id(design_task_id)
                .source_kind("manual")
                .source_task_id(design_task_id)
                .proposed_name(title)
                .proposed_description(body)
                .build(),
            None => boss_protocol::CreateAttentionInput::builder()
                .kind("followup")
                .group_key(format!("followup|planner_restart|{}", run.id))
                .association_project_id(run.project_id.clone())
                .source_kind("manual")
                .proposed_name(title)
                .proposed_description(body)
                .build(),
        };
        match server_state.work_db.create_attention(input) {
            Ok((attention, group)) => {
                server_state
                    .publisher
                    .publish_frontend_event_on_product(
                        &run.product_id,
                        boss_protocol::FrontendEvent::AttentionCreated { attention, group },
                    )
                    .await;
            }
            Err(err) => tracing::warn!(
                project_id = %run.project_id,
                run_id = %run.id,
                ?err,
                "failed to raise attention for planner run recovered at startup",
            ),
        }
    }
}

/// Spawn the GitHub OAuth auth-state forwarder.
///
/// At boot it restores any keychain-persisted token (so the status surface
/// reflects a prior connection across engine restarts), then hands the
/// controller's state channel to [`AuthForwarderState`], which:
/// - pushes the display-safe [`GitHubAuthStateDto`] on the `github.auth` topic
///   whenever it differs from the last one pushed, so subscribed frontends
///   re-render, and
/// - runs the org/SSO probe ([`probe_and_record_org_state`]) once per
///   authorization that lands as `Authorized { org_state: Unknown }`.
///
/// A probe that resolves to `Unknown` (no GitHub-tracked product, transient
/// failure) is not retried by this loop: re-probing is the job of the
/// on-demand recheck (`GitHubAuthStatus`, and a product's tracker config
/// changing), both via [`github_auth::spawn_org_recheck`]. A newly connected
/// session reads the current state with its connect-time `GitHubAuthStatus`.
pub(super) fn spawn_github_auth_forwarder(server_state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    use boss_engine_callback_loops as callbacks;
    let controller = server_state.github_auth.clone();
    let forwarder = Arc::new(tokio::sync::Mutex::new(AuthForwarderState::default()));
    let fixture_state = boss_engine_runtime::external_tracker::github_oauth::GitHubAuthState::Disconnected;
    callbacks::spawn_custom(
        callbacks::TaskScope,
        callbacks::RegistrationSpec::new(
            "github_auth_forwarder",
            callbacks::CallbackKind::EventSubscriber,
            callbacks::Schedule::EventDriven {
                initial_delay: Duration::ZERO,
            },
        ),
        fixture_state,
        move |auth_state| {
            let forwarder = forwarder.clone();
            let probe_state = server_state.clone();
            let broadcast_state = server_state.clone();
            async move {
                forwarder
                    .lock()
                    .await
                    .observe(
                        auth_state,
                        |token| {
                            let state = probe_state.clone();
                            async move { github_auth::spawn_org_recheck(state, token) }
                        },
                        |dto| {
                            let state = broadcast_state.clone();
                            async move { state.broadcast_github_auth_state(dto).await }
                        },
                    )
                    .await;
            }
        },
        move |callback| {
            let controller = controller.clone();
            async move {
                controller.restore_from_store();
                let rx = controller.subscribe();
                boss_engine_runtime::external_tracker::auth_forwarder::run_auth_forwarder(rx, |state| {
                    let callback = callback.clone();
                    async move {
                        callback.invoke(state).await;
                    }
                })
                .await;
            }
        },
    )
}

/// Keep fixture engines from outliving their parent process.
pub(super) fn spawn_parent_watchdog(ppid: libc::pid_t, trigger: Arc<Notify>) -> tokio::task::JoinHandle<()> {
    use boss_engine_callback_loops as callbacks;
    callbacks::spawn_custom(
        callbacks::TaskScope,
        callbacks::RegistrationSpec::new(
            "fixture_parent_watchdog",
            callbacks::CallbackKind::Sweep,
            callbacks::Schedule::Fixed {
                interval: Duration::from_secs(1),
                initial_delay: Duration::from_secs(1),
            },
        ),
        (),
        move |()| {
            let trigger = trigger.clone();
            async move {
                if process_is_alive(ppid) {
                    return true;
                }
                tracing::warn!(
                    parent_pid = ppid,
                    "parent process exited — test-fixture engine orphaned; exiting cleanly"
                );
                trigger.notify_one();
                false
            }
        },
        |callback| async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !callback.invoke(()).await {
                    break;
                }
            }
        },
    )
}
