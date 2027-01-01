//! Gatekeeper requests bind to an engine-selected turn, not a claimed actor.
use super::*;
use boss_protocol::GatekeeperRefusal;
use boss_work_db::gatekeeper_guard::GatekeeperError;

impl ServerState {
    /// Internal dispatcher API. A socket caller cannot begin or select a turn.
    pub fn bind_gatekeeper_event(&self, binding: Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>) {
        *self
            .background
            .bg_coordinator_event
            .lock()
            .expect("background event mutex poisoned") = binding;
    }

    /// Clears the binding only if it still belongs to `event_id`; returns whether it did.
    pub fn unbind_gatekeeper_event(&self, event_id: &str) -> bool {
        let mut active = self
            .background
            .bg_coordinator_event
            .lock()
            .expect("background event mutex poisoned");
        let matches = active.as_ref().is_some_and(|binding| binding.event_id == event_id);
        if matches {
            *active = None;
        }
        matches
    }
}

pub(super) fn is_event_mutation(request: &FrontendRequest) -> bool {
    matches!(
        request,
        FrontendRequest::ResolveGatekeeperEvent { .. }
            | FrontendRequest::GatekeeperBossBug { .. }
            | FrontendRequest::TriageFollowupProposal { .. }
            | FrontendRequest::RepairMisfiledItem { .. }
            | FrontendRequest::WriteGatekeeperNotes { .. }
            | FrontendRequest::UpdateWorkItem { .. }
            | FrontendRequest::CreateChore { .. }
            | FrontendRequest::CreateTask { .. }
            | FrontendRequest::CreateRevision { .. }
            | FrontendRequest::AddDependency { .. }
            | FrontendRequest::AddGatekeeperHumanGate { .. }
            | FrontendRequest::RemoveDependency { .. }
            | FrontendRequest::RequestExecution { .. }
            | FrontendRequest::CancelExecution { .. }
            | FrontendRequest::StopRun { .. }
            | FrontendRequest::ProbeRun { .. }
            | FrontendRequest::RetryCiJob { .. }
    )
}

fn rejection(event_id: Option<String>, reason: GatekeeperRefusal, message: &str) -> FrontendEvent {
    FrontendEvent::GatekeeperRejected {
        event_id,
        reason,
        message: message.to_owned(),
    }
}

fn authenticated_peer(ctx: &Dispatch) -> Option<PeerClass> {
    let peer = ctx.server_state.classify_peer(ctx.peer_pid);
    if peer.is_agent() || ctx.peer_pid.is_none() {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            rejection(
                None,
                GatekeeperRefusal::HumanOnly,
                "Gatekeeper access requires an authenticated coordinator or human.",
            ),
        );
        return None;
    }
    Some(peer)
}

fn event_binding(
    ctx: &Dispatch,
    requested_event: Option<&str>,
    resolving: bool,
) -> Option<boss_work_db::gatekeeper_guard::GatekeeperBinding> {
    let peer = authenticated_peer(ctx)?;
    if peer != PeerClass::BackgroundCoordinator {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            rejection(
                None,
                GatekeeperRefusal::HumanOnly,
                "Only the engine's background coordinator may resolve events, read their pull requests or write background notes.",
            ),
        );
        return None;
    }
    // A retired turn no longer has a binding. Preserve its terminal diagnostic
    // instead of suggesting that retrying another resolution could succeed.
    if resolving
        && let Some(event_id) = requested_event
        && let Ok(Some(event)) = ctx.work_db.get_gatekeeper_event(event_id)
        && event.disposition == Some(boss_protocol::GatekeeperDisposition::QuestionWithdrawn)
    {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            rejection(
                Some(event.id),
                GatekeeperRefusal::EventRequired,
                event
                    .decision_summary
                    .as_deref()
                    .unwrap_or("question withdrawn: unknown reason"),
            ),
        );
        return None;
    }
    let binding = ctx
        .server_state
        .background
        .bg_coordinator_event
        .lock()
        .expect("background event mutex poisoned")
        .clone();
    let Some(binding) = binding else {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            rejection(None, GatekeeperRefusal::EventRequired, "No evaluating turn is bound."),
        );
        return None;
    };
    if boss_work_db::fleet_episodes::is_fleet_event(&binding.event_id)
        && (!ctx
            .server_state
            .feature_flags
            .is_enabled(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG)
            || (ctx
                .work_db
                .get_fleet_episode(&binding.event_id)
                .ok()
                .flatten()
                .is_some_and(|episode| episode.condition.kind == boss_protocol::ConditionKind::CiStalled)
                && !ctx
                    .server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::CI_STALL_DETECTION_FLAG)))
    {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            rejection(
                Some(binding.event_id),
                GatekeeperRefusal::EventRequired,
                "Fleet episode review is disabled.",
            ),
        );
        return None;
    }
    if requested_event.is_some_and(|id| id != binding.event_id) {
        send_response(
            &ctx.sink,
            &ctx.request_id,
            rejection(
                Some(binding.event_id),
                GatekeeperRefusal::Scope,
                "The request names a different event from the engine's active turn.",
            ),
        );
        return None;
    }
    Some(binding)
}

