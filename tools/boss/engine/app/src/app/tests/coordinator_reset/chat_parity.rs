//! Chat-backend counterparts of the terminal reset tests that guard the
//! connection read loop, lifecycle-lock latency and authorization proofs. The
//! chat route differs (engine prompts through `ChatDelivery` and `ChatService`
//! rather than the tmux inbox), so each guarantee needs its own evidence.
use super::authorization::verify;
use super::chat::{ChatFixture, chat_fixture};
use super::latency::{reset, run_with_audit, stage_gap_ms, stages};
use super::*;
use boss_engine_runtime::coordinator_tmux::chat_delivery::{
    AUTHORIZATION_MARKER_PREFIX, RESET_REQUEST_MARKER_PREFIX, extract_authorization_id, extract_reset_request_id,
};
use boss_engine_runtime::coordinator_tmux::inbox::AUTHORIZATION_CONFIRMATION_TIMEOUT;

fn authorization_prompts(f: &ChatFixture) -> Vec<String> {
    f.host
        .sent_prompts()
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| text.starts_with(AUTHORIZATION_MARKER_PREFIX))
        .collect()
}

fn reset_prompts(f: &ChatFixture) -> Vec<(i64, String)> {
    f.host
        .sent_prompts()
        .into_iter()
        .filter(|(_, text)| text.starts_with(RESET_REQUEST_MARKER_PREFIX))
        .collect()
}

