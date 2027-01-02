//! `FrontendRequest` handlers — task/chore/work-item CRUD and queries.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use crate::app::handler_helpers::{BoardRefusal, board_dispatch_refusal, send_refusal};
use boss_engine_board_gesture::{BoardRow, DropResolution, resolve_drop};

use super::*;

use boss_protocol::{BoardRefusalCode, WorkItemPatch};

/// The creation trigger for a row created because a client asked for it.
pub(super) fn direct_request(actor: &str, created_via: Option<&str>) -> boss_protocol::CreationTrigger {
    boss_protocol::CreationTrigger::DirectRequest {
        actor: actor.to_owned(),
        created_via: created_via.unwrap_or(boss_protocol::CREATED_VIA_UNKNOWN).to_owned(),
    }
}

/// Resolve the caller tier for a work-item write that may carry a
/// priority. Two gates compose here, both engine-side:
///
/// 1. A socket peer the worker registry classifies as a worker pane is
///    refused a raise to `critical` outright — `resolve_status_actor`
///    cannot see that classification (worker panes are not descendants
///    of the coordinator pid, so it would report them as `'human'`).
/// 2. The returned actor string is what `WorkDb` then judges: a raise to
///    `critical` is accepted only for `'human'` (see
///    `work/critical_priority.rs`), which excludes the coordinator
///    session's CLI tier (`'boss'`).
///
/// `current_priority` is `None` for a create.
pub(super) fn resolve_write_actor(
    server_state: &ServerState,
    peer_pid: Option<libc::pid_t>,
    requested_priority: Option<&str>,
    current_priority: Option<&str>,
) -> anyhow::Result<&'static str> {
    let peer_class = server_state.classify_peer(peer_pid);
    let agent_tier = if peer_class.is_progression() {
        Some("progression")
    } else if peer_class.is_worker() {
        Some("worker")
    } else {
        None
    };
    boss_work_db::refuse_worker_critical_raise(requested_priority, current_priority, agent_tier)?;
    Ok(resolve_status_actor(server_state, peer_pid))
}

/// Refuse a park or un-park from a socket peer the worker registry classifies
/// as an agent. Parking is the owner's decision, so the same two-step gate as
/// a raise to `critical` applies: this handler-side check sees the worker /
/// progression classification (`resolve_status_actor` cannot — a worker pane
/// descends from neither the coordinator nor the app, so it would resolve to
/// `'human'`), and `WorkDb` then judges the resolved actor string, which
/// admits only `human` and `boss`.
pub(super) fn refuse_agent_parking(server_state: &ServerState, peer_pid: Option<libc::pid_t>) -> anyhow::Result<()> {
    let peer_class = server_state.classify_peer(peer_pid);
    if peer_class.is_progression() {
        return Err(boss_work_db::parking::parking_refusal("progression"));
    }
    if peer_class.is_worker() {
        return Err(boss_work_db::parking::parking_refusal("worker"));
    }
    Ok(())
}

/// Reply with the recorded `deferred` / `autostart` changes of one task.
pub(super) async fn handle_list_task_field_audit(ctx: Dispatch, req: rpc::ListTaskFieldAudit) {
    let rpc::ListTaskFieldAudit { id } = req;
    let id = match ctx.server_state.resolve_work_item_id(&id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&ctx.sink, &ctx.request_id, &err);
            return;
        }
    };
    match ctx.work_db.list_task_field_audit(&id) {
        Ok(rows) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::TaskFieldAuditList { work_item_id: id, rows },
        ),
        Err(err) => send_work_error(&ctx.sink, &ctx.request_id, &err),
    }
}

pub(super) async fn handle_answer_operator_question(ctx: Dispatch, req: rpc::AnswerOperatorQuestion) {
    let op = OperatorQuestionOp::Answer {
        answer: req.answer,
        suppress_start: req.suppress_start,
    };
    operator_question(ctx, req.id, op).await;
}

pub(super) async fn handle_dismiss_operator_question(ctx: Dispatch, req: rpc::DismissOperatorQuestion) {
    let op = OperatorQuestionOp::Dismiss {
        question_id: req.question_id,
        note: req.note,
    };
    operator_question(ctx, req.id, op).await;
}

pub(super) async fn handle_list_operator_questions(ctx: Dispatch, req: rpc::ListOperatorQuestions) {
    operator_question(ctx, req.id, OperatorQuestionOp::List).await;
}

/// What a question card request asks [`operator_question`] to do.
enum OperatorQuestionOp {
    Answer {
        answer: boss_protocol::OperatorAnswer,
        suppress_start: bool,
    },
    Dismiss {
        question_id: Option<String>,
        note: Option<String>,
    },
    List,
}

/// Answer or dismiss a question card, or list an item's cards.
///
/// Each hop of a mutation logs one `operator answer ...` line carrying the
/// request id, so a slow answer can be attributed to the hop that was slow:
/// see `tools/boss/docs/operator-answer-latency.md`.
async fn operator_question(ctx: Dispatch, id: String, op: OperatorQuestionOp) {
    use boss_metrics::population_timing::elapsed_ms;
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        recv_instant,
        ..
    } = ctx;
    let resolved = if id.starts_with("oq_") {
        Ok(id)
    } else {
        server_state.resolve_work_item_id(&id).await
    };
    let id = match resolved {
        Ok(id) => id,
        Err(_) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::OperatorQuestionError {
                    error: boss_protocol::OperatorQuestionError::NotFound,
                },
            );
            return;
        }
    };
    let (verb, source) = match &op {
        OperatorQuestionOp::Answer { .. } => ("answer", "rpc:answer"),
        OperatorQuestionOp::Dismiss { .. } => ("dismiss", "rpc:dismiss_question"),
        OperatorQuestionOp::List => {
            match work_db.list_operator_questions(&id) {
                Ok(questions) => send_response(&sink, &request_id, FrontendEvent::OperatorQuestionsList { questions }),
                Err(err) => send_work_error(&sink, &request_id, &err),
            }
            return;
        }
    };
    // Worker panes do not descend from `boss_pid`, so `resolve_status_actor`
    // would report them as `human`; classify them explicitly so a worker peer
    // (for example when `worker_rpc_tier` is off) never gains owner authority
    // on `archive` or `park` dispositions.
    let actor = if server_state.classify_peer(peer_pid).is_worker() {
        boss_protocol::LAST_STATUS_ACTOR_ENGINE
    } else {
        resolve_status_actor(&server_state, peer_pid)
    };
    let provenance = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, source).await;
    tracing::info!(%request_id, target_id = %id, verb, elapsed_ms = elapsed_ms(recv_instant), "operator answer handler entered");
    let (question_id, dismissal_note) = match op {
        OperatorQuestionOp::Answer { answer, suppress_start } => {
            match super::operator_question_answer::answer_operator_question(
                super::operator_question_answer::OperatorQuestionAnswerRequest::builder()
                    .server_state(server_state.clone())
                    .work_db(work_db.clone())
                    .target_id(id)
                    .answer(answer)
                    .actor(actor)
                    .provenance(provenance)
                    .suppress_start(suppress_start)
                    .request_id(request_id.clone())
                    .recv_instant(recv_instant)
                    .session_id(session_id.clone())
                    .build(),
            )
            .await
            {
                Ok(result) => {
                    let delivered =
                        sink.enqueue_response_awaiting_delivery(FrontendEventEnvelope::response_with_revision(
                            request_id.clone(),
                            result.revision,
                            FrontendEvent::WorkItemUpdated { item: result.item },
                        ));
                    tracing::info!(%request_id, verb, elapsed_ms = elapsed_ms(recv_instant), "operator answer reply enqueued");
                    boss_task_scope::spawn(async move {
                        let written = delivered.await.unwrap_or(false);
                        tracing::info!(%request_id, verb, written, elapsed_ms = elapsed_ms(recv_instant), "operator answer reply socket write completed");
                    });
                }
                Err(super::operator_question_answer::OperatorQuestionAnswerError::Protocol(error)) => {
                    send_response(&sink, &request_id, FrontendEvent::OperatorQuestionError { error });
                }
                Err(
                    super::operator_question_answer::OperatorQuestionAnswerError::Work(err)
                    | super::operator_question_answer::OperatorQuestionAnswerError::CiRerunProvider(err),
                ) => {
                    send_work_error(&sink, &request_id, &err);
                }
            }
            return;
        }
        OperatorQuestionOp::Dismiss { question_id, note } => (question_id, note),
        OperatorQuestionOp::List => return,
    };
    // Includes any wait for the shared connection; a wait or hold of 100 ms or
    // more also logs `work DB connection lock timing` with this request id.
    let write_started = Instant::now();
    let result = work_db.dismiss_operator_question_from(
        &id,
        question_id.as_deref(),
        dismissal_note.as_deref(),
        actor,
        Some(&provenance),
    );
    let write_ms = elapsed_ms(write_started);
    match result {
        Ok(outcome) => {
            tracing::info!(%request_id, verb, elapsed_ms = write_ms, "operator answer durable write completed");
            if let Some(escalation) = outcome.dismissed_plan_escalation.as_ref() {
                super::gatekeeper::deliver_project_plan_escalation_dismissal_feedback(
                    &server_state,
                    &work_db,
                    escalation,
                    dismissal_note.as_deref(),
                );
            }
            let item = outcome.item;
            let release_ids = super::handler_helpers::terminal_chore_executions_to_release(&work_db, &item);
            if !release_ids.is_empty() {
                let handler = server_state.completion_handler.clone();
                boss_task_scope::spawn(async move {
                    for execution_id in release_ids {
                        handler.force_release(&execution_id).await;
                    }
                });
            }
            if !outcome.stopped_execution_ids.is_empty() {
                let handler = server_state.completion_handler.clone();
                let stopped: Vec<(String, Vec<String>)> = outcome
                    .stopped_execution_ids
                    .iter()
                    .map(|execution_id| {
                        let runs = work_db.active_run_ids_for_execution(execution_id).unwrap_or_default();
                        (execution_id.clone(), runs)
                    })
                    .collect();
                boss_task_scope::spawn(async move {
                    for (execution_id, run_ids) in stopped {
                        for run_id in run_ids {
                            handler.force_release(&run_id).await;
                        }
                        handler.force_release(&execution_id).await;
                    }
                });
            }
            let product_id = item.product_id().to_string();
            let mut changed = vec![work_item_id(&item)];
            changed.extend(outcome.prerequisite_work_item_id);
            changed.extend(outcome.touched_work_item_ids);
            changed.sort();
            changed.dedup();
            let publication_started = Instant::now();
            let revision = publish_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "operator_question_dismissed",
                Some(product_id),
                changed,
            )
            .await;
            tracing::info!(%request_id, verb, elapsed_ms = elapsed_ms(publication_started), "operator answer board publication completed");
            let delivered = sink.enqueue_response_awaiting_delivery(FrontendEventEnvelope::response_with_revision(
                request_id.clone(),
                revision,
                FrontendEvent::WorkItemUpdated { item },
            ));
            tracing::info!(%request_id, verb, elapsed_ms = elapsed_ms(recv_instant), "operator answer reply enqueued");
            // The last engine hop: the reply frame leaving the socket. Logged
            // off the handler so a slow client never holds the session.
            boss_task_scope::spawn(async move {
                let written = delivered.await.unwrap_or(false);
                tracing::info!(%request_id, verb, written, elapsed_ms = elapsed_ms(recv_instant), "operator answer reply socket write completed");
            });
        }
        Err(err) => {
            tracing::info!(%request_id, verb, elapsed_ms = write_ms, error = %format!("{err:#}"), "operator answer refused");
            match err.downcast_ref::<boss_protocol::OperatorQuestionError>() {
                Some(error) => send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::OperatorQuestionError { error: error.clone() },
                ),
                None => send_work_error(&sink, &request_id, &err),
            }
        }
    }
}