pub(super) async fn handle_get_gatekeeper_digest(ctx: Dispatch, request: rpc::GetGatekeeperDigest) {
    if authenticated_peer(&ctx).is_none() {
        return;
    }
    match ctx.work_db.gatekeeper_digest_filtered(
        request.product_id.as_deref(),
        request.work_item_id.as_deref(),
        request.limit.unwrap_or(20),
    ) {
        Ok(digest) => send_response(&ctx.sink, &ctx.request_id, FrontendEvent::GatekeeperDigest { digest }),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, &error),
    }
}

pub(super) async fn handle_get_gatekeeper_event(ctx: Dispatch, request: rpc::GetGatekeeperEvent) {
    if authenticated_peer(&ctx).is_none() {
        return;
    }
    match ctx.work_db.gatekeeper_event_detail(&request.event_id) {
        Ok(detail) => send_response(&ctx.sink, &ctx.request_id, FrontendEvent::GatekeeperEvent { detail }),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, &error),
    }
}

pub(super) async fn handle_get_gatekeeper_pr_file(ctx: Dispatch, request: rpc::GetGatekeeperPrFile) {
    let Some(binding) = event_binding(&ctx, Some(&request.event_id), false) else {
        return;
    };
    boss_engine_utils::heap_future::on_heap(|| {
        gatekeeper_pr_files::handle_read(ctx, binding, request.path, request.page)
    })
    .await;
}

pub(super) async fn handle_add_gatekeeper_human_gate(ctx: Dispatch, request: rpc::AddGatekeeperHumanGate) {
    handle(ctx, request.into()).await;
}

pub(super) async fn handle_gatekeeper_boss_bug(ctx: Dispatch, request: rpc::GatekeeperBossBug) {
    handle(ctx, request.into()).await;
}

pub(super) async fn handle_repair_misfiled_item(ctx: Dispatch, request: rpc::RepairMisfiledItem) {
    handle(ctx, request.into()).await;
}

pub(super) async fn handle_resolve_gatekeeper_event(ctx: Dispatch, request: rpc::ResolveGatekeeperEvent) {
    handle(ctx, request.into()).await;
}

pub(super) async fn handle_triage_followup_proposal(ctx: Dispatch, request: rpc::TriageFollowupProposal) {
    handle(ctx, request.into()).await;
}

pub(super) async fn handle_write_gatekeeper_notes(ctx: Dispatch, request: rpc::WriteGatekeeperNotes) {
    handle(ctx, request.into()).await;
}