/// Waits for the reset request prompt to reach the host. Other engine prompts
/// (the authorization delivered when the app registers) may precede it.
async fn wait_for_reset_prompt(f: &ChatFixture) -> String {
    let mut finished = std::collections::HashSet::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, text)) = reset_prompts(f).into_iter().next() {
                break text;
            }
            // The reset queues behind an earlier engine prompt's turn; end
            // those turns as the agent would.
            for (id, _) in f.host.sent_prompts() {
                if finished.insert(id) {
                    f.host.finish_prompt(id);
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the reset request must reach the host")
}

async fn wait_for_pending_cleared(state: &Arc<ServerState>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while state
            .coordinator
            .authorization_delivery_pending
            .lock()
            .unwrap()
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the pending authorization delivery must be cleared");
}

/// The reset prompt text and the authorization prompt text built by the engine
/// carry ids the chat extractors recover, so the markers cannot drift from the
/// prompt formats.
#[test]
fn generated_authorization_prompt_round_trips_through_its_id_extractor() {
    use boss_engine_runtime::coordinator_tmux::handoff_write_recipe::HandoffWriteForm;
    for form in [HandoffWriteForm::Stdin, HandoffWriteForm::InlineText] {
        let prompt = coordinator_handoff::authorization_prompt("secret-credential", "delivery-9", form);
        assert!(prompt.starts_with(AUTHORIZATION_MARKER_PREFIX), "{prompt}");
        assert_eq!(extract_authorization_id(&prompt), Some("delivery-9"));
        assert_eq!(extract_reset_request_id(&prompt), None);
        assert!(
            prompt.contains(&format!(
                "`{}` for rolling handoff writes.",
                form.command("secret-credential")
            )),
            "{prompt}"
        );
        assert!(prompt.contains(form.instructions()), "{prompt}");
    }
}

/// A pending chat reset must not stall the connection's read loop: an
/// independent request is answered and the app's reply to an engine-to-app
/// request is routed while the reset still waits for its handoff.
#[tokio::test]
async fn chat_pending_reset_does_not_stall_the_connection_read_loop() {
    let f = chat_fixture(Duration::from_millis(1500), Duration::from_secs(5), false).await;
    let (engine_side, app_side) = tokio::net::UnixStream::pair().unwrap();
    let conn = tokio::spawn(handle_frontend_connection(engine_side, f.state.clone(), None));
    let (read_half, mut writer) = app_side.into_split();
    let mut reader = BufReader::new(read_half);
    send_frame(
        &mut writer,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    read_frame_where(&mut reader, |f| f["payload"]["type"] == "app_session_registered").await;

    let pending = tokio::spawn({
        let state = f.state.clone();
        async move {
            state
                .send_to_app(
                    EngineToAppRequest::DetachWorkerPane(boss_protocol::DetachWorkerPaneInput {
                        run_id: "run-test".into(),
                        slot_id: 1,
                    }),
                    Duration::from_secs(10),
                )
                .await
        }
    });
    let outstanding = read_frame_where(&mut reader, |f| {
        f["payload"]["type"] == "engine_request" && f["payload"]["request"]["kind"] == "detach_worker_pane"
    })
    .await;
    let outstanding_id = outstanding["payload"]["request_id"].as_str().unwrap().to_owned();

    let started = std::time::Instant::now();
    send_frame(&mut writer, "reset-1", serde_json::to_value(reset_request()).unwrap()).await;
    wait_for_reset_prompt(&f).await;
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    assert!(
        f.state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    );

    send_frame(
        &mut writer,
        "version-check",
        serde_json::json!({"type": "get_engine_version"}),
    )
    .await;
    read_frame_where(&mut reader, |f| {
        f["request_id"] == "version-check" && f["payload"]["type"] == "engine_version_result"
    })
    .await;
    send_frame(
        &mut writer,
        "app-reply",
        serde_json::to_value(FrontendRequest::EngineResponse {
            request_id: outstanding_id,
            response: EngineToAppResponse::DetachWorkerPane {
                result: Ok(boss_protocol::DetachWorkerPaneResult {}),
            },
        })
        .unwrap(),
    )
    .await;
    let response = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .expect("the engine response must reach the waiting send_to_app")
        .unwrap();
    assert!(response.is_ok(), "{response:?}");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert!(
        f.state
            .coordinator
            .reset_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
    );

    let reply = read_frame_where(&mut reader, |f| f["request_id"] == "reset-1").await;
    assert_eq!(reply["payload"]["type"], "error");
    let message = reply["payload"]["message"].as_str().unwrap();
    assert!(message.contains("no fresh handoff was written"), "{message}");

    drop(writer);
    let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
    f.state.clear_coordinator_chat_service().await;
}

/// A chat fixture served through the production Unix-stream dispatcher under a
/// token unique to the test, so its audit stages are not mixed with others.
async fn chat_rpc_fixture(
    token: &str,
) -> (
    ChatFixture,
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let f = chat_fixture(Duration::from_millis(500), Duration::from_secs(5), false).await;
    *f.runner.token.lock().unwrap() = token.into();
    f.state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            token,
            "opus",
            None,
            boss_protocol::CoordinatorBackend::Chat,
            (Some(f.generation.id()), None, None),
        )
        .unwrap();
    f.state.work_db.record_coordinator_tmux_session_created(token).unwrap();
    let (engine, app) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(engine, f.state.clone(), None));
    let (read, mut write) = app.into_split();
    let mut read = BufReader::new(read);
    send_frame(
        &mut write,
        "register",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    read_frame_where(&mut read, |f| f["payload"]["type"] == "app_session_registered").await;
    (f, read, write, connection)
}

/// While another lifecycle operation holds the lock, a chat reset reaches
/// delivery, waits a bounded time for the lock, and then delivers; the retired
/// tmux server is never probed on the chat route.
async fn contended_chat_reset(token: &str) {
    let (f, _read, mut write, connection) = chat_rpc_fixture(token).await;
    let guard = f.state.coordinator.tmux_lock.lock().await;
    let start = std::time::Instant::now();
    reset(&mut write, token, false).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !stages(token)
            .iter()
            .any(|e| e["event"] == "coordinator_handoff_delivery_started")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the chat reset must reach delivery while the lock is held");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        reset_prompts(&f).is_empty(),
        "nothing may be delivered while another operation holds the lifecycle lock"
    );
    drop(guard);
    wait_for_reset_prompt(&f).await;
    // Prompt delivery precedes the audit write in the reset handler.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !stages(token)
            .iter()
            .any(|event| event["event"] == "coordinator_handoff_requested")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the delivered reset request must be audited");
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    assert!(
        !f.runner
            .calls()
            .iter()
            .any(|args| args.first().map(String::as_str) == Some("-L")),
        "the retired tmux server must not be probed on the chat route"
    );
    let events = stages(token);
    let acquired = events
        .iter()
        .find(|e| e["event"] == "coordinator_reset_lock_acquired" && e["phase"] == "delivery")
        .expect("delivery lock acquisition must be recorded");
    let waited = acquired["elapsed_ms"].as_u64().unwrap();
    assert!(
        (100..1000).contains(&waited),
        "expected bounded lock contention, waited {waited}ms"
    );
    let gap = stage_gap_ms(
        &events,
        "coordinator_reset_rpc_received",
        "coordinator_handoff_requested",
    );
    assert!(gap < 1000, "rpc_received through handoff_requested was {gap}ms");
    connection.abort();
    f.state.clear_coordinator_chat_service().await;
}

