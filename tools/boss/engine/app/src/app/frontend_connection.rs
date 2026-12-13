//! Frontend Unix socket connection lifecycle and request dispatch loop.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use boss_protocol::{FrontendEvent, FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::oneshot;

use super::session_end::{SessionEndReason, peer_tier};
use super::{
    Dispatch, ServerState, SessionSink, board_progress, coordinator_handoff, dispatch, frontend_metrics,
    read_admission, sanitize_event_for_worker, send_push, send_response, variant_name,
};

#[cfg(test)]
pub(super) async fn handle_frontend_connection(
    stream: UnixStream,
    server_state: Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
) -> Result<()> {
    let peer_process = super::session_end::peer_process_name(peer_pid);
    handle_frontend_connection_named(stream, server_state, peer_pid, peer_process).await
}

/// Like [`handle_frontend_connection`], with the peer's process name already
/// resolved by the caller. The accept loop resolves it immediately beside the
/// pid so a short-lived peer is still attributable.
pub(super) async fn handle_frontend_connection_named(
    stream: UnixStream,
    server_state: Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    peer_process: Option<String>,
) -> Result<()> {
    serve_frontend_connection(stream, server_state, peer_pid, peer_process)
        .await
        .1
}

/// Serve one frontend connection to completion, returning why the session
/// ended alongside the outcome of the read loop.
pub(super) async fn serve_frontend_connection(
    stream: UnixStream,
    server_state: Arc<ServerState>,
    peer_pid: Option<libc::pid_t>,
    peer_process: Option<String>,
) -> (SessionEndReason, Result<()>) {
    let connected_at = Instant::now();
    let work_db = server_state.work_db.clone();
    let session_id = server_state.allocate_session_id();

    // Classify the peer once, here, rather than per request. The `boss` CLI
    // opens a connection per invocation so this is still per-command for
    // workers, while the macOS app — which holds one connection for its
    // lifetime and sends thousands of requests over it — pays a single
    // ancestry walk instead of one per frame. Registration happens at
    // spawn (`spawn_flow.rs` registers the real tmux-reported shell pid
    // synchronously), before the pane's first `boss` call, so a call
    // racing that window is the rare case this classifies as `Other` and
    // keeps `User` tier — the same fail-open direction `PeerClass::Other`
    // documents for broken lineage.
    let peer_class = server_state.classify_peer(peer_pid);
    // Every frontend client logs here, not just the app: each `boss` CLI
    // invocation is its own connection. The peer's pid, process name and
    // tier are what tell a CLI burst apart from an app reconnect loop.
    let tier = peer_tier(&peer_class);
    tracing::info!(
        session_id = %session_id,
        peer_pid = ?peer_pid,
        peer_process = peer_process.as_deref().unwrap_or("<unknown>"),
        peer_tier = tier,
        "frontend connected",
    );
    if let Some(run_id) = peer_class.worker_run_id() {
        tracing::debug!(
            session_id = %session_id,
            peer_pid = ?peer_pid,
            run_id = %run_id,
            tier = if peer_class.is_progression() { "progression" } else { "worker" },
            "frontend connection classified as an agent tier",
        );
    }
    let peer_is_worker = peer_class.is_worker();
    let peer_is_progression = peer_class.is_progression();
    let connection_reads = server_state.read_admission.connection();
    let connection_live_reads = server_state.live_read_admission.connection();

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half).lines();

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let sink = Arc::new(SessionSink::new(shutdown_tx, server_state.metrics.clone()));
    server_state
        .topic_broker
        .register_session(&session_id, sink.clone())
        .await;
    let _ = sink.enqueue(FrontendEventEnvelope::push(FrontendEvent::Hello {
        session_id: session_id.clone(),
    }));

    let writer_sink = sink.clone();
    // Read per event rather than snapshotted at connect, so flipping
    // `worker_rpc_tier` takes effect on connections that are already open —
    // the same evaluation point the verb gate uses. Without this, killing the
    // flag would leave every live worker session still sanitized until it
    // reconnected, which is not what a kill switch means.
    let writer_flags = server_state.feature_flags.clone();
    let writer_session_id = session_id.clone();
    let writer_task = boss_task_scope::spawn(async move {
        while let Some(mut event) = writer_sink.next().await {
            // The exposure boundary's single write choke point. Every frame
            // leaving a worker-classified connection passes through here —
            // request responses and topic pushes alike — so no handler has
            // to remember to sanitize, and a verb added later cannot leak a
            // `transcript_path` by forgetting to. Non-worker connections
            // short-circuit on `peer_is_worker`, so the app pays nothing but
            // a bool test per frame.
            if peer_is_progression || (peer_is_worker && writer_flags.is_enabled("worker_rpc_tier")) {
                event.payload = sanitize_event_for_worker(event.payload);
            }

            // If this response has a stashed population-timing trace, complete
            // it here: the serialize and socket-write costs live on this task,
            // not the handler's. `None` for every non-population event.
            let mut trace = event
                .request_id
                .as_deref()
                .and_then(|rid| writer_sink.take_population_trace(rid));
            if let Some(t) = trace.as_mut() {
                t.record_queue_wait();
            }

            if board_progress::write_stage(
                &writer_sink,
                &mut write_half,
                &writer_session_id,
                trace.as_ref(),
                boss_metrics::population_timing::segment::SERIALIZE,
            )
            .await
            .is_err()
            {
                writer_sink.complete_response_delivery(event.request_id.as_deref(), false);
                break;
            }

            let serialize_start = Instant::now();
            let line = match serde_json::to_string(&event) {
                Ok(line) => line,
                Err(err) => {
                    tracing::error!(?err, "failed to serialize frontend event");
                    writer_sink.complete_response_delivery(event.request_id.as_deref(), false);
                    continue;
                }
            };
            if let Some(t) = trace.as_mut() {
                t.record_serialize(boss_metrics::population_timing::elapsed_ms(serialize_start), line.len());
            }

            if board_progress::write_stage(
                &writer_sink,
                &mut write_half,
                &writer_session_id,
                trace.as_ref(),
                boss_metrics::population_timing::segment::SOCKET_WRITE,
            )
            .await
            .is_err()
            {
                writer_sink.complete_response_delivery(event.request_id.as_deref(), false);
                break;
            }

            let write_start = Instant::now();
            let write_failed = writer_sink
                .write_frame(&mut write_half, &line, &writer_session_id)
                .await
                .is_err();
            if matches!(&event.payload, FrontendEvent::MergeWhenReadyAccepted { .. }) {
                tracing::info!(request_id = ?event.request_id, elapsed_ms = write_start.elapsed().as_secs_f64() * 1000.0, write_failed, "merge acknowledgement socket write completed");
            }

            if let Some(mut t) = trace {
                t.record_plain(
                    boss_metrics::population_timing::segment::SOCKET_WRITE,
                    boss_metrics::population_timing::elapsed_ms(write_start),
                );
                let total_ms = t.elapsed_ms();
                t.record_plain(boss_metrics::population_timing::segment::TOTAL, total_ms);
                t.finish_progress();
                t.log_if_slow();
                if let Some(log) = boss_metrics::population_timing::global() {
                    t.flush(log);
                }
            }

            writer_sink.complete_response_delivery(event.request_id.as_deref(), !write_failed);
            if write_failed {
                break;
            }
        }
        // Make sure the reader loop wakes if we exited from a write failure
        // rather than an explicit shutdown. A write failure already recorded
        // its own reason; this only names the exit when nothing else did.
        writer_sink.shutdown_with_reason(SessionEndReason::WriterStopped);
    });

    // Ordered CI-wait handlers run off the read loop so a disconnect is
    // observed promptly, but their wait-hold cleanup must still finish as
    // part of this connection's teardown.
    let mut ordered_wait_handlers: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    // Every exit from the read loop — EOF, peer disconnect, or a genuine
    // read failure — must reach the teardown below: skipping it would leave
    // the session registered with the broker (and, for the app, as the live
    // app session) with nobody left to drain it.
    let mut read_failure: Option<anyhow::Error> = None;
    let mut requests: u64 = 0;
    let end_reason = loop {
        let line_result = tokio::select! {
            _ = &mut shutdown_rx => {
                break sink.shutdown_reason().unwrap_or(SessionEndReason::WriterStopped);
            }
            // Stop reading requests while the outbound lane is nearly full so
            // replies are never evicted for a client that is not draining.
            line = async {
                sink.wait_for_response_headroom(read_admission::reply_headroom(
                    &server_state.read_admission,
                    &server_state.live_read_admission,
                )).await;
                reader.next_line().await
            } => line,
        };
        let line = match line_result {
            Ok(Some(line)) => line,
            Ok(None) => break SessionEndReason::PeerClosed,
            Err(error) => {
                let reason = SessionEndReason::from_read_error(&error);
                if reason == SessionEndReason::PeerReset {
                    tracing::info!(session_id = %session_id, %error, "peer closed the socket with frames unread; ending session");
                } else {
                    read_failure = Some(anyhow::Error::new(error).context("socket read failed"));
                }
                break reason;
            }
        };
        // Population-timing window opens at line receipt, before decode, so
        // engine-side segments sum to ~the app-observed request duration.
        let recv_instant = Instant::now();
        if line.trim().is_empty() {
            continue;
        }

        let decode_start = Instant::now();
        let envelope: FrontendRequestEnvelope = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(err) => {
                send_push(
                    &sink,
                    FrontendEvent::Error {
                        message: format!("invalid request payload: {err}"),
                    },
                );
                continue;
            }
        };
        let decode_ms = boss_metrics::population_timing::elapsed_ms(decode_start);
        requests += 1;
        let request_id = envelope.request_id.clone();
        let request = envelope.payload;
        if let FrontendRequest::MergeWhenReady { work_item_id, .. } = &request {
            tracing::info!(%request_id, %work_item_id, decode_ms, "merge request socket received");
        }
        let verb = variant_name(&request);
        frontend_metrics::record_request(&server_state.metrics, &verb);
        if let FrontendRequest::RecreateCoordinator {
            expected_spawn_token, ..
        } = &request
        {
            boss_engine_runtime::audit::record_event(
                "coordinator_reset_rpc_received",
                &serde_json::json!({
                    "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms(),
                    "request_id": request_id, "spawn_token": expected_spawn_token,
                }),
            );
        }

        // The worker verb gate, ahead of dispatch: a refused verb never
        // reaches its handler, so there is no path by which a partially
        // applied mutation escapes. One gate rather than 171 per-handler
        // checks — the policy itself is an exhaustive match, so a verb added
        // later cannot slip through unclassified.
        let row_scope_denial = server_state.worker_row_scope_denial(&peer_class, &request);
        if let Some(denial) = server_state
            .worker_tier_denial_for_peer(&peer_class, peer_pid, &request)
            .or(row_scope_denial)
            .or_else(|| server_state.coordinator_denial(&peer_class, peer_pid, &request))
        {
            let handoff_authorization = match &request {
                FrontendRequest::SetCoordinatorHandoff { authorization, .. } => Some(authorization.as_str()),
                FrontendRequest::GetCoordinatorHandoff { .. }
                | FrontendRequest::VerifyCoordinatorResetRequest { .. } => Some(""),
                _ => None,
            };
            if let Some(authorization) = handoff_authorization {
                let expected = server_state.work_db.coordinator_handoff_authorization().ok().flatten();
                let caller = coordinator_handoff::rejected_caller(
                    peer_pid,
                    expected.as_deref().unwrap_or_default(),
                    authorization,
                );
                boss_engine_runtime::audit::record_event(
                    "coordinator_handoff_rejected",
                    &serde_json::json!({
                        "pid": peer_pid, "caller": caller, "reason": "worker-tier denial",
                        "run_id": peer_class.worker_run_id(),
                    }),
                );
            }
            tracing::warn!(
                session_id = %session_id,
                run_id = peer_class.worker_run_id().unwrap_or("<unresolved>"),
                verb = %denial.verb,
                reason = %denial.reason,
                "worker-tier RPC denied",
            );
            let _ = sink.enqueue(FrontendEventEnvelope::response(
                request_id.clone(),
                FrontendEvent::WorkerTierDenied { denial },
            ));
            continue;
        }

        let lane = read_admission::read_lane(&request);
        let bulk_read = lane == read_admission::ReadLane::Bulk;
        let read_lane = match lane {
            read_admission::ReadLane::Bulk => Some((&server_state.read_admission, &connection_reads)),
            read_admission::ReadLane::Live => Some((&server_state.live_read_admission, &connection_live_reads)),
            read_admission::ReadLane::Ordered => None,
        };
        let waiting_read = if let Some((admission, connection)) = read_lane {
            match admission.enqueue_as(
                connection,
                Some(read_admission::Identity {
                    session: &session_id,
                    request: &request_id,
                    verb: &verb,
                }),
            ) {
                Ok(waiting) => Some(waiting.identify(&session_id, &request_id, verb, read_admission::key_id(&request))),
                Err(message) => {
                    tracing::warn!(%session_id, %request_id, ?lane, "read RPC rejected: queue full");
                    send_response(
                        &sink,
                        &request_id,
                        FrontendEvent::Error {
                            message: message.into(),
                        },
                    );
                    continue;
                }
            }
        } else {
            None
        };
        let ctx = Dispatch::builder()
            .server_state(server_state.clone())
            .work_db(work_db.clone())
            .sink(sink.clone())
            .session_id(session_id.clone())
            .request_id(request_id.clone())
            .maybe_peer_pid(peer_pid)
            .recv_instant(recv_instant)
            .decode_ms(decode_ms)
            .build();
        // Construct the dispatch future on the heap. Calling the async fn
        // here would leave its state machine in this connection's poll
        // frame, which grows with every `FrontendRequest` variant and has
        // overflowed Linux CI's thread (`control_verbs_test`, then
        // `held_answer_agent_diagnosed_launch_command_starts_it`).
        let spawn_ordered_wait = matches!(
            &request,
            FrontendRequest::GetPrChecks { wait: true, .. }
                | FrontendRequest::GetPrChecks {
                    timeout_secs: Some(_),
                    ..
                }
        );
        let dispatch_fut =
            boss_engine_utils::heap_future::on_heap(|| dispatch::dispatch_request(ctx, request, bulk_read));
        if let Some(waiting) = waiting_read {
            let sink = sink.clone();
            let session_id = session_id.clone();
            boss_task_scope::spawn(async move {
                match waiting.acquire().await {
                    Ok(permits) => {
                        // Synchronous SQLite work must not occupy the async
                        // runtime threads that serve writes and live status.
                        // Keep permits inside the blocking job even if its
                        // client disconnects; cancellation cannot inflate capacity.
                        let result = boss_task_scope::spawn_blocking_future(async move {
                            permits.started();
                            let _permits = permits;
                            dispatch_fut.await;
                        })
                        .await;
                        if let Err(err) = result {
                            tracing::error!(?err, %session_id, "read RPC handler failed");
                            send_response(
                                &sink,
                                &request_id,
                                FrontendEvent::Error {
                                    message: "read RPC handler failed".into(),
                                },
                            );
                        }
                    }
                    Err(rejected) => {
                        tracing::warn!(%session_id, %request_id, ?lane, wait_ms = recv_instant.elapsed().as_millis() as u64, "read RPC rejected: admission deadline expired");
                        send_response(
                            &sink,
                            &request_id,
                            FrontendEvent::Error {
                                message: rejected.message().into(),
                            },
                        );
                        // Only now may the queue slot go back: the reader's
                        // headroom gate counted this reply through it.
                        drop(rejected);
                    }
                }
            });
        } else if spawn_ordered_wait {
            // Awaited Ordered handlers block the read loop, so a killed CLI
            // cannot be observed until the wait times out. Spawn the wait so
            // peer EOF closes the sink and the handler reports cancelled.
            // Keep the handle so teardown can await the hold's release.
            // Reap completed handlers so a long-lived app connection does
            // not retain one handle per historical CI wait.
            ordered_wait_handlers.retain(|handler| !handler.is_finished());
            ordered_wait_handlers.push(boss_task_scope::spawn(dispatch_fut));
        } else {
            dispatch_fut.await;
        }
    };

    // One line per session end, carrying the same peer identity as the
    // connect line so the pair can be joined on `session_id`.
    tracing::info!(
        session_id = %session_id,
        peer_pid = ?peer_pid,
        peer_process = peer_process.as_deref().unwrap_or("<unknown>"),
        peer_tier = tier,
        reason = end_reason.as_str(),
        engine_initiated = end_reason.engine_initiated(),
        duration_ms = connected_at.elapsed().as_millis() as u64,
        requests,
        "frontend disconnected",
    );
    let dropped_topics = server_state.topic_broker.remove_session(&session_id).await;
    // A disconnected viewer must not keep a remote pane capture alive. A
    // session that never watched a pane is not worth waking anyone for.
    if dropped_topics
        .iter()
        .any(|topic| boss_protocol::pane_capture_topic_run(topic).is_some())
    {
        server_state.pane.viewers.viewers_may_have_left().await;
    }
    // Clears the app-session registration iff this was the app (logged there).
    server_state.drop_app_session_if_matches(&session_id).await;
    sink.close();
    // Ordered CI-wait handlers observe the closed sink and release their
    // nudge holds. Awaiting them here keeps connection teardown from
    // reporting completion while a hold is still registered.
    for handler in ordered_wait_handlers {
        let _ = handler.await;
    }
    let _ = writer_task.await;
    (end_reason, read_failure.map_or(Ok(()), Err))
}