pub(super) async fn handle(ctx: Dispatch, request: FrontendRequest) {
    let requested_event = match &request {
        FrontendRequest::ResolveGatekeeperEvent { event_id, .. }
        | FrontendRequest::GatekeeperBossBug { event_id, .. }
        | FrontendRequest::TriageFollowupProposal { event_id, .. }
        | FrontendRequest::RepairMisfiledItem { event_id, .. }
        | FrontendRequest::AddGatekeeperHumanGate { event_id, .. } => Some(event_id.as_str()),
        FrontendRequest::WriteGatekeeperNotes { input } => Some(input.event_id.as_str()),
        _ => None,
    };
    let Some(binding) = event_binding(
        &ctx,
        requested_event,
        matches!(request, FrontendRequest::ResolveGatekeeperEvent { .. }),
    ) else {
        return;
    };
    let result = match request {
        FrontendRequest::UpdateWorkItem { id, patch } if patch.pr_url.is_some() => {
            bind_published_pr(&ctx, &binding, &id, *patch).await
        }
        request @ FrontendRequest::ProbeRun { .. } => {
            let FrontendRequest::ProbeRun { ref run_id, .. } = request else {
                unreachable!()
            };
            let result = ctx
                .work_db
                .record_gatekeeper_probe(&binding, run_id, serde_json::json!({"attempt": request}));
            match result {
                Ok(()) => {
                    boss_engine_utils::heap_future::on_heap(|| {
                        executions::handle_probe_run(ctx, request.try_into().expect("matching typed request"))
                    })
                    .await;
                    return;
                }
                Err(error) => Err(error),
            }
        }
        FrontendRequest::RemoveDependency { .. }
            if !ctx
                .server_state
                .feature_flags
                .is_enabled(boss_feature_flags::BG_COORDINATOR_DEPENDENCY_REMOVAL_FLAG) =>
        {
            send_response(
                &ctx.sink,
                &ctx.request_id,
                rejection(
                    Some(binding.event_id),
                    GatekeeperRefusal::HumanOnly,
                    "Background dependency removal is disabled (`bg_coordinator_dependency_removal` is off).",
                ),
            );
            return;
        }
        FrontendRequest::AddGatekeeperHumanGate { .. }
            if !ctx
                .server_state
                .feature_flags
                .is_enabled(boss_feature_flags::BG_COORDINATOR_HUMAN_GATES_FLAG) =>
        {
            send_response(
                &ctx.sink,
                &ctx.request_id,
                rejection(
                    Some(binding.event_id),
                    GatekeeperRefusal::HumanOnly,
                    "Background human gates are disabled (`bg_coordinator_human_gates` is off); forward the question to the owner instead.",
                ),
            );
            return;
        }
        FrontendRequest::RetryCiJob { pr, job, reason } => {
            boss_engine_utils::heap_future::on_heap(|| ci_jobs::handle_bg_retry_ci_job(ctx, binding, pr, job, reason))
                .await;
            return;
        }
        FrontendRequest::ResolveGatekeeperEvent {
            mut resolution,
            outcome,
            ..
        } => {
            let is_retry_workspace = matches!(resolution, boss_protocol::GatekeeperResolution::RetryWorkspace { .. });
            if is_retry_workspace
                && !ctx
                    .server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::BG_COORDINATOR_WORKSPACE_RETRY_FLAG)
            {
                send_response(
                    &ctx.sink,
                    &ctx.request_id,
                    rejection(
                        Some(binding.event_id),
                        GatekeeperRefusal::HumanOnly,
                        "Background workspace-retry resolution is disabled (`bg_coordinator_workspace_retry` is off).",
                    ),
                );
                return;
            }
            let retry_ci_spec = match &mut resolution {
                boss_protocol::GatekeeperResolution::RaiseCard { retry_ci_on_yes, .. }
                | boss_protocol::GatekeeperResolution::Forward { retry_ci_on_yes, .. } => retry_ci_on_yes.as_mut(),
                _ => None,
            };
            if let Some(spec) = retry_ci_spec {
                if !ctx
                    .server_state
                    .feature_flags
                    .is_enabled(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG)
                {
                    send_response(
                        &ctx.sink,
                        &ctx.request_id,
                        rejection(
                            Some(binding.event_id),
                            GatekeeperRefusal::HumanOnly,
                            "Owner-approved CI re-run cards are disabled (`owner_approved_ci_rerun` is off).",
                        ),
                    );
                    return;
                }
                if !spec.pr_url.trim().is_empty() {
                    match ci_jobs::resolve_pr_url(&ctx.work_db, &spec.pr_url) {
                        Ok(url) => spec.pr_url = url,
                        Err(err) => {
                            send_response(
                                &ctx.sink,
                                &ctx.request_id,
                                rejection(
                                    Some(binding.event_id),
                                    GatekeeperRefusal::InvalidResolution,
                                    &format!("{err:#}"),
                                ),
                            );
                            return;
                        }
                    }
                }
            }
            if let Err(err) = ci_jobs::verify_all_failed_checks_retried_if_applicable(&ctx, &binding, &resolution).await
            {
                Err(err)
            } else if let Err(err) =
                gatekeeper_pr_files::verify_design_doc_read_before_approval(&ctx, &binding, &resolution).await
            {
                Err(err)
            } else {
                let resolved = ctx
                    .work_db
                    .resolve_structured_gatekeeper_event_with_effects(&binding, &outcome, resolution);
                if let Ok(ref effects) = resolved {
                    deliver_project_plan_review_feedback(&ctx, &effects.detail);
                    if !effects.release_execution_ids.is_empty() {
                        handler_helpers::release_executions(&ctx.server_state, effects.release_execution_ids.clone());
                    }
                    if is_retry_workspace || effects.kick_scheduler {
                        ctx.server_state.execution_coordinator.kick();
                    }
                }
                resolved.map(|effects| FrontendEvent::GatekeeperEvent { detail: effects.detail })
            }
        }
        FrontendRequest::GatekeeperBossBug { action, .. } => ctx
            .work_db
            .gatekeeper_boss_bug(
                &binding,
                ctx.server_state
                    .settings
                    .is_enabled("coordinator.direct_developer_mode"),
                action,
            )
            .map(|detail| FrontendEvent::GatekeeperEvent { detail }),
        FrontendRequest::TriageFollowupProposal { member_id, action, .. } => {
            if !ctx
                .server_state
                .feature_flags
                .is_enabled(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG)
            {
                send_response(
                    &ctx.sink,
                    &ctx.request_id,
                    rejection(
                        Some(binding.event_id),
                        GatekeeperRefusal::HumanOnly,
                        "Background coordinator follow-up triage is disabled (`bg_coordinator_followup_triage` is off).",
                    ),
                );
                return;
            }
            match ctx.work_db.triage_followup_proposal(&binding, &member_id, action) {
                Ok(outcome) => {
                    let group_event = if outcome.group.state == "actioned" {
                        FrontendEvent::AttentionGroupActioned {
                            group: outcome.group.clone(),
                            members: outcome.members.clone(),
                        }
                    } else {
                        FrontendEvent::AttentionGroupUpdated {
                            group: outcome.group.clone(),
                            members: outcome.members.clone(),
                        }
                    };
                    ctx.server_state
                        .publisher
                        .publish_frontend_event_on_product(&outcome.group.product_id, group_event)
                        .await;
                    Ok(FrontendEvent::GatekeeperEvent { detail: outcome.detail })
                }
                Err(error) => Err(error),
            }
        }
        FrontendRequest::WriteGatekeeperNotes { input } => {
            let result = ctx
                .work_db
                .write_gatekeeper_notes(&binding, &input.spawn_token, &input.body, input.session)
                .map(|()| FrontendEvent::GatekeeperNotesWritten);
            match &result {
                Ok(_) => boss_engine_runtime::audit::record_event(
                    "bg_coordinator_notes_written",
                    &serde_json::json!({
                        "event_id": binding.event_id,
                        "bytes": input.body.len(),
                        "pid": ctx.peer_pid,
                    }),
                ),
                Err(error) => boss_engine_runtime::audit::record_event(
                    "bg_coordinator_notes_rejected",
                    &serde_json::json!({
                        "event_id": binding.event_id,
                        "bytes": input.body.len(),
                        "pid": ctx.peer_pid,
                        "reason": format!("{error:#}"),
                    }),
                ),
            }
            result
        }
        request => ctx
            .work_db
            .apply_gatekeeper_mutation(&binding, request, |id| {
                ctx.server_state.live_worker_states.is_run_live(id)
            })
            .map(|result| {
                handler_helpers::release_executions(&ctx.server_state, result.release_execution_ids);
                result.response
            }),
    };
    match result {
        Ok(response) => {
            if let Ok(detail) = ctx.work_db.gatekeeper_event_detail(&binding.event_id)
                && !boss_work_db::fleet_episodes::is_fleet_event(&binding.event_id)
            {
                let event = detail.event;
                let mut products = vec![event.product_id.clone()];
                for action in &detail.actions {
                    if let Ok(data) = serde_json::from_str::<serde_json::Value>(&action.detail_json)
                        && let Some(product) = data["product_id"].as_str()
                    {
                        products.push(product.to_owned());
                    }
                }
                products.sort();
                products.dedup();
                let mut touched = vec![event.work_item_id];
                touched.extend(detail.actions.into_iter().map(|action| action.target_id));
                touched.sort();
                touched.dedup();
                publish_work_invalidation(
                    &ctx.server_state,
                    &ctx.session_id,
                    &ctx.request_id,
                    products.iter().map(|id| work_product_topic(id)).collect(),
                    "gatekeeper_action",
                    Some(event.product_id),
                    touched,
                )
                .await;
            }
            send_response(&ctx.sink, &ctx.request_id, response);
        }
        Err(error) => {
            if let Some(error) = error.downcast_ref::<boss_protocol::DependencyCycleError>() {
                // The cycle check stays in force for background links; report
                // it in the same shape the human path does.
                send_response(
                    &ctx.sink,
                    &ctx.request_id,
                    FrontendEvent::DependencyCycleRejected { error: error.clone() },
                );
            } else if let Some(error) = error.downcast_ref::<GatekeeperError>() {
                let response = if error.reason == GatekeeperRefusal::SupersededByOperator {
                    FrontendEvent::GatekeeperSupersededByOperator {
                        event_id: binding.event_id,
                    }
                } else {
                    rejection(Some(binding.event_id), error.reason, &error.message)
                };
                send_response(&ctx.sink, &ctx.request_id, response);
            } else {
                send_work_error(&ctx.sink, &ctx.request_id, &error);
            }
        }
    }
}