/// A chat reset whose lifecycle lock stays busy gets a bounded RPC error and
/// leaves the session alone, in the delivery phase or the recreation phase.
async fn busy_chat_reset(force: bool, recreation: bool, token: &str) {
    let (f, mut read, mut write, connection) = chat_rpc_fixture(token).await;
    let guard = if recreation {
        None
    } else {
        Some(f.state.coordinator.tmux_lock.lock().await)
    };
    reset(&mut write, token, force).await;
    let guard = if recreation {
        wait_for_reset_prompt(&f).await;
        Some(f.state.coordinator.tmux_lock.lock().await)
    } else {
        guard
    };
    let start = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if frame["request_id"] == token {
                let message = frame["payload"]["message"].as_str().unwrap_or("");
                assert!(
                    !message.contains("Restarting with potentially missing context"),
                    "missing-handoff warning must wait until recreation holds the lock: {message}"
                );
                if message.contains("lifecycle busy") {
                    break frame;
                }
            }
        }
    })
    .await
    .expect("both lock phases must have a bounded RPC error");
    let message = reply["payload"]["message"].as_str().unwrap();
    assert!(
        !message.contains(boss_engine_runtime::coordinator_tmux::reset_handoff::DELIVERY_FAILED_PREFIX),
        "{message}"
    );
    assert!(start.elapsed() < Duration::from_secs(12));
    assert!(
        f.state
            .work_db
            .coordinator_tmux_record()
            .unwrap()
            .is_some_and(|record| record.spawn_token == token),
        "a reset that could not take the lock must leave the session in place"
    );
    assert!(
        stages(token)
            .iter()
            .any(|e| e["event"] == "coordinator_reset_lock_wait_timeout"
                && e["phase"] == if recreation { "recreation" } else { "delivery" })
    );
    drop(guard);
    connection.abort();
    f.state.clear_coordinator_chat_service().await;
}

#[test]
fn chat_reset_under_lock_contention_delivers_within_bounded_latency() {
    run_with_audit(contended_chat_reset("latency-chat-contended"));
}

#[test]
fn forced_chat_reset_under_contention_does_not_offer_force_again() {
    run_with_audit(busy_chat_reset(true, false, "latency-chat-forced-lock"));
}

#[test]
fn chat_reset_recreation_lock_is_bounded() {
    run_with_audit(busy_chat_reset(false, true, "latency-chat-recreation-lock"));
}

/// A confirmation that never arrives drops the credential's proof once the
/// confirmation deadline passes.
#[tokio::test]
async fn chat_confirmation_timeout_withdraws_authorization_proof() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    f.host.hold_prompt_echoes();
    assert!(
        coordinator_handoff::deliver_authorization(f.state.clone(), "test")
            .await
            .requested
    );
    f.host.wait_for_prompt_count(1).await;
    let prompts = authorization_prompts(&f);
    let id = extract_authorization_id(&prompts[0]).unwrap().to_owned();
    assert!(
        verify(&f.state, &id, true).await,
        "proof is valid while delivery is pending"
    );

    tokio::time::pause();
    tokio::time::advance(AUTHORIZATION_CONFIRMATION_TIMEOUT + Duration::from_secs(1)).await;
    wait_for_pending_cleared(&f.state).await;
    tokio::time::resume();

    assert!(!verify(&f.state, &id, true).await);
    f.host.release_prompt_echoes();
    f.state.clear_coordinator_chat_service().await;
}

