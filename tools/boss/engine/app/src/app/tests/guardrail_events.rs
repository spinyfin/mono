use super::*;

use boss_protocol::{ProposalKind, WorkerProposal};
use boss_work_db::{DurableWaitState, ExecutionGuardrailEventKind, wait_expired_event_key};
use serde_json::json;

async fn call_handler(state: &Arc<ServerState>, peer_pid: Option<libc::pid_t>, req: FrontendRequest) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-guardrail-test")
        .request_id("req-guardrail")
        .maybe_peer_pid(peer_pid)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    let handler = async {
        match req {
            r @ FrontendRequest::SubmitProposal { .. } => super::super::proposals::handle_submit_proposal(ctx, r).await,
            r @ FrontendRequest::CancelExecution { .. } => {
                super::super::executions::handle_cancel_execution(ctx, r).await
            }
            other => panic!("unsupported test request: {other:?}"),
        }
    };
    tokio::pin!(handler);
    let (response, handler_finished) = tokio::select! {
        response = sink.next() => (response.expect("handler must send a response"), false),
        _ = &mut handler => (sink.next().await.expect("handler must send a response"), true),
    };
    sink.complete_response_delivery(response.request_id.as_deref(), true);
    if !handler_finished {
        handler.await;
    }
    sink.close();
    response.payload
}

async fn submit_wait_proposal(
    state: &Arc<ServerState>,
    peer_pid: libc::pid_t,
    execution_id: &str,
    duration_secs: u64,
    reason: &str,
    key: &str,
) -> WorkerProposal {
    let reply = call_handler(
        state,
        Some(peer_pid),
        FrontendRequest::SubmitProposal {
            run_id: execution_id.to_owned(),
            kind: ProposalKind::Wait,
            payload: json!({
                "duration_secs": duration_secs,
                "reason": reason,
            }),
            idempotency_key: Some(key.to_owned()),
        },
    )
    .await;
    match reply {
        FrontendEvent::ProposalSubmitted { proposal, .. } => proposal,
        other => panic!("expected ProposalSubmitted, got {other:?}"),
    }
}

fn seed_worker(state: &Arc<ServerState>, name: &str) -> (String, libc::pid_t) {
    let db = &state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, name);
    let exec = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id);
    db.start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
        .unwrap();
    let peer_pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(peer_pid, exec.id.clone());
    (exec.id, peer_pid)
}

#[tokio::test]
async fn wait_proposal_persists_durable_wait_renewal_and_single_expiry_on_repeated_polls() {
    let (state, _dir) = test_server_state();
    let (exec_id, peer_pid) = seed_worker(&state, "wait proposal lifecycle");

    let p1 = submit_wait_proposal(&state, peer_pid, &exec_id, 120, "compile", "k1").await;
    let waits = state.work_db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].generation, 1);
    assert_eq!(waits[0].proposal_id.as_deref(), Some(p1.id.as_str()));
    assert_eq!(waits[0].state, DurableWaitState::Active);

    // Renew before gen 1 expires.
    let p2 = submit_wait_proposal(&state, peer_pid, &exec_id, 180, "still compiling", "k2").await;
    let waits = state.work_db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits.len(), 2);
    assert_eq!(waits[0].state, DurableWaitState::Renewed);
    assert_eq!(waits[0].superseded_by_generation, Some(2));
    assert_eq!(waits[1].generation, 2);
    assert_eq!(waits[1].proposal_id.as_deref(), Some(p2.id.as_str()));
    assert_eq!(waits[1].state, DurableWaitState::Active);
    assert!(
        state
            .work_db
            .list_execution_guardrail_events(&exec_id)
            .unwrap()
            .is_empty()
    );

    // Repeated polls after gen 2's deadline record exactly one wait_expired event.
    let deadline = waits[1].expires_at;
    let first_observed = deadline + 25;
    assert!(state.wait_registry.active(&exec_id, first_observed).is_none());
    assert!(state.wait_registry.active(&exec_id, first_observed + 10).is_none());
    assert_eq!(
        boss_engine_runtime::guardrail_reconcile::run_one_pass(&state.work_db, first_observed + 60),
        boss_engine_runtime::guardrail_reconcile::GuardrailReconcileOutcome::default()
    );

    let events = state.work_db.list_execution_guardrail_events(&exec_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::WaitExpired);
    assert_eq!(events[0].event_key, wait_expired_event_key(&exec_id, 2));
    assert_eq!(events[0].wait_generation, Some(2));
    assert_eq!(events[0].occurred_at, deadline);
    assert_eq!(events[0].observed_at, first_observed);
}

#[tokio::test]
async fn cancel_execution_cancels_active_wait_without_emitting_expiry() {
    let (state, _dir) = test_server_state();
    let (exec_id, peer_pid) = seed_worker(&state, "cancel wait");

    submit_wait_proposal(&state, peer_pid, &exec_id, 600, "waiting", "k-cancel").await;
    let waits_before = state.work_db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits_before.len(), 1);
    let original_deadline = waits_before[0].expires_at;

    let reply = call_handler(
        &state,
        None,
        FrontendRequest::CancelExecution {
            execution_id: exec_id.clone(),
            reason: Some("stopped by test".to_owned()),
            queued_only: false,
        },
    )
    .await;
    assert!(matches!(reply, FrontendEvent::ExecutionCancelled { .. }));

    // Neither active polls nor reconciliation far past the original deadline may emit wait_expired.
    assert!(state.wait_registry.active(&exec_id, original_deadline + 500).is_none());
    assert_eq!(
        boss_engine_runtime::guardrail_reconcile::reconcile_on_startup(&state.work_db, original_deadline + 500),
        boss_engine_runtime::guardrail_reconcile::GuardrailReconcileOutcome::default()
    );
    assert!(
        state
            .work_db
            .list_execution_guardrail_events(&exec_id)
            .unwrap()
            .is_empty()
    );

    let waits_after = state.work_db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits_after[0].state, DurableWaitState::Cancelled);
    assert_eq!(waits_after[0].end_reason.as_deref(), Some("execution_cancelled"));
}