/// Keep the generic patch allowlist closed. Only a PR-only patch may enter
/// this network-verified, transactionally audited recovery route.
async fn bind_published_pr(
    ctx: &Dispatch,
    binding: &boss_work_db::gatekeeper_guard::GatekeeperBinding,
    id: &str,
    patch: boss_protocol::WorkItemPatch,
) -> anyhow::Result<FrontendEvent> {
    use boss_work_db::gatekeeper_guard::GatekeeperError;
    let refuse = |message: &str| {
        anyhow::Error::new(GatekeeperError {
            reason: GatekeeperRefusal::Scope,
            message: message.to_owned(),
        })
    };
    if !ctx.server_state.feature_flags.is_enabled("bg_coordinator_pr_binding") {
        return Err(refuse(
            "Background PR binding is disabled (bg_coordinator_pr_binding is off).",
        ));
    }
    let only_pr = boss_protocol::WorkItemPatch {
        pr_url: patch.pr_url.clone(),
        ..Default::default()
    };
    if serde_json::to_value(&patch)? != serde_json::to_value(&only_pr)? {
        return Err(refuse("PR binding cannot be combined with other updates."));
    }
    let proof = ctx
        .work_db
        .verify_published_pr(
            id,
            patch.pr_url.as_deref().unwrap_or_default(),
            true,
            ctx.server_state.pr_state_checker.clone(),
        )
        .await
        .map_err(|error| refuse(&format!("PR binding refused: {error:#}")))?;
    // Recheck the kill switch after the network read.
    if !ctx.server_state.feature_flags.is_enabled("bg_coordinator_pr_binding") {
        return Err(refuse("Background PR binding was disabled during verification."));
    }
    ctx.work_db
        .bind_gatekeeper_pr(binding, &proof)
        .map(|item| FrontendEvent::WorkItemUpdated { item })
}