/// A confirmation that fails (the chat service stops before the prompt is
/// confirmed) drops the credential's proof.
#[tokio::test]
async fn chat_confirmation_failure_withdraws_authorization_proof() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    f.host.hold_prompt_echoes();
    assert!(
        coordinator_handoff::deliver_authorization(f.state.clone(), "test")
            .await
            .requested
    );
    f.host.wait_for_prompt_count(1).await;
    let prompts = authorization_prompts(&f);
    let id = extract_authorization_id(&prompts[0]).unwrap().to_owned();
    assert!(verify(&f.state, &id, true).await);

    f.state.clear_coordinator_chat_service().await;
    wait_for_pending_cleared(&f.state).await;
    assert!(!verify(&f.state, &id, true).await);
}

/// A delivery whose turn never ends (the first turn stays open) stops
/// suppressing `--redeliver` after the coalesce window, and the old credential
/// id no longer verifies.
#[tokio::test]
async fn chat_missed_turn_end_releases_authorization_after_coalesce_window() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    assert!(
        coordinator_handoff::deliver_authorization(f.state.clone(), "test")
            .await
            .requested
    );
    let first = f.host.wait_for_prompt_count(1).await;
    let id = extract_authorization_id(&first[0].1).unwrap().to_owned();
    let token = f.state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f
            .state
            .work_db
            .coordinator_handoff_authorization_delivered_to(&token)
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the echoed prompt must confirm the delivery");
    assert!(verify(&f.state, &id, true).await);

    let coalesced = coordinator_handoff::deliver_authorization(f.state.clone(), "test").await;
    assert!(
        coalesced.requested && coalesced.detail.contains("already pending"),
        "{coalesced:?}"
    );
    assert_eq!(authorization_prompts(&f).len(), 1);

    tokio::time::pause();
    tokio::time::advance(coordinator_handoff::PENDING_COALESCE_WINDOW + Duration::from_secs(1)).await;
    wait_for_pending_cleared(&f.state).await;
    tokio::time::resume();
    assert!(!verify(&f.state, &id, true).await);

    assert!(
        coordinator_handoff::deliver_authorization(f.state.clone(), "test")
            .await
            .requested
    );
    // The earlier turn is still open, so the replacement prompt is queued
    // behind it; its proof is already valid and the old one is not.
    f.host.finish_prompt(first[0].0);
    let both = f.host.wait_for_prompt_count(2).await;
    let new_id = extract_authorization_id(&both[1].1).unwrap().to_owned();
    assert_ne!(new_id, id);
    assert!(verify(&f.state, &new_id, true).await);
    assert!(!verify(&f.state, &id, true).await);
    f.state.clear_coordinator_chat_service().await;
}

/// Proof is scoped to its purpose and to the coordinator generation it was
/// delivered to: a reset-purpose check and a replaced session both reject it,
/// and the earlier delivery's turn ending must not clear the replacement's.
#[tokio::test]
async fn chat_authorization_proof_rejects_reset_purpose_and_replaced_generation() {
    let f = chat_fixture(Duration::from_secs(30), Duration::from_secs(5), false).await;
    assert!(
        coordinator_handoff::deliver_authorization(f.state.clone(), "test")
            .await
            .requested
    );
    let first = f.host.wait_for_prompt_count(1).await;
    let id = extract_authorization_id(&first[0].1).unwrap().to_owned();
    let token = f.state.work_db.coordinator_tmux_record().unwrap().unwrap().spawn_token;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f
            .state
            .work_db
            .coordinator_handoff_authorization_delivered_to(&token)
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the echoed prompt must confirm the delivery");
    assert!(verify(&f.state, &id, true).await);
    assert!(
        !verify(&f.state, &id, false).await,
        "an authorization id is not a reset id"
    );

    f.state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "replacement",
            "opus",
            None,
            boss_protocol::CoordinatorBackend::Chat,
            (Some(f.generation.id()), None, None),
        )
        .unwrap();
    assert!(
        !verify(&f.state, &id, true).await,
        "a replaced session must not honor the old id"
    );

    assert!(
        coordinator_handoff::deliver_authorization(f.state.clone(), "test")
            .await
            .requested
    );
    f.host.finish_prompt(first[0].0);
    let both = f.host.wait_for_prompt_count(2).await;
    let replacement_id = extract_authorization_id(&both[1].1).unwrap().to_owned();
    tokio::task::yield_now().await;
    assert!(!verify(&f.state, &id, true).await);
    assert!(verify(&f.state, &replacement_id, true).await);
    f.state.clear_coordinator_chat_service().await;
}