pub(super) async fn handle_list_tasks(ctx: Dispatch, req: rpc::ListTasks) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListTasks {
        product_id,
        project_id,
        query,
        dep_filter,
        include_deleted,
    } = req;
    match work_db.list_tasks_selected(
        &product_id,
        project_id.as_deref(),
        dep_filter.as_ref(),
        include_deleted,
        query.selector.as_deref(),
    ) {
        Ok(mut tasks) => {
            tasks.retain(|task| {
                query
                    .match_term
                    .as_deref()
                    .is_none_or(|term| boss_work_db::task_matches_match_term(&task.name, &task.description, term))
                    && (query.kinds.is_empty() || query.kinds.contains(&task.kind))
                    && query.created_since.is_none_or(|since| {
                        boss_engine_utils::iso8601::parse_stored_timestamp(&task.created_at)
                            .is_some_and(|created| created >= since)
                    })
                    && query.updated_since.is_none_or(|since| {
                        boss_engine_utils::iso8601::parse_stored_timestamp(&task.updated_at)
                            .is_some_and(|updated| updated >= since)
                    })
            });
            send_response_with_revision(
                &sink,
                &request_id,
                server_state.current_work_revision(),
                FrontendEvent::TasksList {
                    product_id,
                    project_id,
                    tasks,
                },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_list_revisions(ctx: Dispatch, req: rpc::ListRevisions) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListRevisions {
        product_id,
        dep_filter,
        include_deleted,
        parent_id,
    } = req;
    match work_db.list_revisions(&product_id, dep_filter.as_ref(), include_deleted, parent_id.as_deref()) {
        Ok(revisions) => {
            send_response_with_revision(
                &sink,
                &request_id,
                server_state.current_work_revision(),
                FrontendEvent::RevisionsList { product_id, revisions },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_list_chores(ctx: Dispatch, req: rpc::ListChores) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListChores {
        product_id,
        dep_filter,
        include_deleted,
    } = req;
    match work_db.list_chores(&product_id, dep_filter.as_ref(), include_deleted) {
        Ok(chores) => {
            send_response_with_revision(
                &sink,
                &request_id,
                server_state.current_work_revision(),
                FrontendEvent::ChoresList { product_id, chores },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_get_work_item(ctx: Dispatch, req: rpc::GetWorkItem) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetWorkItem { id } = req;
    {
        // Shared choke point: bare long ids, T/P/#/bare short ids, and
        // product-scoped slug/n. Short ids are per-product (not globally
        // unique) — ambiguity is a hard error listing every candidate.
        let result = server_state
            .resolve_work_item_id(&id)
            .await
            .and_then(|primary| work_db.get_work_item(&primary).map_err(|err| anyhow::anyhow!("{err}")));
        match result {
            Ok(item) => {
                send_response_with_revision(
                    &sink,
                    &request_id,
                    server_state.current_work_revision(),
                    FrontendEvent::WorkItemResult { item },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_get_work_item_by_short_id(ctx: Dispatch, req: rpc::GetWorkItemByShortId) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetWorkItemByShortId { product_id, short_id } = req;
    match work_db.get_work_item_by_short_id(&product_id, short_id) {
        Ok(Some(item)) => {
            send_response_with_revision(
                &sink,
                &request_id,
                server_state.current_work_revision(),
                FrontendEvent::WorkItemResult { item },
            );
        }
        Ok(None) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: format!("no work item with id #{short_id} in product {product_id}"),
                },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_find_work_items_by_pr(ctx: Dispatch, req: rpc::FindWorkItemsByPr) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::FindWorkItemsByPr { pr_number } = req;
    {
        match work_db.find_work_items_by_pr(pr_number) {
            Ok(matches) => {
                send_response_with_revision(
                    &sink,
                    &request_id,
                    server_state.current_work_revision(),
                    FrontendEvent::WorkItemsByPrResult { pr_number, matches },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

/// Shared tail for the four single-item create handlers
/// (`handle_create_task`/`chore`/`investigation`/`revision`). Each
/// handler does its own pre-processing (`created_via` defaulting,
/// repo-slug resolution) and calls the matching `work_db.create_*`,
/// then funnels the `Result<WorkItem>` through here so the
/// resolve-product / publish-invalidation / respond logic lives in
/// exactly one place.
///
/// On success, publish a `<reason>` work invalidation on the item's
/// product topic and reply with a `WorkItemCreated` event. On error,
/// reply with whatever event `on_error` maps the error to —
/// [`duplicate_or_work_error`] for the task/chore duplicate-aware path,
/// a plain `WorkError` for investigation/revision.
async fn finish_create_work_item(
    server_state: &ServerState,
    sink: &SessionSink,
    session_id: &str,
    request_id: &str,
    result: anyhow::Result<WorkItem>,
    reason: &str,
    on_error: impl FnOnce(anyhow::Error) -> FrontendEvent,
) {
    match result {
        Ok(item) => {
            let product_id = item.product_id().to_string();
            let revision = publish_work_invalidation(
                server_state,
                session_id,
                request_id,
                vec![work_product_topic(&product_id)],
                reason,
                Some(product_id),
                vec![work_item_id(&item)],
            )
            .await;
            send_response_with_revision(sink, request_id, revision, FrontendEvent::WorkItemCreated { item });
        }
        Err(err) => {
            send_response(sink, request_id, on_error(err));
        }
    }
}

/// Build structured creation provenance for coordinator- and worker-originated
/// RPC creates. Retains available real coordinator session/chat generation or
/// worker execution identity without publishing per-connection socket ids or
/// inventing message timestamps.
fn rpc_creation_provenance(
    server_state: &ServerState,
    peer_pid: Option<libc::pid_t>,
    actor: &str,
    provenance_basis: &str,
) -> Option<boss_work_db::work_provenance::CreationProvenance> {
    if let PeerClass::Worker { run_id } = server_state.classify_peer(peer_pid) {
        let source_work_item_id = server_state
            .work_db
            .find_execution(&run_id)
            .ok()
            .flatten()
            .map(|exec| exec.work_item_id);
        return Some(
            boss_work_db::work_provenance::CreationProvenance::builder()
                .creator_actor("worker")
                .source_kind("worker")
                .source_execution_id(run_id)
                .maybe_source_work_item_id(source_work_item_id)
                .build(),
        );
    }
    if actor != boss_protocol::LAST_STATUS_ACTOR_BOSS {
        // Positive evidence that a person ran the command requires either the
        // Mac app session or a socket client with a controlling terminal and
        // no agent ancestry. A bare peer PID is never enough.
        let source_kind = if basis_has_human_evidence(provenance_basis) {
            "human_rpc"
        } else {
            "unidentified_rpc"
        };
        return Some(
            boss_work_db::work_provenance::CreationProvenance::builder()
                .creator_actor(actor)
                .source_kind(source_kind)
                .build(),
        );
    }
    let live_chat = server_state.live_coordinator_chat_service();
    let coord_record = server_state.work_db.coordinator_tmux_record().ok().flatten();
    let generation_id = live_chat
        .as_ref()
        .map(|svc| svc.generation_id().to_owned())
        .or_else(|| {
            coord_record
                .as_ref()
                .filter(|rec| rec.backend == boss_protocol::CoordinatorBackend::Chat)
                .and_then(|rec| rec.chat_generation_id.clone())
        });
    let coordinator_session_id = coord_record
        .as_ref()
        .map(|rec| rec.spawn_token.as_str())
        .filter(|token| !token.trim().is_empty())
        .map(str::to_owned);
    let transport = if live_chat.is_some() || generation_id.is_some() {
        "chat"
    } else {
        "terminal"
    };
    Some(
        boss_work_db::work_provenance::CreationProvenance::builder()
            .source_kind("coordinator_rpc")
            .maybe_coordinator_session_id(coordinator_session_id)
            .maybe_coordinator_generation_id(generation_id)
            .coordinator_transport(transport)
            .build(),
    )
}

/// Resolve the write actor, audit basis, and creation provenance for batch
/// task/chore creates. Batch writes keep the `"engine"` tier for the ledger and
/// critical-priority authorization on non-coordinator calls while preserving
/// the originating actor (e.g. `"human"` or `"worker"`) in creation provenance.
async fn prepare_batch_create_attribution(
    server_state: &Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    session_id: &str,
    request_id: &str,
    source: &str,
) -> (
    &'static str,
    String,
    Option<boss_work_db::work_provenance::CreationProvenance>,
) {
    let resolved_actor = resolve_status_actor(server_state, peer_pid);
    let batch_actor = if resolved_actor == boss_protocol::LAST_STATUS_ACTOR_BOSS {
        boss_protocol::LAST_STATUS_ACTOR_BOSS
    } else {
        boss_protocol::LAST_STATUS_ACTOR_ENGINE
    };
    let provenance = resolve_write_basis(server_state, peer_pid, session_id, request_id, source).await;
    let mut creation_prov = rpc_creation_provenance(server_state, peer_pid, resolved_actor, &provenance);
    if resolved_actor != batch_actor {
        let prov = creation_prov.get_or_insert_with(Default::default);
        if prov.creator_actor.is_none() {
            prov.creator_actor = Some(resolved_actor.to_owned());
        }
    }
    (batch_actor, provenance, creation_prov)
}

pub(super) async fn handle_create_task(ctx: Dispatch, req: rpc::CreateTask) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CreateTask { mut input } = req;
    if input.created_via.is_none() {
        input.created_via = Some(transport_default_created_via(&server_state, &session_id).await);
    }
    // A `--repo <slug>` override (e.g. `bduff`) names a
    // registered cube repo, not a git URL. Resolve it to the
    // canonical origin now so the durable row is dispatchable
    // and `cube repo ensure` never sees a bare slug (#861).
    repo_slug::resolve_repo_slugs(&server_state.cube_client, &mut [&mut input.repo_remote_url]).await;
    let provenance = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, "rpc:create_task").await;
    let created = resolve_write_actor(&server_state, peer_pid, input.priority.as_deref(), None)
        .and_then(|actor| {
            let creation_prov = rpc_creation_provenance(&server_state, peer_pid, actor, &provenance);
            let trigger = direct_request(actor, input.created_via.as_deref());
            work_db.create_task_with_creation_provenance(
                input,
                actor,
                Some(&provenance),
                creation_prov.as_ref(),
                trigger,
            )
        })
        .map(WorkItem::Task);
    if let Ok(item) = &created {
        let started = matches!(item, WorkItem::Task(t) | WorkItem::Chore(t) if t.autostart);
        super::coordinator_thread_reconciliation::observe_rpc(&server_state, peer_pid, item, "task", started).await;
    }
    finish_create_work_item(
        &server_state,
        &sink,
        &session_id,
        &request_id,
        created,
        "task_created",
        duplicate_or_work_error,
    )
    .await;
}

pub(super) async fn handle_create_chore(ctx: Dispatch, req: rpc::CreateChore) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CreateChore { mut input } = req;
    if input.created_via.is_none() {
        input.created_via = Some(transport_default_created_via(&server_state, &session_id).await);
    }
    // Resolve a `--repo <slug>` override to its canonical cube
    // origin before persisting (#861); see the CreateTask arm.
    repo_slug::resolve_repo_slugs(&server_state.cube_client, &mut [&mut input.repo_remote_url]).await;
    let provenance = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, "rpc:create_chore").await;
    let created = resolve_write_actor(&server_state, peer_pid, input.priority.as_deref(), None)
        .and_then(|actor| {
            let creation_prov = rpc_creation_provenance(&server_state, peer_pid, actor, &provenance);
            let trigger = direct_request(actor, input.created_via.as_deref());
            work_db.create_chore_with_creation_provenance(
                input,
                actor,
                Some(&provenance),
                creation_prov.as_ref(),
                trigger,
            )
        })
        .map(WorkItem::Chore);
    if let Ok(item) = &created {
        let started = matches!(item, WorkItem::Task(t) | WorkItem::Chore(t) if t.autostart);
        super::coordinator_thread_reconciliation::observe_rpc(&server_state, peer_pid, item, "task", started).await;
    }
    finish_create_work_item(
        &server_state,
        &sink,
        &session_id,
        &request_id,
        created,
        "chore_created",
        duplicate_or_work_error,
    )
    .await;
}

pub(super) async fn handle_create_many_tasks(ctx: Dispatch, req: rpc::CreateManyTasks) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CreateManyTasks { mut input } = req;
    {
        let fallback = transport_default_created_via(&server_state, &session_id).await;
        for item in &mut input.items {
            if item.created_via.is_none() {
                item.created_via = Some(fallback.clone());
            }
        }
        // Resolve any `--repo <slug>` overrides in the batch to
        // canonical cube origins in a single registry round-trip (#861).
        {
            let mut fields: Vec<&mut Option<String>> = input.items.iter_mut().map(|i| &mut i.repo_remote_url).collect();
            repo_slug::resolve_repo_slugs(&server_state.cube_client, &mut fields).await;
        }
        let (batch_actor, provenance, creation_prov) = prepare_batch_create_attribution(
            &server_state,
            peer_pid,
            &session_id,
            &request_id,
            "rpc:create_many_tasks",
        )
        .await;
        // The request's transport caused the batch; each row keeps its own
        // created_via override independently.
        let caller = creation_prov
            .as_ref()
            .and_then(|prov| prov.creator_actor.as_deref())
            .unwrap_or(batch_actor);
        let trigger = direct_request(caller, Some(&fallback));
        let created = work_db.create_many_tasks_with_creation_provenance(
            input,
            batch_actor,
            Some(&provenance),
            creation_prov.as_ref(),
            trigger,
        );
        if let Ok(items) = &created {
            let targets = items.iter().map(|task| (task.id.as_str(), task.autostart));
            super::coordinator_thread_reconciliation::observe_rpcs(&server_state, peer_pid, targets, "batch").await;
        }
        handle_create_many(
            created,
            "tasks_created",
            WorkItem::Task,
            &server_state,
            &session_id,
            &request_id,
            &sink,
        )
        .await;
    }
}

pub(super) async fn handle_create_many_chores(ctx: Dispatch, req: rpc::CreateManyChores) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CreateManyChores { mut input } = req;
    {
        let fallback = transport_default_created_via(&server_state, &session_id).await;
        for item in &mut input.items {
            if item.created_via.is_none() {
                item.created_via = Some(fallback.clone());
            }
        }
        // Resolve any `--repo <slug>` overrides in the batch to
        // canonical cube origins in a single registry round-trip (#861).
        {
            let mut fields: Vec<&mut Option<String>> = input.items.iter_mut().map(|i| &mut i.repo_remote_url).collect();
            repo_slug::resolve_repo_slugs(&server_state.cube_client, &mut fields).await;
        }
        let (batch_actor, provenance, creation_prov) = prepare_batch_create_attribution(
            &server_state,
            peer_pid,
            &session_id,
            &request_id,
            "rpc:create_many_chores",
        )
        .await;
        // The request's transport caused the batch; each row keeps its own
        // created_via override independently.
        let caller = creation_prov
            .as_ref()
            .and_then(|prov| prov.creator_actor.as_deref())
            .unwrap_or(batch_actor);
        let trigger = direct_request(caller, Some(&fallback));
        let created = work_db.create_many_chores_with_creation_provenance(
            input,
            batch_actor,
            Some(&provenance),
            creation_prov.as_ref(),
            trigger,
        );
        if let Ok(items) = &created {
            let targets = items.iter().map(|task| (task.id.as_str(), task.autostart));
            super::coordinator_thread_reconciliation::observe_rpcs(&server_state, peer_pid, targets, "batch").await;
        }
        handle_create_many(
            created,
            "chores_created",
            WorkItem::Chore,
            &server_state,
            &session_id,
            &request_id,
            &sink,
        )
        .await;
    }
}

#[tracing::instrument(name = "update_work_item", level = "debug", skip_all, fields(request_id = %ctx.request_id, item_id = tracing::field::Empty))]
pub(super) async fn handle_update_work_item(ctx: Dispatch, req: rpc::UpdateWorkItem) {
    let rpc::UpdateWorkItem { id, patch } = req;
    tracing::Span::current().record("item_id", &id);
    tracing::debug!(target: "work_write_timing", boundary = "handler_entry");
    apply_work_item_patch(ctx, id, *patch, None).await;
}

/// Park or un-park a task, chore or project. A parking-only `UpdateWorkItem`
/// through the same path, so both requests share one tier rule.
#[tracing::instrument(name = "park_work_item", level = "debug", skip_all, fields(request_id = %ctx.request_id, item_id = tracing::field::Empty))]
pub(super) async fn handle_park_work_item(ctx: Dispatch, req: rpc::ParkWorkItem) {
    let rpc::ParkWorkItem {
        id,
        parked,
        reason,
        wake,
    } = req;
    tracing::Span::current().record("item_id", &id);
    let patch = WorkItemPatch::builder()
        .parked(parked)
        .maybe_parked_reason(reason)
        .maybe_parked_wake(wake)
        .build();
    apply_work_item_patch(ctx, id, patch, None).await;
}

/// Confirmed pause-only override state carried from a `MoveWorkItemOnBoard`
/// app-drag into [`apply_work_item_patch`]'s dispatch step. `None` from
/// every other caller — an explicit `UpdateWorkItem`, and the drop's own
/// non-active-transition resolutions (`ClearAutostart`) — since those
/// never request execution with a bypass, so the ordinary
/// `RequestExecution` path always runs for them regardless of this type's
/// existence. Entry-point is always `app_drag`: [`MoveWorkItemOnBoard`] is
/// the drag-only RPC, so it never needs to carry the enum on the wire.
///
/// [`MoveWorkItemOnBoard`]: boss_protocol::FrontendRequest::MoveWorkItemOnBoard
#[derive(Debug, Clone, Copy)]
pub(super) struct BoardDragPauseBypass {
    pub(super) observed_pause_since_epoch_s: Option<u64>,
}

/// A kanban drag landed on the board. Resolve what the drop *meant* against
/// the row's own engine-derived board position, then apply at most one
/// effect.
///
/// The app reports only where the card was dropped; it does not compute a
/// status. That inversion is the fix for a real defect: the Done column's
/// "Merging" group holds `in_review` rows whose PR is in a merge queue, so
/// when the app derived "Done column ⇒ status `done`" its only guard
/// (`status != target_status`) passed and a *reorder inside that group*
/// silently completed an in-flight merge. See
/// [`boss_engine_board_gesture`] for the full resolution matrix.
///
/// A resolved transition is applied through the exact same
/// [`apply_work_item_patch`] path an explicit `UpdateWorkItem` takes, so
/// every guard and side effect (the missing-repo precheck, worker teardown
/// on a terminal move, auto-dispatch into Doing, the gated-`blocked`
/// refusal) behaves identically whichever way the status was chosen.
pub(super) async fn handle_move_work_item_on_board(ctx: Dispatch, req: rpc::MoveWorkItemOnBoard) {
    let rpc::MoveWorkItemOnBoard {
        id,
        target,
        bypass_dispatch_pause,
        observed_pause_since_epoch_s,
        explicit_status,
    } = req;
    let id = match ctx.server_state.resolve_work_item_id(&id).await {
        Ok(id) => id,
        Err(err) => {
            let refusal = BoardRefusal::new(BoardRefusalCode::NotACard, format!("{err:#}"));
            send_refusal(&ctx.sink, &ctx.request_id, true, &id, refusal);
            return;
        }
    };
    let row = match board_row_for_id(&ctx.work_db, &id) {
        Ok(row) => row,
        Err(err) => {
            let refusal = BoardRefusal::new(BoardRefusalCode::NotACard, format!("{err:#}"));
            send_refusal(&ctx.sink, &ctx.request_id, true, &id, refusal);
            return;
        }
    };
    let current = row.position();
    // An explicit status choice skips drop resolution: it names the status
    // directly, so a blocked card can be unblocked from its own column
    // (which `resolve_drop` would read as a reorder).
    let resolution = match explicit_status {
        Some(status) => DropResolution::SetStatus(status),
        None => resolve_drop(&row, target),
    };
    tracing::debug!(
        work_item_id = %id,
        from = %current.label(),
        to = %target.label(),
        ?resolution,
        "board drop resolved",
    );
    match resolution {
        DropResolution::Reorder { reason } => {
            // Status-preserving by construction: apply nothing, publish
            // nothing, and hand the row straight back so the client's
            // optimistic placement reconciles against real state. The
            // `info!` is deliberate — "I dragged it and nothing happened"
            // is otherwise indistinguishable from a dropped RPC.
            tracing::info!(
                work_item_id = %id,
                position = %current.label(),
                ?reason,
                "board drop is a reorder; leaving status unchanged",
            );
            reply_with_current_row(&ctx, &id);
        }
        DropResolution::SetStatus(status) => {
            if bypass_dispatch_pause {
                // Pre-check before the status patch ever applies, so a
                // refusal here means the card genuinely never moved — the
                // "bounce the card back" behavior — rather than needing to
                // revert a status flip after the fact. Uses the exact same
                // `pause_bypass_decision` the mutating dispatch step below
                // re-checks authoritatively, so this can never promise
                // something that step doesn't also honor; the only gap is
                // the ordinary TOCTOU window between the two checks, which
                // the mutating step's own no-residue handling covers.
                let admission = match ctx
                    .server_state
                    .execution_coordinator
                    .evaluate_board_dispatch_admission(&id)
                    .await
                {
                    Ok(admission) => admission,
                    Err(err) => {
                        let refusal = BoardRefusal::pause_override(&ctx.work_db, &id, format!("{err:#}"));
                        send_refusal(&ctx.sink, &ctx.request_id, true, &id, refusal);
                        return;
                    }
                };
                if let Err(reason) = pause_bypass_decision(&admission, observed_pause_since_epoch_s) {
                    ctx.server_state
                        .execution_coordinator
                        .emit_pause_override_refused(
                            &admission.work_item_id,
                            DispatchAdmissionEntryPoint::AppDrag,
                            &admission.pause,
                            &reason,
                        )
                        .await;
                    let refusal = BoardRefusal::pause_override(&ctx.work_db, &id, reason);
                    send_refusal(&ctx.sink, &ctx.request_id, true, &id, refusal);
                    return;
                }
            }
            let approval = row.deferred && status == TaskStatus::Active;
            let patch = WorkItemPatch::builder()
                .status(status.as_str())
                .maybe_deferred(approval.then_some(false))
                .build();
            let pause_bypass = bypass_dispatch_pause.then_some(BoardDragPauseBypass {
                observed_pause_since_epoch_s,
            });
            apply_work_item_patch_from(ctx, id, patch, pause_bypass, true, "board_drop:set_status").await;
        }
        DropResolution::ClearAutostart => {
            let patch = WorkItemPatch::builder().autostart(false).build();
            apply_work_item_patch_from(ctx, id, patch, None, true, "board_drop:clear_autostart").await;
        }
        DropResolution::WithdrawMergeRequest => {
            if let Err(err) = withdraw_merge_request(&ctx, &id).await {
                let refusal = BoardRefusal::new(BoardRefusalCode::DropRefused, format!("{err:#}"));
                send_refusal(&ctx.sink, &ctx.request_id, true, &id, refusal);
                return;
            }
            reply_with_current_row(&ctx, &id);
        }
        DropResolution::Refused { message } => {
            let refusal = BoardRefusal::new(BoardRefusalCode::DropRefused, message);
            send_refusal(&ctx.sink, &ctx.request_id, true, &id, refusal);
        }
    }
}

/// Answer a board move that applied no status patch with the row as it now is,
/// so the client's optimistic placement reconciles against real state.
fn reply_with_current_row(ctx: &Dispatch, id: &str) {
    match ctx.work_db.get_work_item(id) {
        Ok(item) => send_response_with_revision(
            &ctx.sink,
            &ctx.request_id,
            ctx.server_state.current_work_revision(),
            FrontendEvent::WorkItemUpdated { item },
        ),
        Err(err) => {
            let refusal = BoardRefusal::new(BoardRefusalCode::NotACard, format!("{err:#}"));
            send_refusal(&ctx.sink, &ctx.request_id, true, id, refusal);
        }
    }
}

/// Withdraw the card's standing merge request, tell the boards, and wake the
/// poller so any queue submission or armed auto-merge is called off promptly.
async fn withdraw_merge_request(ctx: &Dispatch, id: &str) -> Result<()> {
    let actor = resolve_status_actor(&ctx.server_state, ctx.peer_pid);
    let basis = resolve_write_basis(
        &ctx.server_state,
        ctx.peer_pid,
        &ctx.session_id,
        &ctx.request_id,
        "rpc:withdraw_merge_request",
    )
    .await;
    if !ctx.work_db.withdraw_merge_request_as_actor(id, actor, Some(&basis))? {
        return Ok(());
    }
    if let WorkItem::Task(task) | WorkItem::Chore(task) = ctx.work_db.get_work_item(id)? {
        ctx.server_state
            .publisher
            .publish_work_item_changed(&task.product_id, id, "merge_request_withdrawn")
            .await;
        if let Some(pr_url) = task.pr_url {
            ctx.server_state
                .event_bus
                .publish(Event::PrReconcileRequested { pr_url });
        }
    }
    Ok(())
}

/// Read the columns board layout is derived from. Products and projects
/// have no board position — they are not cards — so a drop naming one is an
/// error rather than a silently ignored no-op. Any revision the engine projects
/// as folded (including review-phase blocks) has no standalone board position.
fn board_row_for_id(work_db: &WorkDb, id: &str) -> Result<BoardRow> {
    let merge_request_withdrawable = work_db.merge_request_withdrawable(id)?;
    match work_db.get_work_item(id)? {
        WorkItem::Task(task) | WorkItem::Chore(task) if task.board_folded_revision => {
            bail!("{id} is a revision rolled up into its parent card: it has no board position")
        }
        WorkItem::Task(task) | WorkItem::Chore(task) => {
            let is_actionable_human_task = work_db.is_actionable_human_task(&task)?;
            Ok(BoardRow {
                status: task.status,
                autostart: task.autostart,
                deferred: task.deferred,
                blocked_reason: task.blocked_reason,
                merge_queue_state: task.merge_queue_state,
                has_open_question: task.operator_question.is_some(),
                is_actionable_human_task,
                merge_request_withdrawable,
            })
        }
        WorkItem::Product(_) | WorkItem::Project(_) => {
            bail!("{id} is not a work-board card: only tasks and chores have a board position")
        }
    }
}

/// The one place a `WorkItemPatch` is applied on behalf of a peer, shared by
/// [`handle_update_work_item`] (an explicit status/field edit) and
/// [`handle_move_work_item_on_board`] (a drag whose meaning the engine just
/// resolved).
///
/// `pub(super)` so unit tests can drive `apply_work_item_patch_from` directly
/// (skipping `handle_move_work_item_on_board`'s pre-check to exercise
/// `launch_from_board_move`'s authoritative pause-generation re-check).
pub(super) async fn apply_work_item_patch(
    ctx: Dispatch,
    id: String,
    patch: WorkItemPatch,
    pause_bypass: Option<BoardDragPauseBypass>,
) {
    apply_work_item_patch_from(ctx, id, patch, pause_bypass, false, "rpc:update_work_item").await;
}

/// [`apply_work_item_patch`] naming the handler that built the patch. `source`
/// becomes the first word of the field-change ledger basis, so a `deferred` or
/// `autostart` write made by a kanban gesture reads differently from one made
/// by an explicit `UpdateWorkItem`.
pub(super) async fn apply_work_item_patch_from(
    ctx: Dispatch,
    id: String,
    mut patch: WorkItemPatch,
    pause_bypass: Option<BoardDragPauseBypass>,
    board_gesture: bool,
    source: &str,
) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    if patch.touches_park()
        && let Err(err) = refuse_agent_parking(&server_state, peer_pid)
            .and_then(|()| park_wake::admit_wake(&server_state, patch.parked_wake.as_ref()))
    {
        send_work_error(&sink, &request_id, &err);
        return;
    }
    if server_state.classify_peer(peer_pid).is_worker()
        && let Some(pr_url) = patch.pr_url.as_ref().filter(|url| !url.is_empty())
    {
        match boss_work_db::bounded_base_verdict(
            Arc::clone(&server_state.pr_state_checker),
            pr_url,
            boss_work_db::PR_QUERY_TIMEOUT,
        )
        .await
        {
            Ok(boss_work_db::PrBaseVerdict::Refused(reason)) => {
                send_work_error(&sink, &request_id, format!("PR binding refused: {reason}"));
                return;
            }
            Ok(_) => {}
            Err(err) => {
                send_work_error(
                    &sink,
                    &request_id,
                    format!("PR binding refused: base check failed: {err}"),
                );
                return;
            }
        }
    }
    let id = match server_state.resolve_work_item_id(&id).await {
        Ok(id) => id,
        Err(err) => {
            let refusal = BoardRefusal::new(BoardRefusalCode::NotACard, format!("{err:#}"));
            send_refusal(&sink, &request_id, board_gesture, &id, refusal);
            return;
        }
    };
    {
        // Capture the task/chore status before the update so we
        // can detect a transition into `active` after the patch
        // applies. We only care about task/chore — products and
        // projects have no execution lifecycle.
        //
        // One read serves every "before" value below, because each
        // read projects the whole card.
        let previous_task = work_db.get_work_item(&id).ok().and_then(|item| match item {
            WorkItem::Task(t) | WorkItem::Chore(t) => Some(t),
            _ => None,
        });
        // Only the registered app connection represents a person moving a card.
        // CLI and worker patches still need an explicit completion summary.
        if patch.status.as_deref() == Some("done")
            && previous_task
                .as_ref()
                .is_some_and(|task| task.human_driven && task.status != TaskStatus::Done)
            && server_state.feature_flags.is_enabled("app_human_step_completion")
            && server_state.classify_peer(peer_pid) == PeerClass::Other
            && coordinator_chat::is_app_session(&server_state, &session_id).await
        {
            patch.completion_summary = Some("Marked done in the app".to_owned());
        }
        let previous_task_status = previous_task.as_ref().map(|task| task.status.clone());
        let previous_deferred = previous_task.as_ref().is_some_and(|task| task.deferred);
        let previous_block = previous_task
            .as_ref()
            .map(|task| (task.blocked_reason.clone(), task.blocked_detail.clone()));
        // Capture name+description before the update so the
        // chore-update worker notification can report old → new.
        let previous_spec = previous_task
            .as_ref()
            .filter(|_| patch.name.is_some() || patch.description.is_some())
            .map(|task| (task.name.clone(), task.description.clone()));
        // A parking-only patch does not change lifecycle status. The
        // in_review / terminal teardown helpers look at the resulting
        // status, not at whether this patch moved it, so they would
        // otherwise force-release a live execution on an in_review park.
        let parking_only = patch.is_parking_only();
        let description_only = patch.is_description_only();
        // Bug #679: when the patch is a kanban drag-to-Doing
        // (a task/chore transitioning from non-active to
        // `active`) and dispatch would deterministically fail
        // because the row has no resolvable repo, reject the
        // `UpdateWorkItem` outright instead of letting the
        // status flip land and then swallowing the dispatch
        // error in a `WARN`. The card stays in its previous
        // column and the user sees a refusal naming the missing
        // repo (a `WorkItemRefused` for a board gesture, a
        // `WorkError` for every other caller). Skips when an existing non-terminal
        // execution would already own the dispatch slot —
        // there's no point validating a code path we won't run.
        let intends_active_transition = patch.status.as_deref() == Some("active")
            && (previous_task_status
                .as_ref()
                .is_some_and(|prev| *prev != TaskStatus::Active)
                || (board_gesture && previous_deferred));
        // Human-driven rows enter Doing without a worker — skip the repo
        // precheck that would otherwise refuse a card that intentionally
        // has no agent dispatch target. Treat the *effective* flag as the
        // DB value OR an in-patch flip to true so a single
        // `--human-driven true --status active` update does not reject
        // on missing-repo before the row is reclassified.
        let db_human_driven = previous_task.as_ref().is_some_and(|task| task.human_driven);
        let is_human_driven = db_human_driven || patch.human_driven == Some(true);
        if intends_active_transition
            && !is_human_driven
            && work_item_needs_dispatch(&work_db, &id)
            && let Err(err) = work_db.precheck_dispatch_repo(&id)
        {
            let work_item_id_for_event = id.clone();
            let from_status = previous_task_status.clone();
            let error_message = format!("{err:#}");
            let details = serde_json::json!({
                "from_status": from_status,
                "to_status": "active",
                "did_dispatch": false,
                "rejected": true,
                "reason_if_skipped": error_message,
                "dispatched_execution_id": serde_json::Value::Null,
            });
            server_state
                .dispatch_events
                .emit(
                    boss_dispatch_events::DispatchEvent::new(
                        boss_dispatch_events::Stage::StatusTransition,
                        boss_dispatch_events::Outcome::Error,
                        work_item_id_for_event.clone(),
                    )
                    .with_work_item(work_item_id_for_event)
                    .with_error(&err)
                    .with_details(details),
                )
                .await;
            let refusal =
                BoardRefusal::from_dispatch_error(&work_db, &id, &err, BoardRefusalCode::MissingRepo, None, None);
            send_refusal(&sink, &request_id, board_gesture, &id, refusal);
            return;
        }
        // The row's current level tells a raise from a re-assertion.
        let current_priority = previous_task.as_ref().map(|task| task.priority.clone());
        let actor = match resolve_write_actor(
            &server_state,
            peer_pid,
            patch.priority.as_deref(),
            current_priority.as_deref(),
        ) {
            Ok(actor) => actor,
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
                return;
            }
        };
        // Admit before changing status: that write withdraws open questions and
        // clears CI holds, which a refused drag must leave untouched.
        let board_launch = if board_gesture && intends_active_transition && !is_human_driven {
            if let Err(err) = work_db.precheck_board_task_patch(&id, patch.clone(), actor) {
                let refusal = BoardRefusal::from_update_error(&work_db, &id, &err);
                send_refusal(&sink, &request_id, true, &id, refusal);
                return;
            }
            let start_basis = resolve_write_basis(
                &server_state,
                peer_pid,
                &session_id,
                &request_id,
                "board_drop:request_execution",
            )
            .await;
            let input = RequestExecutionInput::builder()
                .work_item_id(id.clone())
                .explicit_start(true)
                .bypass_dispatch_pause(pause_bypass.is_some())
                .entry_point(DispatchAdmissionEntryPoint::AppDrag)
                .maybe_observed_pause_since_epoch_s(pause_bypass.and_then(|b| b.observed_pause_since_epoch_s))
                .audit_actor(actor)
                .audit_basis(start_basis)
                .build();
            match server_state
                .execution_coordinator
                .launch_from_board_move(input, server_state.live_worker_states.clone())
                .await
            {
                Ok(outcome) => Some(outcome),
                Err(err) => {
                    server_state
                        .dispatch_events
                        .emit(
                            boss_dispatch_events::DispatchEvent::new(
                                boss_dispatch_events::Stage::StatusTransition,
                                boss_dispatch_events::Outcome::Skipped,
                                &id,
                            )
                            .with_work_item(&id)
                            .with_details(serde_json::json!({
                                "from_status": previous_task_status,
                                "to_status": previous_task_status,
                                "did_dispatch": false,
                                "reason_if_skipped": format!("{err:#}"),
                                "dispatched_execution_id": null,
                                "status_reverted": false,
                                "dispatch_pause_hold": null,
                            })),
                        )
                        .await;

                    let refusal = board_dispatch_refusal(
                        &server_state,
                        &work_db,
                        &id,
                        &err,
                        if pause_bypass.is_some() {
                            BoardRefusalCode::PauseOverrideRefused
                        } else {
                            BoardRefusalCode::DispatchRefused
                        },
                        previous_task_status.clone(),
                        true,
                    )
                    .await;
                    send_refusal(&sink, &request_id, true, &id, refusal);
                    return;
                }
            }
        } else {
            None
        };
        // A bounced todo-with-PR item restored to `in_review` by
        // `launch_from_board_move` must not have `patch.status = "active"`
        // overwrite `in_review` back to `active`.
        let mut patch = patch;
        if previous_task_status == Some(boss_protocol::TaskStatus::Todo)
            && board_launch
                .as_ref()
                .is_some_and(|outcome| outcome.execution.kind == boss_protocol::ExecutionKind::PrReview)
        {
            patch.status = None;
        }
        // An un-park reports the rows it released, so the reconciliation
        // sequence's background steps can be scheduled from them below.
        let unparking = patch.parked == Some(false);
        let basis = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, source).await;
        let applied = if patch.touches_park() {
            work_db
                .apply_parking_patch_reporting_with_basis(&id, &patch, actor, Some(&basis))
                .map(|outcome| {
                    park_wake::release_workers(&server_state, outcome.released_executions);
                    (outcome.item, Some(outcome.report))
                })
        } else {
            work_db
                .update_work_item_with_basis(&id, patch, actor, &basis)
                .map(|item| (item, None))
        };
        match applied {
            Ok((mut item, unpark_report)) => {
                // Dispatch refusals roll back the move and return the engine reason.
                let mut dispatch_failure: Option<(anyhow::Error, BoardRefusalCode)> = None;
                let mut dispatch_failure_response: Option<BoardRefusal> = None;
                // Set when a confirmed pause-overriding board launch actually
                // claimed a worker past an active pause: nothing is left queued
                // for `dispatch_pause_hold` to report.
                let mut claimed_past_pause = false;
                // Set when this request claimed a worker for the item through
                // the board launch below: nothing is left queued for a pause
                // to hold.
                let mut launched_now = false;
                let product_id = item.product_id().to_string();
                let mut topics = vec![work_product_topic(&product_id)];
                if matches!(item, WorkItem::Product(_)) {
                    topics.push(TOPIC_WORK_PRODUCTS.to_owned());
                }
                // If the patch moved a task/chore into a
                // terminal status (`done`, `archived`, or
                // `cancelled`), tear down whatever resources
                // its latest execution still holds: the
                // tmux pane and the cube workspace.
                // Idempotent — duplicate or no-op cases
                // (already released, never spawned, not a
                // task/chore) collapse inside force_release.
                // Parking-only patches skip this: they do not
                // change status, and a live execution is left
                // to finish.
                if !parking_only && let Some(execution_id) = terminal_chore_execution(&work_db, &item) {
                    let handler = server_state.completion_handler.clone();
                    boss_task_scope::spawn(async move {
                        handler.force_release(&execution_id).await;
                    });
                }
                // If the patch moved a task/chore into
                // `in_review`, release pane + cube workspace
                // for the same reason — the worker is done
                // with the slot. The worker auto-transition
                // path (Stop hook → finalize_pr_transition)
                // handles its own release; this block covers
                // the human-drag path and any ghost panes left
                // behind by a failed or partial auto-release.
                // Idempotent for the same reasons as above.
                if !parking_only && let Some(execution_id) = in_review_chore_execution(&work_db, &item) {
                    let handler = server_state.completion_handler.clone();
                    boss_task_scope::spawn(async move {
                        handler.force_release(&execution_id).await;
                    });
                }
                // If the user dragged an active task/chore back
                // to Backlog (active → todo), stop the live
                // worker: cancel its execution row (so the orphan
                // sweep and reconciler won't re-dispatch it) and
                // release its pane + cube workspace. The task
                // status is already `todo` from the patch above;
                // autostart was cleared to 0 when the task first
                // entered Doing, so it will not be re-dispatched.
                if !parking_only
                    && let Some(execution_id) = active_to_todo_execution(&work_db, &previous_task_status, &item)
                {
                    let handler = server_state.completion_handler.clone();
                    let id_for_cancel = id.clone();
                    boss_task_scope::spawn(async move {
                        handler
                            .cancel_and_release(
                                &id_for_cancel,
                                &execution_id,
                                "kanban drag: active → todo (dragged back to Backlog)",
                            )
                            .await;
                    });
                }
                // A task/chore that a person flips to `active` must get a
                // worker — see `tools/boss/docs/designs/work-kanban.md` §
                // "Doing column = live or queued". The engine does it in
                // this request rather than trusting the client to follow
                // up with `RequestExecution`: an `autostart=false` item
                // parked in `todo` has no execution at all until then, and
                // a status flip with no start leaves an `active` card with
                // no worker. Two ways in, each with its own arm below:
                //
                // - A card moved to Doing on the board (with or without a
                //   confirmed pause override) is the owner's explicit start.
                //   It is admitted before the status write through
                //   `launch_from_board_move`, as `bossctl agents launch`
                //   does: past the focus set and the interactive cap, with
                //   the launch recorded on the item. Any refusal (a pause,
                //   a stale pause generation, a pool at its hard cap, or a
                //   failed runtime preflight) returns before the status write
                //   and leaves the card untouched.
                // - Any other `UpdateWorkItem` that sets `active` (the
                //   CLI, an agent) is an ordinary start: it queues a
                //   `ready` execution and kicks the scheduler, and only
                //   when no implementation execution already owns the
                //   item, so it never races the auto-dispatcher or voids
                //   an execution id a client is tracking. The reconcile
                //   and rescan paths re-dispatch stale (worker-died) rows.
                if task_transitioned_to_active(&previous_task_status, &item) {
                    let work_item_id_for_event = work_item_id(&item);
                    let from_status = previous_task_status.clone();
                    let start_basis = resolve_write_basis(
                        &server_state,
                        peer_pid,
                        &session_id,
                        &request_id,
                        "board_drop:request_execution",
                    )
                    .await;
                    // Human-driven: status flip to Doing is the whole point —
                    // mark "someone is on this" without spawning a worker.
                    let item_is_human_driven = matches!(
                        &item,
                        WorkItem::Task(t) | WorkItem::Chore(t) if t.human_driven
                    );
                    let needs_dispatch =
                        !item_is_human_driven && work_item_needs_dispatch(&work_db, &work_item_id_for_event);
                    let (dispatched_execution_id, did_dispatch, skip_reason) = if item_is_human_driven {
                        (
                            None,
                            false,
                            Some(
                                "human_driven=true (no agent worker; close with \
                                 `boss task complete --summary`)"
                                    .to_owned(),
                            ),
                        )
                    } else if let Some(outcome) = board_launch {
                        launched_now = outcome.launched;
                        claimed_past_pause = pause_bypass.is_some() && outcome.launched;
                        // A start queued for the next free slot created the
                        // row it will run: that is a dispatch, held like any
                        // other `ready` row, not a skipped one.
                        let reason = (!outcome.launched && !outcome.queued).then(|| format!("an execution already owns the dispatch slot for this work item (id={}, status={:?}); nothing was launched", outcome.execution.id, outcome.execution.status));
                        (Some(outcome.execution.id), outcome.launched || outcome.queued, reason)
                    } else if needs_dispatch {
                        let live_states = server_state.live_worker_states.clone();
                        let dispatch_input = RequestExecutionInput::builder()
                            .work_item_id(work_item_id_for_event.clone())
                            .explicit_start(true)
                            .audit_actor(actor)
                            .audit_basis(start_basis.clone())
                            .build();
                        // Through the coordinator rather than the store, so
                        // this start shares the liveness test of every other
                        // explicit start. The run it weighs can be an older
                        // `running` row behind the terminal one that made
                        // `needs_dispatch` true, and the registry alone does
                        // not know about a run the engine is still starting.
                        match server_state
                            .execution_coordinator
                            .request_execution_via_db(dispatch_input, live_states)
                        {
                            Ok(execution) => {
                                server_state.execution_coordinator.kick();
                                (Some(execution.id), true, None)
                            }
                            Err(err) => {
                                let reason = format!("{err:#}");
                                dispatch_failure = Some((err, BoardRefusalCode::DispatchRefused));
                                (None, false, Some(reason))
                            }
                        }
                    } else {
                        // Ordinary non-board status update: an existing
                        // non-terminal execution already owns the slot, so
                        // nothing is dispatched; the status_transition event
                        // records why.
                        (
                            None,
                            false,
                            Some(
                                "work_item_needs_dispatch=false (existing \
                                 non-terminal execution owns dispatch slot; \
                                 no pause-bypass requested)"
                                    .to_owned(),
                            ),
                        )
                    };
                    if let Some((dispatch_err, dispatch_code)) = dispatch_failure.take() {
                        tracing::warn!(work_item_id = %work_item_id_for_event, reason = %format!("{dispatch_err:#}"), code = ?dispatch_code,
                            "UpdateWorkItem → active: dispatch refused; reverting status");
                        if let Some(prev_status) = &previous_task_status {
                            let (blocked_reason, blocked_detail) = previous_block.clone().unwrap_or_default();
                            let revert_patch = WorkItemPatch::builder()
                                .status(prev_status.as_str())
                                .maybe_blocked_reason(blocked_reason)
                                .maybe_blocked_detail(blocked_detail)
                                .build();
                            match work_db.update_work_item_as_actor(
                                &work_item_id_for_event,
                                revert_patch,
                                boss_protocol::LAST_STATUS_ACTOR_ENGINE,
                            ) {
                                Ok(reverted) => item = reverted,
                                Err(err) => tracing::warn!(work_item_id = %work_item_id_for_event, ?err,
                                    "failed to revert status after dispatch refusal"),
                            }
                        }
                        // Revert first, then phrase the refusal: building it may
                        // probe GitHub, and the row must not sit `active` meanwhile.
                        dispatch_failure_response = Some(
                            board_dispatch_refusal(
                                &server_state,
                                &work_db,
                                &work_item_id_for_event,
                                &dispatch_err,
                                dispatch_code,
                                previous_task_status.clone(),
                                board_gesture,
                            )
                            .await,
                        );
                    }
                    // Pin the event's execution_id to the resolved exec id
                    // when dispatch landed, falling back to the work item
                    // id otherwise so the line stays correlatable with
                    // anything the operator can grep for.
                    let exec_for_event = dispatched_execution_id
                        .clone()
                        .unwrap_or_else(|| work_item_id_for_event.clone());
                    // When an ordinary non-board start failed and its status
                    // was reverted above, the surviving status is the previous
                    // one, rather than `active`. Report that so engine-audit /
                    // dispatch-diagnosis do not claim a transition that
                    // did not survive the request.
                    let status_reverted = dispatch_failure_response.is_some();
                    let to_status = if status_reverted {
                        from_status
                            .as_ref()
                            .map(|s| s.as_str().to_owned())
                            .unwrap_or_else(|| "active".to_owned())
                    } else {
                        "active".to_owned()
                    };
                    // `did_dispatch` has always meant "a ready execution row
                    // was created", not "a worker spawned" — the row still
                    // has to clear `drain_ready_queue`. While dispatch is
                    // paused those are very different outcomes, and reading
                    // `did_dispatch: true, reason_if_skipped: null` 41
                    // minutes into a pause is exactly what made the
                    // 2026-08-10 incident look like the pause was being
                    // ignored (mono#2303). Nothing spawned: the row was
                    // queued and held. Say so on the event rather than
                    // leaving the reader to infer it.
                    //
                    // The row is still created deliberately. The pause is
                    // admission-only, so queued work must accumulate and
                    // drain on resume; refusing to enqueue would silently
                    // drop the transition instead of deferring it.
                    //
                    // Any active pause holds this row unconditionally: this
                    // path routes through `execution_kind_for_work_item`,
                    // which never yields `PrReview` (reviews are enqueued by
                    // `request_pr_review`), so the operator pause's review
                    // exemption can never apply here.
                    //
                    // Suppression keys off `claimed_past_pause` — whether
                    // this request actually claimed a row past an active
                    // pause — not `consented_override`, which only records
                    // that a bypass was requested. Reusing an already-live
                    // execution does not claim a row past a pause, so any row
                    // left `ready` and held must still get a
                    // `dispatch_pause_hold` note.
                    let pause_hold = server_state
                        .execution_coordinator
                        .dispatch_pause()
                        .filter(|_| did_dispatch && !claimed_past_pause && !launched_now)
                        .map(|pause| {
                            serde_json::json!({
                                "origin": pause.origin.as_metadata_str(),
                                "reviews_held": pause.reviews_held(),
                                "paused_since_epoch_s": pause.since_epoch_s,
                                "reason": pause.reason,
                                "detail": "execution row queued only — no worker spawns until dispatch resumes",
                            })
                        });
                    let details = serde_json::json!({
                        "from_status": from_status,
                        "to_status": to_status,
                        "did_dispatch": did_dispatch,
                        "reason_if_skipped": skip_reason,
                        "dispatched_execution_id": dispatched_execution_id,
                        "status_reverted": status_reverted,
                        "dispatch_pause_hold": pause_hold,
                    });
                    server_state
                        .dispatch_events
                        .emit(
                            boss_dispatch_events::DispatchEvent::new(
                                boss_dispatch_events::Stage::StatusTransition,
                                if did_dispatch {
                                    boss_dispatch_events::Outcome::Ok
                                } else {
                                    boss_dispatch_events::Outcome::Skipped
                                },
                                exec_for_event,
                            )
                            .with_work_item(work_item_id_for_event)
                            .with_details(details),
                        )
                        .await;
                }
                // If the name or description of an active chore
                // changed, notify the bound worker. The worker may
                // be mid-flight on the old spec; this notice lets it
                // adapt without a human manually sending the update.
                // A failed delivery (worker pane gone, app session not
                // registered) must not roll back the DB update.
                //
                // A mid-turn worker is notified without sending `Escape`, so
                // description/title edits never abort in-flight builds or tool
                // calls: buffering drivers enqueue the notice in their composer
                // (folded at the next tool boundary on Codex, or delivered at
                // the next turn boundary on deferring drivers), parked workers
                // receive it immediately, and drivers that reject mid-turn
                // input keep it durably queued for `dispatch_probe_on_stop`.
                //
                // The notice is queued here, in edit order, on the run's
                // probe queue — the one ordered path every engine message
                // to a worker takes — and only its first delivery
                // opportunity is handed to a background task. An edit
                // made while a notice is still waiting is folded into it,
                // so a burst of edits reaches the worker as one re-read
                // prompt, and a notice never interrupts the worker's
                // reply to an auto-nudge (nor the reverse). See
                // `task_update_notice` and "One ordered path for the
                // engine's own messages" in
                // `tools/boss/docs/worker-liveness-contract.md`.
                if let Some((old_name, old_description)) = previous_spec
                    && let Some(run_id) = active_chore_run_id(&server_state, &item)
                {
                    let (new_name, new_description) = match &item {
                        WorkItem::Task(t) | WorkItem::Chore(t) => (t.name.clone(), t.description.clone()),
                        _ => unreachable!("active_chore_run_id only returns Some for tasks/chores"),
                    };
                    let edit = task_update_notice::TaskEdit {
                        from: task_update_notice::TaskSpec::new(old_name, old_description),
                        to: task_update_notice::TaskSpec::new(new_name, new_description),
                    };
                    if let Some(probe_id) = server_state.queue_task_update_notice(&run_id, edit) {
                        let server_for_notify = server_state.clone();
                        boss_task_scope::spawn(async move {
                            server_for_notify.deliver_task_update_notice(&run_id, &probe_id).await;
                        });
                    }
                }
                // New description text moves no card and no dependency, so
                // it does not owe the product-wide reconcile. An edit that
                // answers a card waiting for its brief also restarts the
                // card, which the status or the blocked reason shows.
                let text_only = description_only
                    && server_state
                        .feature_flags
                        .is_enabled(boss_feature_flags::DESCRIPTION_EDIT_RUNTIME_PUSH_FLAG)
                    && matches!(
                        (&item, &previous_task),
                        (WorkItem::Task(after) | WorkItem::Chore(after), Some(before))
                            if after.status == before.status && after.blocked_reason == before.blocked_reason
                    );
                let item_ids = vec![work_item_id(&item)];
                let reason = "work_item_updated";
                let revision = if text_only {
                    publish_runtime_work_invalidation(
                        &server_state,
                        &session_id,
                        &request_id,
                        topics,
                        reason,
                        Some(product_id),
                        item_ids,
                    )
                    .await
                } else {
                    publish_work_invalidation(
                        &server_state,
                        &session_id,
                        &request_id,
                        topics,
                        reason,
                        Some(product_id),
                        item_ids,
                    )
                    .await
                };
                // Un-park reconciliation (design section 1.5): the database
                // steps are done and the board has been told; leave their trace
                // and run the steps that call GitHub in the background.
                if unparking && let Some(report) = unpark_report {
                    server_state.begin_unpark_reconcile(actor, &id, report).await;
                }
                if let Some(refusal) = dispatch_failure_response {
                    // The status patch was reverted above; answer this
                    // request with a refusal (not the reverted item as a
                    // success) so the client's refusal handler
                    // bounces the optimistic card back instead of the
                    // "dragged it and nothing happened" shape.
                    send_refusal(&sink, &request_id, board_gesture, &id, refusal);
                } else {
                    send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemUpdated { item });
                }
            }
            Err(err) => {
                let refusal = BoardRefusal::from_update_error(&work_db, &id, &err);
                send_refusal(&sink, &request_id, board_gesture, &id, refusal);
            }
        }
    }
}

pub(super) async fn handle_delete_work_item(ctx: Dispatch, req: rpc::DeleteWorkItem) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::DeleteWorkItem { id } = req;
    let id = match server_state.resolve_work_item_id(&id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    // Deleting removes the item's edges, so the other ends are read first. A
    // failed read only costs those boards a refresh.
    let edge_peers = work_db.dependency_peer_item_ids(&id).unwrap_or_else(|err| {
        tracing::warn!(?err, work_item_id = %id, "failed to read dependency peers before delete");
        Vec::new()
    });
    // Worker panes do not descend from `boss_pid`, so `resolve_status_actor`
    // would report them as `human`; classify them as `engine` explicitly.
    let status_actor = if server_state.classify_peer(peer_pid).is_worker() {
        boss_protocol::LAST_STATUS_ACTOR_ENGINE
    } else {
        resolve_status_actor(&server_state, peer_pid)
    };
    let basis = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, "task_deleted").await;
    match work_db.get_work_item(&id) {
        Ok(item) => match work_db.delete_work_item_as_actor_with_basis(&id, status_actor, &basis) {
            Ok(tombstoned_ids) => {
                // If the deleted task/chore (or any revision cascade-
                // deleted alongside it — `delete_work_item` tombstones
                // the whole chain in one transaction) had a live worker,
                // deleting the row must also stop that worker —
                // otherwise the agent keeps running (holding a slot,
                // possibly editing files / opening a PR) for a task
                // that no longer exists. A revision carries its own
                // execution independent of the parent's, so the parent
                // alone is not enough to check — this closes the gap
                // where a live worker on a cascade-deleted revision was
                // never reaped because only the top-level id was ever
                // checked. Cancel each live execution's row so the
                // orphan sweep and reconciler won't re-dispatch it, then
                // release the pane and leased cube workspace. We use
                // `cancel_and_release` rather than `force_stop_execution`
                // because there is no task to demote back to `todo` —
                // the row is already tombstoned. Idempotent: terminal
                // executions return `None` and never reach this branch.
                for tombstoned_id in &tombstoned_ids {
                    let Some(execution_id) = live_execution_for_task_id(&work_db, tombstoned_id) else {
                        continue;
                    };
                    let handler = server_state.completion_handler.clone();
                    let id_for_cancel = tombstoned_id.clone();
                    boss_task_scope::spawn(async move {
                        handler
                            .cancel_and_release(
                                &id_for_cancel,
                                &execution_id,
                                "work item deleted while a worker was active",
                            )
                            .await;
                    });
                }
                let actor = transport_default_created_via(&server_state, &session_id).await;
                boss_engine_runtime::audit::record_event(
                    "work_item_deleted",
                    &serde_json::json!({
                        "work_item_id": &id,
                        "cascade_deleted_ids": tombstoned_ids.iter().filter(|tid| *tid != &id).collect::<Vec<_>>(),
                        "actor": actor,
                        "peer_pid": peer_pid,
                        "reason": "delete_work_item request",
                    }),
                );
                let product_id = item.product_id().to_string();
                let revision = publish_work_invalidation(
                    &server_state,
                    &session_id,
                    &request_id,
                    vec![work_product_topic(&product_id)],
                    "work_item_deleted",
                    Some(product_id),
                    std::iter::once(work_item_id(&item)).chain(edge_peers).collect(),
                )
                .await;
                send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemDeleted { id });
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        },
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_restore_work_item(ctx: Dispatch, req: rpc::RestoreWorkItem) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::RestoreWorkItem { id } = req;
    let id = match server_state.resolve_work_item_id_including_deleted(&id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    let status_actor = if server_state.classify_peer(peer_pid).is_worker() {
        boss_protocol::LAST_STATUS_ACTOR_ENGINE
    } else {
        resolve_status_actor(&server_state, peer_pid)
    };
    let basis = resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, "restore_task").await;
    match work_db.restore_work_item_as_actor_with_basis(&id, status_actor, &basis) {
        Ok(item) => {
            // Restore makes a tombstoned row live again, so the
            // kanban / list consumers need to reload exactly as
            // they would for any other mutation. Reuse the
            // `work_item_updated` invalidation rather than minting
            // a restore-specific topic event.
            let product_id = item.product_id().to_string();
            let revision = publish_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "work_item_updated",
                Some(product_id),
                vec![work_item_id(&item)],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemRestored { item });
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

/// Re-read a few cards of one product without assembling its board: the
/// answer to a runtime-class invalidation. The reply is stamped with the
/// revision read *before* the snapshot, like the tree's, so a write that lands
/// during the read can only make the reply look older than it is.
pub(super) async fn handle_get_work_runtime_patch(ctx: Dispatch, req: rpc::GetWorkRuntimePatch) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetWorkRuntimePatch { product_id, item_ids } = req;
    let snapshot_revision = server_state.current_work_revision();
    match work_db.get_work_runtime_patch(&product_id, &item_ids) {
        Ok(patch) => {
            boss_engine_runtime::board_invalidation_metrics::record_runtime_patch(
                &server_state.metrics,
                patch.items.len(),
            );
            send_response_with_revision(
                &sink,
                &request_id,
                snapshot_revision,
                FrontendEvent::WorkRuntimePatch {
                    product_id,
                    items: patch.items,
                    absent: patch.absent,
                },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub(super) async fn handle_get_work_tree(ctx: Dispatch, req: rpc::GetWorkTree) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        recv_instant,
        decode_ms,
        ..
    } = ctx;
    let rpc::GetWorkTree {
        product_id,
        fetch_seq,
        delta,
        done_sections,
    } = req;

    let done_sections = match done_sections {
        Some(selection) => {
            if let Err(err) = selection.validate() {
                send_work_error(&sink, &request_id, err);
                return;
            }
            Some(selection.canonicalized())
        }
        None => None,
    };
    let board_view_key = serde_json::to_string(&(&product_id, &done_sections)).expect("serializable board view key");

    // Open a population-timing trace for this fetch. The window started at
    // line receipt (`recv_instant`); the decode segment was already timed in
    // the reader loop. The DB call fills the per-query segments; the writer
    // task appends serialize/socket_write/total and flushes.
    let mut trace = boss_metrics::population_timing::PopulationTrace::new(
        product_id.clone(),
        request_id.clone(),
        fetch_seq,
        recv_instant,
    );
    trace.record_plain(boss_metrics::population_timing::segment::DECODE, decode_ms);
    // A cold build reports its stages on the product's work topic as it runs;
    // a warm refresh never starts one, so the sink then sees nothing.
    let (progress_sink, flush_progress) = super::board_progress::topic_progress_sink(&server_state, &product_id);
    trace.set_progress_sink(progress_sink);

    sink.board_reads
        .lock()
        .expect("board reads poisoned")
        .begin(&request_id, board_view_key);
    let started = Instant::now();
    let loaded = server_state.work_tree_loads.load(
        &work_db,
        &server_state.work_revision,
        &server_state.metrics,
        &product_id,
        done_sections.as_ref(),
        &mut trace,
    );
    trace.record_plain(
        boss_metrics::population_timing::segment::SHARED_LOAD_WAIT,
        boss_metrics::population_timing::elapsed_ms(started),
    );
    flush_progress.await;
    let result = loaded.and_then(|loaded| {
        loaded
            .value
            .as_ref()
            .map(|tree| (loaded.sequence, tree.clone()))
            .map_err(Clone::clone)
    });
    match result {
        Ok((sequence, tree)) => {
            let mut reads = sink.board_reads.lock().expect("board reads poisoned");
            let (snapshot_revision, tree) = reads.finish_at(&request_id, sequence, tree);
            trace.set_items(tree.tasks.len() + tree.chores.len());
            let mut cache = sink.work_tree_cache.lock().expect("work tree cache poisoned");
            if delta {
                match cache.update(&tree) {
                    Ok(update) => {
                        trace.mark_enqueued();
                        sink.stash_population_trace(&request_id, trace);
                        send_response_with_revision(
                            &sink,
                            &request_id,
                            snapshot_revision,
                            FrontendEvent::WorkTreeUpdate { update },
                        );
                    }
                    Err(err) => send_work_error(&sink, &request_id, &err),
                }
                return;
            }
            cache.clear();
            // Mark the handoff instant so the writer task can attribute the
            // time this trace spends sitting in the session's writer queue
            // (queue_wait), then stash BEFORE enqueueing: the writer task
            // runs concurrently and must find the trace by `request_id`
            // when it pops this response.
            trace.mark_enqueued();
            sink.stash_population_trace(&request_id, trace);
            send_response_with_revision(
                &sink,
                &request_id,
                snapshot_revision,
                FrontendEvent::WorkTree {
                    product: tree.product,
                    projects: tree.projects,
                    tasks: tree.tasks,
                    chores: tree.chores,
                    task_runtimes: tree.task_runtimes,
                    dependencies: tree.dependencies,
                    ideas: tree.ideas,
                    attention_items: tree.attention_items,
                    attention_groups: tree.attention_groups,
                    attention_members: tree.attention_members,
                    planner_runs: tree.planner_runs,
                    done_sections: tree.done_sections,
                    dependency_refs: tree.dependency_refs,
                    external_dependency_refs: tree.external_dependency_refs,
                },
            );
        }
        Err(err) => {
            sink.board_reads
                .lock()
                .expect("board reads poisoned")
                .cancel(&request_id);
            // Error path: drop the trace (no serialize/write to attribute).
            // A decode failure here (e.g. an out-of-enum `status` column)
            // blanks this product's entire board and kills its dispatch
            // reconciliation until the bad row is fixed — log it loudly so
            // the next occurrence is diagnosable from the trace rather than
            // from a screenshot of the resulting "Work Error" modal.
            tracing::error!(product_id = %product_id, error = %err, "get_work_tree failed: product board unavailable");
            send_work_error(&sink, &request_id, err);
        }
    }
}

pub(super) async fn handle_reveal_work_item(ctx: Dispatch, req: rpc::RevealWorkItem) {
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::RevealWorkItem { id } = req;
    {
        // `bossctl reveal` is a coordinator verb, and the macOS app also
        // sends `RevealWorkItem` when clicking work-item links in the
        // coordinator chat panel so the panel inherits the engine's short-id
        // resolution rules. Admit the registered app session explicitly as
        // well as any caller matching `RpcTier::AppOrBoss`.
        let from_app = coordinator_chat::is_app_session(&server_state, &session_id).await;
        if !from_app && !server_state.authorize_rpc(RpcTier::AppOrBoss, peer_pid) {
            tracing::warn!(
                peer_pid = ?peer_pid,
                id = %id,
                "reveal_work_item rejected: caller not in app/Boss subtree",
            );
            send_response(
                &sink,
                &request_id,
                FrontendEvent::Error {
                    message: "reveal_work_item requires app or Boss authority".to_owned(),
                },
            );
            return;
        }
        // `reveal_work_item` sends an `EngineToAppRequest::RevealWorkItem`
        // round-trip to the registered app session. When the app session
        // itself initiated this request, awaiting inline inside
        // `handle_frontend_connection`'s read loop would block reading the
        // app's own `EngineResponse` until the 8s timeout expires. Detach
        // the round-trip onto a background task so the read loop stays free
        // and the reply still lands on the original `request_id`.
        //
        // Every other caller is answered before the handler returns: the
        // client API closes its reply sink at that point, so a detached
        // reply would be lost.
        let reveal = async move {
            match server_state.reveal_work_item(&id).await {
                Ok(canonical_id) => {
                    tracing::info!(
                        id = %id,
                        canonical_id = %canonical_id,
                        "reveal_work_item: card highlighted",
                    );
                    send_response(&sink, &request_id, FrontendEvent::WorkItemRevealed { id: canonical_id });
                }
                Err(super::pane_ops::RevealItemError::Ambiguous {
                    selector,
                    message,
                    candidates,
                }) => {
                    tracing::info!(
                        id = %id,
                        selector = %selector,
                        candidates = candidates.len(),
                        "reveal_work_item: offering picker"
                    );
                    send_response(
                        &sink,
                        &request_id,
                        FrontendEvent::WorkItemRevealAmbiguous {
                            selector,
                            message,
                            candidates: candidates
                                .into_iter()
                                .map(|c| boss_protocol::WorkItemRevealChoice {
                                    id: c.id,
                                    name: c.name,
                                    product_name: c.product.display_name().to_owned(),
                                    product_slug: c.product.slug,
                                    status: c.status,
                                })
                                .collect(),
                        },
                    );
                }
                Err(err) => {
                    tracing::warn!(?err, id = %id, "reveal_work_item failed");
                    send_response(
                        &sink,
                        &request_id,
                        FrontendEvent::WorkError {
                            message: format!("reveal_work_item: {err}"),
                        },
                    );
                }
            }
        };
        if from_app {
            boss_task_scope::spawn(reveal);
        } else {
            reveal.await;
        }
    }
}

pub(super) async fn handle_create_investigation(ctx: Dispatch, req: rpc::CreateInvestigation) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CreateInvestigation { input } = req;
    let trigger_transport = match input.created_via.as_ref() {
        Some(value) => value.clone(),
        None => transport_default_created_via(&server_state, &session_id).await,
    };
    let provenance = resolve_write_basis(
        &server_state,
        peer_pid,
        &session_id,
        &request_id,
        "rpc:create_investigation",
    )
    .await;
    let created = resolve_write_actor(&server_state, peer_pid, input.priority.as_deref(), None)
        .and_then(|actor| {
            let creation_prov = rpc_creation_provenance(&server_state, peer_pid, actor, &provenance);
            let trigger = direct_request(actor, Some(&trigger_transport));
            work_db.create_investigation_with_creation_provenance(
                input,
                actor,
                Some(&provenance),
                creation_prov.as_ref(),
                trigger,
            )
        })
        .map(WorkItem::Task);
    finish_create_work_item(
        &server_state,
        &sink,
        &session_id,
        &request_id,
        created,
        "investigation_created",
        |err| FrontendEvent::WorkError {
            message: err.to_string(),
        },
    )
    .await;
}

pub(super) async fn handle_create_revision(ctx: Dispatch, req: rpc::CreateRevision) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::CreateRevision { input } = req;
    let trigger_transport = match input.created_via.as_ref() {
        Some(value) => value.clone(),
        None => transport_default_created_via(&server_state, &session_id).await,
    };
    let provenance =
        resolve_write_basis(&server_state, peer_pid, &session_id, &request_id, "rpc:create_revision").await;
    let created = resolve_write_actor(&server_state, peer_pid, input.priority.as_deref(), None)
        .and_then(|actor| {
            let creation_prov = rpc_creation_provenance(&server_state, peer_pid, actor, &provenance);
            let trigger = direct_request(actor, Some(&trigger_transport));
            work_db.create_revision_with_creation_provenance(
                input,
                server_state.pr_state_checker.as_ref(),
                actor,
                Some(&provenance),
                creation_prov.as_ref(),
                trigger,
            )
        })
        .map(WorkItem::Task);
    finish_create_work_item(
        &server_state,
        &sink,
        &session_id,
        &request_id,
        created,
        "revision_created",
        |err| FrontendEvent::WorkError {
            message: err.to_string(),
        },
    )
    .await;
}

/// Set (or clear) a task's per-task doc pointer — operator CLI
/// (`boss task set-doc`) and the manual-override path when the doc
/// detector cannot auto-populate. Independent of `kind`.
pub(super) async fn handle_set_task_doc_pointer(ctx: Dispatch, req: rpc::SetTaskDocPointer) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let rpc::SetTaskDocPointer { input } = req;
    match work_db.set_task_doc(input) {
        Ok(task) => {
            let item = WorkItem::Task(task);
            let product_id = item.product_id().to_string();
            // Only this task's doc pointer columns were written: runtime-class.
            let revision = publish_runtime_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "task_doc_pointer_set",
                Some(product_id),
                vec![work_item_id(&item)],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemUpdated { item });
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;
    use boss_work_db::WorkDbTestCreators;

    #[tokio::test]
    async fn coordinator_rpc_resolves_actor_session_and_creation_response() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(pid);
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("RPC provenance")
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(
            shutdown_tx,
            crate::app::frontend_metrics::test_registry(),
        ));
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("coordinator-session")
            .request_id("create-provenance")
            .peer_pid(pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_chore(
            ctx,
            rpc::CreateChore {
                input: boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Coordinator-created chore")
                    .created_via(boss_protocol::CREATED_VIA_CLI)
                    .autostart(false)
                    .build(),
            },
        )
        .await;
        let response = sink.next().await.unwrap();
        let created = match response.payload {
            FrontendEvent::WorkItemCreated {
                item: WorkItem::Chore(task),
            } => task,
            other => panic!("expected creation response: {other:?}"),
        };
        let prov = created.provenance.as_ref().unwrap();
        assert_eq!(
            prov.creator_kind,
            boss_protocol::WorkProvenanceCreatorKind::CoordinatorChat
        );
        assert_eq!(
            prov.creator_actor.as_deref(),
            Some(boss_protocol::LAST_STATUS_ACTOR_BOSS)
        );
        assert!(prov.sources.iter().any(|source| matches!(source,
            boss_protocol::WorkProvenanceSource::CoordinatorChat {
                session_id: None,
                generation_id: None,
                message_id: None,
                sent_at: None,
                transport: Some(transport),
            } if transport == "terminal")));
        let read = match state.work_db.get_work_item(&created.id).unwrap() {
            WorkItem::Chore(task) => task,
            other => panic!("expected chore: {other:?}"),
        };
        assert_eq!(created.provenance, read.provenance);

        // When a real coordinator session record exists, its spawn token is
        // recorded as the session_id rather than the socket connection id.
        state
            .work_db
            .record_coordinator_tmux_spawn_intent("boss-coordinator", "coord-spawn-42", "claude-opus-4-6", None)
            .unwrap();
        state
            .work_db
            .record_coordinator_tmux_session_created("coord-spawn-42")
            .unwrap();
        let ctx_with_record = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("socket-conn-99")
            .request_id("create-provenance-2")
            .peer_pid(pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_chore(
            ctx_with_record,
            rpc::CreateChore {
                input: boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Coordinator-created chore with session")
                    .created_via(boss_protocol::CREATED_VIA_CLI)
                    .autostart(false)
                    .build(),
            },
        )
        .await;
        let response2 = sink.next().await.unwrap();
        let created2 = match response2.payload {
            FrontendEvent::WorkItemCreated {
                item: WorkItem::Chore(task),
            } => task,
            other => panic!("expected creation response: {other:?}"),
        };
        assert!(
            created2
                .provenance
                .as_ref()
                .unwrap()
                .sources
                .iter()
                .any(|source| matches!(
                    source,
                    boss_protocol::WorkProvenanceSource::CoordinatorChat {
                        session_id: Some(session),
                        message_id: None,
                        sent_at: None,
                        transport: Some(transport),
                        ..
                    } if session == "coord-spawn-42" && transport == "terminal"
                ))
        );
    }

    #[tokio::test]
    async fn human_batch_create_tasks_and_chores_record_human_cli_provenance() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Batch provenance")
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Batch project")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(
            shutdown_tx,
            crate::app::frontend_metrics::test_registry(),
        ));

        let ctx_tasks = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("human-cli-session")
            .request_id("batch-tasks")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_many_tasks(
            ctx_tasks,
            rpc::CreateManyTasks {
                input: boss_protocol::CreateManyTasksInput {
                    items: vec![
                        boss_protocol::CreateTaskInput::builder()
                            .product_id(&product.id)
                            .project_id(&project.id)
                            .name("Batch task one")
                            .created_via(boss_protocol::CREATED_VIA_CLI)
                            .autostart(false)
                            .build(),
                    ],
                },
            },
        )
        .await;
        let response = sink.next().await.unwrap();
        let created_tasks = match response.payload {
            FrontendEvent::WorkItemsCreated { items } => items,
            other => panic!("expected WorkItemsCreated response: {other:?}"),
        };
        assert_eq!(created_tasks.len(), 1);
        let WorkItem::Task(created_task) = &created_tasks[0] else {
            panic!("expected task item");
        };
        let task_prov = created_task.provenance.as_ref().unwrap();
        assert_eq!(
            task_prov.creator_kind,
            boss_protocol::WorkProvenanceCreatorKind::LegacyUnknown
        );
        assert_eq!(
            task_prov.availability,
            boss_protocol::WorkProvenanceAvailability::Unavailable
        );
        assert_eq!(task_prov.summary, "Created from the command line");
        assert!(!task_prov.summary.to_lowercase().contains("you"));
        assert_eq!(
            task_prov.creator_actor.as_deref(),
            Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
        );
        let WorkItem::Task(read_task) = state.work_db.get_work_item(&created_task.id).unwrap() else {
            panic!("expected task on read");
        };
        assert_eq!(created_task.provenance, read_task.provenance);

        let ctx_chores = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("human-cli-session")
            .request_id("batch-chores")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_many_chores(
            ctx_chores,
            rpc::CreateManyChores {
                input: boss_protocol::CreateManyChoresInput {
                    items: vec![
                        boss_protocol::CreateChoreInput::builder()
                            .product_id(&product.id)
                            .name("Batch chore one")
                            .created_via(boss_protocol::CREATED_VIA_CLI)
                            .autostart(false)
                            .build(),
                    ],
                },
            },
        )
        .await;
        let response = sink.next().await.unwrap();
        let created_chores = match response.payload {
            FrontendEvent::WorkItemsCreated { items } => items,
            other => panic!("expected WorkItemsCreated response: {other:?}"),
        };
        assert_eq!(created_chores.len(), 1);
        let WorkItem::Chore(created_chore) = &created_chores[0] else {
            panic!("expected chore item");
        };
        let chore_prov = created_chore.provenance.as_ref().unwrap();
        assert_eq!(
            chore_prov.creator_kind,
            boss_protocol::WorkProvenanceCreatorKind::LegacyUnknown
        );
        assert_eq!(
            chore_prov.availability,
            boss_protocol::WorkProvenanceAvailability::Unavailable
        );
        assert_eq!(chore_prov.summary, "Created from the command line");
        assert!(!chore_prov.summary.to_lowercase().contains("you"));
        assert_eq!(
            chore_prov.creator_actor.as_deref(),
            Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
        );
        let WorkItem::Chore(read_chore) = state.work_db.get_work_item(&created_chore.id).unwrap() else {
            panic!("expected chore on read");
        };
        assert_eq!(created_chore.provenance, read_chore.provenance);
    }

    #[tokio::test]
    async fn unidentified_socket_peer_with_pid_creates_without_you_wording() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Unidentified peer provenance")
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Unidentified project")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let pid = std::process::id() as libc::pid_t;
        assert!(
            !crate::app::process_signals::has_positive_human_cli_evidence(Some(pid)),
            "test process should not present interactive human CLI evidence"
        );
        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(
            shutdown_tx,
            crate::app::frontend_metrics::test_registry(),
        ));
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("unidentified-cli-session")
            .request_id("unidentified-create-task")
            .peer_pid(pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_task(
            ctx,
            rpc::CreateTask {
                input: boss_protocol::CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Created by unidentified process")
                    .created_via(boss_protocol::CREATED_VIA_CLI)
                    .autostart(false)
                    .build(),
            },
        )
        .await;
        let response = sink.next().await.unwrap();
        let WorkItem::Task(created) = (match response.payload {
            FrontendEvent::WorkItemCreated { item } => item,
            other => panic!("expected WorkItemCreated response: {other:?}"),
        }) else {
            panic!("expected task item");
        };
        let prov = created.provenance.as_ref().unwrap();
        assert_eq!(
            prov.creator_kind,
            boss_protocol::WorkProvenanceCreatorKind::LegacyUnknown
        );
        assert_eq!(prov.summary, "Created from the command line");
        assert!(!prov.summary.to_lowercase().contains("you"));
    }

    #[tokio::test]
    async fn person_in_a_terminal_creates_with_you_wording() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Human CLI provenance")
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Human CLI project")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let pid = 10_000;
        let _guard = crate::app::process_signals::HumanCliAncestryGuard::install(pid);
        assert!(crate::app::process_signals::has_positive_human_cli_evidence(Some(pid)));
        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(
            shutdown_tx,
            crate::app::frontend_metrics::test_registry(),
        ));
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("human-cli-session")
            .request_id("human-create-task")
            .peer_pid(pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_task(
            ctx,
            rpc::CreateTask {
                input: boss_protocol::CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Created from a terminal")
                    .created_via(boss_protocol::CREATED_VIA_CLI)
                    .autostart(false)
                    .build(),
            },
        )
        .await;
        let response = sink.next().await.unwrap();
        let WorkItem::Task(created) = (match response.payload {
            FrontendEvent::WorkItemCreated { item } => item,
            other => panic!("expected WorkItemCreated response: {other:?}"),
        }) else {
            panic!("expected task item");
        };
        let prov = created.provenance.as_ref().unwrap();
        assert_eq!(prov.creator_kind, boss_protocol::WorkProvenanceCreatorKind::HumanCli);
        assert_eq!(prov.summary, "You created a task from the command line");
    }

    #[tokio::test]
    async fn worker_peer_create_records_worker_provenance_instead_of_human_cli() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Worker provenance")
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Worker project")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let origin_task = state
            .work_db
            .create_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Origin worker task")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let execution = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(&origin_task.id)
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let pid = std::process::id() as libc::pid_t;
        state.worker_registry.register(pid, execution.id.clone());

        let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(
            shutdown_tx,
            crate::app::frontend_metrics::test_registry(),
        ));
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("worker-cli-session")
            .request_id("worker-create-task")
            .peer_pid(pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_create_task(
            ctx,
            rpc::CreateTask {
                input: boss_protocol::CreateTaskInput::builder()
                    .product_id(&product.id)
                    .project_id(&project.id)
                    .name("Worker-created task")
                    .created_via(boss_protocol::CREATED_VIA_CLI)
                    .autostart(false)
                    .build(),
            },
        )
        .await;
        let response = sink.next().await.unwrap();
        let created = match response.payload {
            FrontendEvent::WorkItemCreated {
                item: WorkItem::Task(task),
            } => task,
            other => panic!("expected WorkItemCreated response: {other:?}"),
        };
        let prov = created.provenance.as_ref().unwrap();
        assert_eq!(prov.creator_kind, boss_protocol::WorkProvenanceCreatorKind::Worker);
        assert_eq!(prov.creator_label, "Worker");
        assert_eq!(prov.creator_actor.as_deref(), Some("worker"));
        assert!(prov.sources.iter().any(|src| matches!(
            src,
            boss_protocol::WorkProvenanceSource::WorkerExecution {
                execution_id,
                work_item_id: Some(item_id),
            } if execution_id == &execution.id && item_id == &origin_task.id
        )));
        assert!(prov.sources.iter().any(|src| matches!(
            src,
            boss_protocol::WorkProvenanceSource::WorkItem { id, .. } if id == &origin_task.id
        )));
        let WorkItem::Task(read) = state.work_db.get_work_item(&created.id).unwrap() else {
            panic!("expected task on read");
        };
        assert_eq!(created.provenance, read.provenance);
    }
}