/// Re-run project population if a design task whose PR already merged (`done`)
/// just received editorial approval on its stored project plan and has not yet
/// been populated.
pub(super) fn maybe_enqueue_population_for_approved_design(work_db: &boss_work_db::WorkDb, design_task_id: &str) {
    let Ok(boss_protocol::WorkItem::Task(task)) = work_db.get_work_item(design_task_id) else {
        return;
    };
    if task.kind != boss_protocol::TaskKind::Design || task.status != boss_protocol::TaskStatus::Done {
        return;
    }
    let Some(project_id) = task.project_id else {
        return;
    };
    if matches!(work_db.live_planner_run_for_project(&project_id), Ok(Some(_))) {
        return;
    }
    boss_engine_runtime::populator::enqueue_from_merge(
        work_db,
        boss_engine_runtime::populator::PopulateContext {
            project_id,
            product_id: task.product_id,
            design_task_id: task.id,
            pr_url: task
                .pr_url
                .unwrap_or_else(|| "n/a (editorial approval after merge)".to_owned()),
        },
    );
}

fn release_project_plan_review_wait(
    server_state: &Arc<ServerState>,
    submitted_execution_id: Option<&str>,
    work_item_id: &str,
) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let mut cleared_any = false;
    if let Some(exec_id) = submitted_execution_id.filter(|s| !s.is_empty()) {
        cleared_any |= server_state
            .wait_registry
            .cancel_active(exec_id, now, "project_plan_review_resolved");
    }
    if let Some(live_run_id) = server_state.live_worker_states.run_id_for_work_item(work_item_id)
        && Some(live_run_id.as_str()) != submitted_execution_id
    {
        cleared_any |= server_state
            .wait_registry
            .cancel_active(&live_run_id, now, "project_plan_review_resolved");
    }
    let changed = server_state.live_worker_states.reconcile_declared_waits(now);
    if cleared_any || !changed.is_empty() {
        let server = server_state.clone();
        boss_task_scope::spawn(async move {
            server.broadcast_live_worker_states().await;
        });
    }
}

