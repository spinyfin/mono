//! Startup and supervisor attention publication.

use super::*;

/// Spawn the background coordinator supervisor task that watches the singleton
/// coordinator session, adopts a surviving chat session after an engine
/// restart, recreates a dead or failed session with backoff/churn accounting,
/// and keeps the registered app attached.
pub(super) fn spawn_coordinator_supervisor(coordinator_supervisor_state: Arc<ServerState>) {
    boss_task_scope::spawn(async move {
        let mut restart_failures = boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::new();
        // Short first delay so a registration-time attach miss is retried
        // promptly; later passes set delay from the pass outcome.
        let mut delay = Duration::from_millis(500);
        loop {
            tokio::time::sleep(delay).await;
            let program = match coordinator_supervisor_state.tmux_preflight.read() {
                Ok(guard) => match &*guard {
                    boss_engine_runtime::tmux_preflight::TmuxPreflight::Ready { program, .. }
                    | boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown { program } => program.clone(),
                    boss_engine_runtime::tmux_preflight::TmuxPreflight::Unavailable { .. } => {
                        delay = boss_engine_runtime::coordinator_tmux::CoordinatorRestartFailures::BACKOFF_CAP;
                        continue;
                    }
                },
                Err(_) => {
                    tracing::error!("coordinator tmux supervisor stopped: preflight lock poisoned");
                    return;
                }
            };
            let Ok(tmux) = coordinator_supervisor_state.tmux_from_program(program) else {
                tracing::error!("coordinator tmux supervisor stopped: preflight supplied an invalid path");
                return;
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
                let _guard = coordinator_supervisor_state.coordinator_tmux_lock.lock().await;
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
                let launch_experiments =
                    crate::app::sessions::coordinator_launch_experiments(&coordinator_supervisor_state.feature_flags);
                let restart = match working_directory {
                    Some(working_directory) => Some(
                        boss_engine_runtime::coordinator_tmux::restart_if_dead_with_chat(
                            &boss_engine_runtime::coordinator_tmux::CoordinatorSpawn::builder()
                                .work_db(coordinator_supervisor_state.work_db.as_ref())
                                .tmux(&active_tmux)
                                .create_tmux(&tmux)
                                .model(&coordinator_supervisor_state.coordinator_model)
                                .working_directory(&working_directory)
                                .version_probe(&boss_engine_runtime::coordinator_tmux::RealClaudeVersionProbe)
                                .design_docs(&coordinator_supervisor_state.design_docs)
                                .maybe_engine_socket_path(coordinator_supervisor_state.coordinator_engine_socket())
                                .experiment_arms(launch_experiments.experiment_arms.as_str())
                                .maybe_auto_compact_window(launch_experiments.auto_compact_window)
                                .backend(desired_backend)
                                .chat(&chat_ctx)
                                .build(),
                            restart_failures.restart_churn(),
                        )
                        .await,
                    ),
                    None => None,
                };
                use boss_engine_runtime::coordinator_tmux::CoordinatorSupervisorOutcome;
                match &restart {
                    Some(Ok(CoordinatorSupervisorOutcome::Recreated(outcome))) => match outcome.chat_service.clone() {
                        Some(service) => {
                            coordinator_supervisor_state
                                .install_coordinator_chat_service(service, &_guard)
                                .await
                        }
                        None => coordinator_supervisor_state.clear_coordinator_chat_service().await,
                    },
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
            match restart {
                None => {
                    delay =
                        note_coordinator_restart_failure(&mut restart_failures, &coordinator_supervisor_state).await;
                }
                Some(Ok(boss_engine_runtime::coordinator_tmux::CoordinatorSupervisorOutcome::Recreated(outcome))) => {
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
                    delay = Duration::from_secs(10);
                    crate::app::sessions::refresh_coordinator_pid(&coordinator_supervisor_state, &active_tmux, &record)
                        .await;
                    coordinator_supervisor_state.spawn_coordinator_usage_refresh();
                    let app_registered = coordinator_supervisor_state.app_session.lock().await.is_some();
                    if app_registered {
                        let attached = coordinator_supervisor_state
                            .coordinator_attached_spawn_token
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
                            .coordinator_attached_spawn_token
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
                            crate::app::sessions::refresh_coordinator_update_available(
                                coordinator_supervisor_state.clone(),
                                &active_tmux,
                                record,
                            )
                            .await;
                        }
                    }
                }
                Some(Err(error)) => {
                    let reason = format!("{error:#}");
                    tracing::warn!(error = %reason, "coordinator tmux supervisor pass failed");
                    delay =
                        note_coordinator_restart_failure(&mut restart_failures, &coordinator_supervisor_state).await;
                }
            }
        }
    });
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

/// Shared fan-out for the engine-health attentions below: list active
/// products/projects, reconcile one attention per project with the given
/// distinguishing strings, and publish each created attention. `log_context`
/// prefixes the tracing labels so failures in each caller's log lines stay
/// distinguishable.
pub(super) async fn raise_project_scoped_engine_health_attention(
    server_state: &Arc<ServerState>,
    group_key_prefix: &str,
    source_doc_path: &str,
    prompt_text: String,
    log_context: &str,
) {
    let products = match server_state.work_db.list_products() {
        Ok(products) => products,
        Err(err) => {
            tracing::warn!(?err, "{log_context}: failed to list products for attention");
            return;
        }
    };
    for product in products.into_iter().filter(|product| product.status == "active") {
        let projects = match server_state.work_db.list_projects(&product.id, None) {
            Ok(projects) => projects,
            Err(err) => {
                tracing::warn!(
                    product_id = %product.id,
                    ?err,
                    "{log_context}: failed to list projects for attention"
                );
                continue;
            }
        };
        for project in projects {
            let input = boss_protocol::CreateAttentionInput::builder()
                .kind("question")
                .group_key(format!("{group_key_prefix}|{}", project.id))
                .association_project_id(project.id.clone())
                .source_kind("manual")
                .source_doc_path(source_doc_path)
                .question_type("prompt")
                .prompt_text(prompt_text.clone())
                .build();
            match server_state.work_db.reconcile_attentions(vec![input]) {
                Ok(Some((group, attentions))) => {
                    for attention in attentions {
                        server_state
                            .publisher
                            .publish_frontend_event_on_product(
                                &group.product_id,
                                boss_protocol::FrontendEvent::AttentionCreated {
                                    attention,
                                    group: group.clone(),
                                },
                            )
                            .await;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        project_id = %project.id,
                        ?err,
                        "{log_context}: failed to create attention"
                    )
                }
            }
        }
    }
}

/// Surface a latched coordinator restart ceiling in each active project's
/// attention feed. The supervisor keeps retrying at the flat `BACKOFF_CAP`
/// cadence after the ceiling; this publishes the condition in each project's
/// attention feed as well as tracing.
pub(super) async fn raise_coordinator_restart_ceiling_attention(server_state: &Arc<ServerState>) {
    let detail = server_state
        .coordinator_chat_failure_reason()
        .map(|reason| format!(" Latest chat backend error: {reason}"))
        .unwrap_or_default();
    raise_project_scoped_engine_health_attention(
        server_state,
        "engine_health_coordinator_restart",
        "engine-health/coordinator-restart",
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
/// cycles with no restart-failure counted. Distinct `group_key`/prompt from
/// [`raise_coordinator_restart_ceiling_attention`] so the two conditions
/// read as different incidents in the attention feed.
pub(super) async fn raise_coordinator_restart_churn_attention(server_state: &Arc<ServerState>) {
    raise_project_scoped_engine_health_attention(
        server_state,
        "engine_health_coordinator_restart_churn",
        "engine-health/coordinator-restart-churn",
        "The coordinator keeps dying and being recreated: the tmux session comes back \
         each pass but the Claude process or chat session inside it exits immediately. \
         Check the coordinator model, auth, and backend configuration."
            .to_owned(),
        "coordinator restart churn",
    )
    .await;
}

/// Surface a failed required-runtime check in each active project's attention
/// feed. Attentions require a work-item association, so project-scoped items
/// are the durable global-notification representation available to the app.
pub(super) async fn raise_tmux_preflight_attention(server_state: &Arc<ServerState>, reason: &str) {
    raise_project_scoped_engine_health_attention(
        server_state,
        "engine_health_tmux",
        "engine-health/tmux",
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