#[tokio::test]
async fn restart_reconciles_overdue_wait_submitted_through_proposal_handler() {
    let (state, dir) = test_server_state();
    let db_path = state.work_db.path().to_path_buf();
    let (exec_id, peer_pid) = seed_worker(&state, "restart wait");

    submit_wait_proposal(&state, peer_pid, &exec_id, 60, "pre-restart wait", "k-restart").await;
    let wait_before = state
        .work_db
        .list_durable_waits_for_execution(&exec_id)
        .unwrap()
        .pop()
        .unwrap();
    drop(state);

    // Reopen DB into a brand-new ServerState to model engine restart.
    let reopened_db = boss_work_db::test_support::open_with_cached_schema(db_path).unwrap();
    let (restarted, _dir2) = test_server_state_with_overrides(ServerStateOverrides {
        work_db: Some(reopened_db),
        ..Default::default()
    });
    let observed = wait_before.expires_at + 45;
    let outcome = boss_engine_runtime::guardrail_reconcile::reconcile_on_startup(&restarted.work_db, observed);
    assert_eq!(
        outcome,
        boss_engine_runtime::guardrail_reconcile::GuardrailReconcileOutcome {
            expired_waits: 1,
            cancelled_terminal_waits: 0,
        }
    );
    assert_eq!(
        boss_engine_runtime::guardrail_reconcile::reconcile_on_startup(&restarted.work_db, observed + 60),
        boss_engine_runtime::guardrail_reconcile::GuardrailReconcileOutcome::default()
    );

    let events = restarted.work_db.list_execution_guardrail_events(&exec_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_kind, ExecutionGuardrailEventKind::WaitExpired);
    assert_eq!(events[0].wait_id.as_deref(), Some(wait_before.id.as_str()));
    assert_eq!(events[0].occurred_at, wait_before.expires_at);
    assert_eq!(events[0].observed_at, observed);
    drop(dir);
}

#[tokio::test]
async fn server_state_stale_reaper_reports_unconfirmed_pane_teardown_separately() {
    use boss_engine_runtime::stale_worker_sweep::{StaleReapCleanupOutcome, StaleWorkerReaper};

    let (state, _dir) = test_server_state();
    let (exec_id, _peer_pid) = seed_worker(&state, "unconfirmed teardown");

    let outcome = StaleWorkerReaper::reap_worker_with_outcome(state.as_ref(), &exec_id).await;
    assert_eq!(
        outcome,
        StaleReapCleanupOutcome::Failed {
            detail: "pane_teardown_unconfirmed".to_owned(),
        }
    );
}

#[tokio::test]
async fn failed_wait_insert_rolls_back_acceptance_and_retry_supersedes_before_expiry() {
    let (state, _dir) = test_server_state();
    let (exec_id, peer_pid) = seed_worker(&state, "retry wait persistence");
    let conn = rusqlite::Connection::open(state.work_db.path()).unwrap();
    for (key, duration, expected_count) in [("initial", 120, 1), ("renewal", 180, 2)] {
        conn.execute_batch("CREATE TRIGGER reject_wait BEFORE INSERT ON execution_declared_waits BEGIN SELECT RAISE(ABORT, 'injected wait storage failure'); END;").unwrap();
        let reply = call_handler(
            &state,
            Some(peer_pid),
            FrontendRequest::SubmitProposal {
                run_id: exec_id.clone(),
                kind: ProposalKind::Wait,
                payload: json!({"duration_secs": duration, "reason": "compile"}),
                idempotency_key: Some(key.to_owned()),
            },
        )
        .await;
        assert!(!matches!(reply, FrontendEvent::ProposalSubmitted { .. }), "{reply:?}");
        assert!(
            state
                .work_db
                .find_worker_proposal_by_idempotency_key(&exec_id, key)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            state.work_db.list_durable_waits_for_execution(&exec_id).unwrap().len(),
            expected_count - 1
        );
        conn.execute_batch("DROP TRIGGER reject_wait").unwrap();
        let accepted = submit_wait_proposal(&state, peer_pid, &exec_id, duration, "compile", key).await;
        let replay = submit_wait_proposal(&state, peer_pid, &exec_id, duration, "compile", key).await;
        assert_eq!(accepted.id, replay.id);
        assert_eq!(
            state.work_db.list_durable_waits_for_execution(&exec_id).unwrap().len(),
            expected_count
        );
    }
    let waits = state.work_db.list_durable_waits_for_execution(&exec_id).unwrap();
    assert_eq!(waits[0].state, DurableWaitState::Renewed);
    assert_eq!(waits[0].superseded_by_generation, Some(2));
    assert_eq!(state.wait_registry.total_granted_secs(&exec_id), 300);
    // Startup reconciliation is independent of the in-memory registry.
    let observed = waits[1].expires_at + 1;
    assert_eq!(
        state.work_db.reconcile_durable_waits(observed).unwrap().expired_waits,
        1
    );
    let events = state.work_db.list_execution_guardrail_events(&exec_id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].wait_generation, Some(2));
}