fn surface_unroutable_project_plan_review_if_needed(
    server_state: &Arc<ServerState>,
    work_db: &boss_work_db::WorkDb,
    submitted_execution_id: Option<&str>,
    work_item_id: &str,
    log_context: &str,
) -> bool {
    let live_slot_run = submitted_execution_id
        .filter(|s| !s.is_empty() && server_state.live_worker_states.is_run_live(s))
        .map(str::to_owned)
        .or_else(|| server_state.live_worker_states.run_id_for_work_item(work_item_id))
        .filter(|run_id| {
            work_db
                .get_execution(run_id)
                .is_ok_and(|execution| !execution.status.is_terminal())
        });
    let stuck_run_id = live_slot_run.or_else(|| {
        let exec_id = submitted_execution_id.filter(|s| !s.is_empty())?;
        let execution = work_db.get_execution(exec_id).ok()?;
        if execution.status.is_terminal() {
            return None;
        }
        let active_owner = matches!(
            work_db.get_work_item(work_item_id),
            Ok(boss_protocol::WorkItem::Task(task)) if task.status == boss_protocol::TaskStatus::Active
        );
        active_owner.then_some(execution.id)
    });
    let Some(run_id) = stuck_run_id else {
        return false;
    };
    release_project_plan_review_wait(server_state, Some(&run_id), work_item_id);
    let detail = format!("worker execution has no routable pane to receive project-plan review result ({log_context})");
    let server = server_state.clone();
    boss_task_scope::spawn(async move {
        let _ = server
            .completion_handler
            .fail_for_undeliverable_project_plan_review(&run_id, &detail)
            .await;
    });
    true
}

pub(super) async fn handle_undelivered_project_plan_review_probe(
    server_state: Arc<ServerState>,
    run_id: String,
    probe_id: String,
    state: boss_protocol::ProbeDeliveryState,
    detail: Option<String>,
) {
    if !server_state
        .probe_record(&probe_id)
        .is_some_and(|record| record.is_project_plan_delivery_failure())
        || !server_state.run_can_take_queued_probes(&run_id)
        || server_state.has_active_project_plan_review_probe(&run_id, &probe_id)
    {
        return;
    }
    let Ok(execution) = server_state.work_db.get_execution(&run_id) else {
        return;
    };
    if execution.status.is_terminal() {
        return;
    }
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let cleared = server_state
        .wait_registry
        .cancel_active(&run_id, now, "project_plan_review_delivery_failed");
    let changed = server_state.live_worker_states.reconcile_declared_waits(now);
    if cleared || !changed.is_empty() {
        server_state.broadcast_live_worker_states().await;
    }
    let cause = match detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(detail) => format!("probe `{probe_id}` settled `{}`: {detail}", state.as_str()),
        None => format!("probe `{probe_id}` settled `{}`", state.as_str()),
    };
    // Teardown or receipt evidence may have arrived while broadcasting state.
    if !server_state
        .probe_record(&probe_id)
        .is_some_and(|record| record.is_project_plan_delivery_failure())
        || !server_state.run_can_take_queued_probes(&run_id)
        || server_state.has_active_project_plan_review_probe(&run_id, &probe_id)
    {
        return;
    }
    let _ = server_state
        .completion_handler
        .fail_for_undeliverable_project_plan_review(&run_id, &cause)
        .await;
}

fn queue_and_dispatch_project_plan_probe(
    server_state: &Arc<ServerState>,
    submitted_execution_id: Option<&str>,
    work_item_id: &str,
    message: String,
    log_context: &str,
    delivery_fix_enabled: bool,
) -> bool {
    let candidate_run_id = submitted_execution_id
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .filter(|run_id| server_state.run_can_take_queued_probes(run_id))
        .or_else(|| {
            server_state
                .live_worker_states
                .run_id_for_work_item(work_item_id)
                .filter(|run_id| server_state.run_can_take_queued_probes(run_id))
        });
    let Some(run_id) = candidate_run_id else {
        return false;
    };
    let probe_id = if delivery_fix_enabled {
        server_state.queue_project_plan_review_probe(run_id.clone(), message)
    } else {
        server_state.queue_probe(run_id.clone(), message, false)
    };
    if !server_state.run_can_take_queued_probes(&run_id) {
        server_state.abandon_pending_probes_for_terminated_run(
            &run_id,
            "run's pane was released while project-plan editorial review feedback was being queued",
        );
        return false;
    }
    tracing::info!(
        run_id = %run_id,
        probe_id = %probe_id,
        context = log_context,
        "project-plan-review: queued editorial feedback for running design worker"
    );
    let server = server_state.clone();
    boss_task_scope::spawn(async move {
        if delivery_fix_enabled || !server.has_in_flight_probe(&run_id) {
            let outcome = super::worker_events::dispatch_probe_now(&server, &run_id).await;
            tracing::debug!(
                run_id = %run_id,
                probe_id = %probe_id,
                outcome = outcome.as_str(),
                "project-plan-review: immediate feedback dispatch attempted"
            );
        }
    });
    true
}

/// Notify a still-live design (or design-revision) worker of the owner's
/// answer to an escalated project-plan card (Yes/No or convergence choice), or
/// ensure clean re-dispatch / post-merge population when no live worker is
/// running.
pub(super) fn deliver_project_plan_escalation_answer_feedback(
    server_state: &Arc<ServerState>,
    work_db: &boss_work_db::WorkDb,
    escalation: &boss_work_db::project_plans::OpenProjectPlanEscalation,
    decision: boss_work_db::project_plans::ProjectPlanEscalationDecision,
) {
    use boss_work_db::project_plans::ProjectPlanEscalationDecision;

    let delivery_fix_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG);
    if delivery_fix_enabled {
        release_project_plan_review_wait(
            server_state,
            Some(&escalation.submitted_execution_id),
            &escalation.work_item_id,
        );
    }
    let approved = matches!(decision, ProjectPlanEscalationDecision::Approve);
    let (message, log_context) = match decision {
        ProjectPlanEscalationDecision::Approve => (
            "[project-plan-review] The repo owner approved your escalated project plan as-is. You may proceed with declaring delivery."
                .to_owned(),
            "escalation_owner_approved",
        ),
        ProjectPlanEscalationDecision::UseSimplerApproach(direction) => (
            format!(
                "[project-plan-review] The repo owner chose a simpler approach for your escalated project plan.\n\
                 {direction}\n\
                 Update the plan JSON and rendered design-doc breakdown, and resubmit via `boss propose project-plan --file <path>` before declaring delivery."
            ),
            "escalation_owner_simplified",
        ),
        ProjectPlanEscalationDecision::SendBack => {
            let message = if !escalation.findings.is_empty() {
                let bullets = escalation
                    .findings
                    .iter()
                    .map(|item| format!("- {item}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "[project-plan-review] The repo owner declined the escalated project plan and returned these findings for revision:\n\
                     {bullets}\n\
                     Address every finding, update the plan JSON and rendered design-doc breakdown, and resubmit via `boss propose project-plan --file <path>` before declaring delivery."
                )
            } else if let Some(prior) = escalation.summary.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                format!(
                    "[project-plan-review] The repo owner declined the escalated project plan and returned it for revision.\n\
                     Summary: {prior}\n\
                     Revise the plan JSON and rendered design-doc breakdown, and resubmit via `boss propose project-plan --file <path>` before declaring delivery."
                )
            } else {
                "[project-plan-review] The repo owner declined the escalated project plan and returned it for revision. Revise the plan and resubmit via `boss propose project-plan --file <path>` before declaring delivery."
                    .to_owned()
            };
            (message, "escalation_owner_returned")
        }
    };

    let probed = queue_and_dispatch_project_plan_probe(
        server_state,
        Some(&escalation.submitted_execution_id),
        &escalation.work_item_id,
        message,
        log_context,
        delivery_fix_enabled,
    );
    if !probed {
        let stuck = delivery_fix_enabled
            && surface_unroutable_project_plan_review_if_needed(
                server_state,
                work_db,
                Some(&escalation.submitted_execution_id),
                &escalation.work_item_id,
                log_context,
            );
        if !stuck {
            let _ = work_db.requeue_active_work_item_after_project_plan_escalation(&escalation.work_item_id);
            server_state.publisher.kick_scheduler();
        }
    }
    if approved {
        maybe_enqueue_population_for_approved_design(work_db, &escalation.design_task_id);
    }
}

/// Notify a still-live design (or design-revision) worker that the owner
/// dismissed the escalated project-plan card. The plan is already
/// `changes_requested`; the probe tells the waiting run to respect the owner's
/// dismissal hold rather than resubmitting.
pub(super) fn deliver_project_plan_escalation_dismissal_feedback(
    server_state: &Arc<ServerState>,
    work_db: &boss_work_db::WorkDb,
    escalation: &boss_work_db::project_plans::OpenProjectPlanEscalation,
    note: Option<&str>,
) {
    let delivery_fix_enabled = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG);
    if !delivery_fix_enabled {
        return;
    }
    release_project_plan_review_wait(
        server_state,
        Some(&escalation.submitted_execution_id),
        &escalation.work_item_id,
    );
    let dismissed = match note.map(str::trim).filter(|s| !s.is_empty()) {
        Some(note) => {
            format!("The repo owner dismissed the escalation card ({note}) without approving the project plan.")
        }
        None => "The repo owner dismissed the escalation card without approving the project plan.".to_owned(),
    };
    let message = format!(
        "[project-plan-review] {dismissed} The stored plan is back in changes-requested. \
         The owner has set the plan aside; do not resubmit it or raise another owner question. \
         The task remains on hold until the owner explicitly starts it. End your turn now."
    );
    let probed = queue_and_dispatch_project_plan_probe(
        server_state,
        Some(&escalation.submitted_execution_id),
        &escalation.work_item_id,
        message,
        "escalation_owner_dismissed",
        delivery_fix_enabled,
    );
    if !probed && delivery_fix_enabled {
        let _ = surface_unroutable_project_plan_review_if_needed(
            server_state,
            work_db,
            Some(&escalation.submitted_execution_id),
            &escalation.work_item_id,
            "escalation_owner_dismissed",
        );
    }
}

/// Deliver background-coordinator project-plan editorial review feedback (or
/// approval / escalation notice) to the running design worker through the
/// engine's existing probe queue (`queue_probe` + `dispatch_probe_now`),
/// without interrupting an in-flight probe or running tool call. When no live
/// worker can take probes on `changes_requested`, re-queues the owning work
/// item so a worker is re-dispatched. When `approved` lands on an already-
/// merged design, triggers project population.
fn deliver_project_plan_review_feedback(ctx: &Dispatch, detail: &boss_protocol::GatekeeperEventDetail) {
    if detail.event.trigger_kind != boss_protocol::GatekeeperTriggerKind::ProjectPlanReview {
        return;
    }
    let Some(action) = detail.actions.last() else {
        return;
    };
    let Ok(data) = serde_json::from_str::<serde_json::Value>(&action.detail_json) else {
        return;
    };
    let review_status = data["review_status"].as_str().unwrap_or_default();
    let review_round = data["review_round"].as_u64().unwrap_or(1);
    let max_rounds = data["max_rounds"]
        .as_u64()
        .unwrap_or(u64::from(boss_protocol::DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS));
    let raw_findings: Vec<String> = data["findings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let summary = data["summary"].as_str().unwrap_or_default();
    let target_work_item_id = data["target_work_item_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&detail.event.work_item_id);
    let submitted_execution_id = data["submitted_execution_id"].as_str();
    let delivery_fix_enabled = ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG);
    let message = match review_status {
        "changes_requested" => {
            let bullets = raw_findings
                .iter()
                .map(|item| format!("- {item}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "[project-plan-review] Background coordinator editorial review (round {review_round}/{max_rounds}) returned findings for your submitted project plan.\n\
                 Summary: {summary}\n\
                 Findings:\n{bullets}\n\
                 Address every finding, update the plan JSON and rendered design-doc breakdown, and resubmit via `boss propose project-plan --file <path>` before declaring delivery."
            )
        }
        "approved" => format!(
            "[project-plan-review] Background coordinator editorial review approved your submitted project plan (round {review_round}/{max_rounds}). You may proceed with declaring delivery."
        ),
        "awaiting_merge_approval" => format!(
            "[project-plan-review] Background coordinator editorial review cleared your submitted project plan for owner size/scope signoff via Merge in Review (round {review_round}/{max_rounds}). You may proceed with declaring delivery."
        ),
        "escalated" => format!(
            "[project-plan-review] Background coordinator editorial review escalated your submitted project plan for an owner decision (round {review_round}/{max_rounds}). Do not sleep or poll, and do not declare yourself blocked; end your turn now, and the decision will be sent to you."
        ),
        _ => return,
    };

    if delivery_fix_enabled
        && matches!(
            review_status,
            "approved" | "awaiting_merge_approval" | "changes_requested"
        )
    {
        release_project_plan_review_wait(&ctx.server_state, submitted_execution_id, target_work_item_id);
    }

    let log_context = format!("event:{} status:{review_status} round:{review_round}", detail.event.id);
    let probed = queue_and_dispatch_project_plan_probe(
        &ctx.server_state,
        submitted_execution_id,
        target_work_item_id,
        message,
        &log_context,
        delivery_fix_enabled,
    );
    if !probed {
        let stuck = delivery_fix_enabled
            && matches!(
                review_status,
                "approved" | "awaiting_merge_approval" | "changes_requested"
            )
            && surface_unroutable_project_plan_review_if_needed(
                &ctx.server_state,
                &ctx.work_db,
                submitted_execution_id,
                target_work_item_id,
                &log_context,
            );
        if !stuck && review_status == "changes_requested" {
            match ctx
                .work_db
                .requeue_work_item_for_project_plan_findings(target_work_item_id, summary, &raw_findings)
            {
                Ok(true) => {
                    ctx.server_state.publisher.kick_scheduler();
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        target_work_item_id,
                        ?err,
                        "project-plan-review: failed to requeue work item for editorial findings"
                    );
                }
            }
        }
    }
    if review_status == "approved" {
        maybe_enqueue_population_for_approved_design(&ctx.work_db, &detail.event.work_item_id);
    }
}
