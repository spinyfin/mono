//! Two-live-session integration tests for deferred sibling handoff deltas.
//!
//! Verifies that writing `coordinator.handoff` from one live coordinator
//! session never starts a turn in another, collapses multiple writes into a
//! single bounded diff carried on the sibling's next real operator input, stays
//! invisible in chat items and intent logs, preserves CAS conflict protection,
//! and survives an engine restart between write and delivery.

use std::sync::Arc;
use std::time::Duration;

use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
    read_intent_file_if_exists,
};
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
use boss_protocol::{
    CoordinatorBackend, CoordinatorChatItemKind, CoordinatorChatOperation, CoordinatorHandoffView, FrontendEvent,
    FrontendRequest,
};

use super::*;

struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LiveSession {
    #[builder(field)]
    _pid_child: Option<KillOnDrop>,
    instance_id: String,
    spawn_token: String,
    generation_id: String,
    store_root: std::path::PathBuf,
    intent_path: std::path::PathBuf,
    host: MockHost,
    service: ChatService,
    peer_pid: libc::pid_t,
}

async fn wait_live(service: &ChatService) {
    let mut status = service.status();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(*status.borrow_and_update(), ConnectionStatus::Live) {
                break;
            }
            status.changed().await.expect("status channel");
        }
    })
    .await
    .expect("chat service did not reach Live");
}

async fn start_service(
    state: &Arc<ServerState>,
    instance_id: &str,
    generation: boss_engine_coordinator_chat::Generation,
    socket_path: std::path::PathBuf,
) -> ChatService {
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path,
            peer_pid: std::process::id() as i32,
        },
        redactor: CredentialRedactor::none(),
        tuning: ServiceTuning {
            handoff_delta_source: Some(state.handoff_delta_source_for_instance(instance_id)),
            ..ServiceTuning::default()
        },
    })
    .await
    .unwrap();
    wait_live(&service).await;
    state.set_live_coordinator_chat_service_for_instance(instance_id, Some(service.clone()));
    service
}

async fn spawn_live_session(
    state: &Arc<ServerState>,
    dir: &std::path::Path,
    instance_id: &str,
    spawn_token: &str,
    is_main: bool,
) -> LiveSession {
    spawn_live_session_with_steering(state, dir, instance_id, spawn_token, is_main, false).await
}

async fn spawn_live_session_with_steering(
    state: &Arc<ServerState>,
    dir: &std::path::Path,
    instance_id: &str,
    spawn_token: &str,
    is_main: bool,
    steering: bool,
) -> LiveSession {
    let (peer_pid, pid_child) = if is_main {
        let pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(pid);
        (pid, None)
    } else {
        let child = KillOnDrop(std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap());
        let pid = child.0.id() as libc::pid_t;
        state.set_secondary_coordinator_pid(instance_id, Some(pid));
        (pid, Some(child))
    };
    let slug = instance_id.replace(':', "_");
    let store_root = dir.join(format!("gen-{slug}"));
    let generation = GenerationStore::new(store_root.clone()).create().unwrap();
    let generation_id = generation.id().to_owned();
    let intent_path = generation.intent_path();
    let sock_dir = dir.join(format!("sock-{slug}"));
    std::fs::create_dir_all(&sock_dir).unwrap();
    let mut records = session_established_records(&format!("sess-{slug}"));
    if steering {
        let mut response: serde_json::Value = serde_json::from_str(&records[1].line).unwrap();
        response["result"]["agentInfo"]["name"] = serde_json::json!("codex-acp");
        response["result"]["_meta"]["steering"] = serde_json::json!({"acknowledgedInput": true});
        records[1].line = response.to_string();
    }
    let host = MockHost::start(&sock_dir, generation.wire_path(), records, true);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            boss_work_db::CoordinatorSpawnTarget {
                instance_id,
                session_name: &format!("boss-coordinator-{slug}"),
                spawn_token,
            },
            ("opus", None),
            (boss_work_db::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some(generation_id.as_str()), None, Some("first_creation")),
        )
        .unwrap();
    let service = start_service(state, instance_id, generation, host.socket_path.clone()).await;
    let mut session = LiveSession::builder()
        .instance_id(instance_id)
        .spawn_token(spawn_token)
        .generation_id(generation_id)
        .store_root(store_root)
        .intent_path(intent_path)
        .host(host)
        .service(service)
        .peer_pid(peer_pid)
        .build();
    session._pid_child = pid_child;
    session
}

async fn write_handoff(
    state: &Arc<ServerState>,
    session: &LiveSession,
    body: &str,
    expected_write_id: Option<String>,
) -> FrontendEvent {
    let auth = state
        .work_db
        .coordinator_handoff_authorization_for_instance(&session.instance_id)
        .unwrap()
        .unwrap();
    let sink = make_session_sink();
    super::coordinator_handoff::handle_set_coordinator_handoff(
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-test")
            .request_id("req-handoff")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .peer_pid(session.peer_pid)
            .build(),
        boss_protocol::rpc::SetCoordinatorHandoff {
            body: body.to_owned(),
            authorization: auth,
            expected_write_id,
            mutation: None,
        },
    )
    .await;
    sink.close();
    let response = sink.next().await.expect("handoff response").payload;
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    response
}

async fn read_handoff(state: &Arc<ServerState>, session: &LiveSession) -> CoordinatorHandoffView {
    let sink = make_session_sink();
    super::coordinator_handoff::handle_get_coordinator_handoff(
        Dispatch::builder()
            .work_db(state.work_db.clone())
            .server_state(state.clone())
            .sink(sink.clone())
            .session_id("session-test")
            .request_id("req-handoff-read")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .peer_pid(session.peer_pid)
            .build(),
        boss_protocol::rpc::GetCoordinatorHandoff { redeliver: false },
    )
    .await;
    sink.close();
    let response = sink.next().await.expect("handoff read response").payload;
    assert!(sink.next().await.is_none(), "handler must send exactly one response");
    match response {
        FrontendEvent::CoordinatorHandoffResult {
            handoff: Some(handoff), ..
        } => handoff,
        other => panic!("expected CoordinatorHandoffResult(Some), got {other:?}"),
    }
}

async fn expect_handoff_written(
    state: &Arc<ServerState>,
    session: &LiveSession,
    body: &str,
    expected_write_id: Option<String>,
) -> CoordinatorHandoffView {
    match write_handoff(state, session, body, expected_write_id).await {
        FrontendEvent::CoordinatorHandoffSet { handoff, .. } => handoff,
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    }
}

async fn send_operator_message(service: &ChatService, id: &str, text: &str) {
    use boss_engine_coordinator_chat::ChatBackend;
    service
        .handle(CoordinatorChatOperation::Send {
            text: text.to_owned(),
            client_message_id: id.to_owned(),
            attachments: Vec::new(),
            active_thread_id: None,
            queue_only: false,
        })
        .await
        .unwrap();
}

async fn wait_for_delivered_write_id(
    state: &Arc<ServerState>,
    instance_id: &str,
    spawn_token: &str,
    expected_write_id: &str,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state
                .work_db
                .coordinator_last_delivered_handoff_write_id(instance_id, spawn_token)
                .unwrap()
                .as_deref()
                == Some(expected_write_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("delivered handoff write_id did not advance");
}

fn on_disk_server(root: &std::path::Path) -> Arc<ServerState> {
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(root.to_path_buf())
            .db_path(root.join("state.db"))
            .build(),
        None,
    ));
    ServerState::new_arc_with_app_pid_and_merge_probe(cfg, None, None, ServerStateOverrides::default()).unwrap()
}

#[tokio::test]
async fn two_live_sessions_collapse_writes_avoid_wakeup_and_hide_notice_from_chat() {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state, dir.path(), "device:iphone-1", "phone-tok", false).await;

    let phone_items_before = phone.service.fetch(0).await.unwrap().items;
    let unchanged = "- 2026-12-26: stable fact A\n- 2026-12-26: stable fact B";
    let base_body = format!("{unchanged}\n- status: initial");
    let w0 = expect_handoff_written(&state, &main, &base_body, None).await;
    // Seed phone as having already received w0 in its session-start brief.
    assert!(
        state
            .work_db
            .record_coordinator_handoff_delivered_for_instance(
                &phone.instance_id,
                &phone.spawn_token,
                &w0.write_id,
                Some(&base_body),
            )
            .unwrap()
    );

    // Three writes from main while phone is idle.
    let w1 = expect_handoff_written(
        &state,
        &main,
        &format!("{unchanged}\n- status: step one"),
        Some(w0.write_id.clone()),
    )
    .await;
    let w2 = expect_handoff_written(
        &state,
        &main,
        &format!("{unchanged}\n- status: step two"),
        Some(w1.write_id.clone()),
    )
    .await;
    let w3 = expect_handoff_written(
        &state,
        &main,
        &format!("{unchanged}\n- status: final"),
        Some(w2.write_id.clone()),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        phone.host.sent_prompts().len(),
        0,
        "handoff writes must never start a turn in a sibling session"
    );
    assert!(
        read_intent_file_if_exists(&phone.intent_path).unwrap().is_empty(),
        "handoff writes must not enqueue intents on a sibling session"
    );
    assert_eq!(
        phone.service.fetch(0).await.unwrap().items,
        phone_items_before,
        "handoff writes must not produce chat items on a sibling session"
    );

    // Stale write from phone is still refused before it receives w3.
    match write_handoff(&state, &phone, "- blind phone write", None).await {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, w3.write_id);
            assert_eq!(current_body, format!("{unchanged}\n- status: final"));
        }
        other => panic!("expected implicit CAS conflict, got {other:?}"),
    }
    match write_handoff(&state, &phone, "- stale explicit", Some(w0.write_id.clone())).await {
        FrontendEvent::CoordinatorHandoffConflict {
            current_write_id,
            current_body,
            ..
        } => {
            assert_eq!(current_write_id, w3.write_id);
            assert_eq!(current_body, format!("{unchanged}\n- status: final"));
        }
        other => panic!("expected explicit CAS conflict, got {other:?}"),
    }

    // Phone's next real operator input carries ONE collapsed diff w0 -> w3.
    send_operator_message(&phone.service, "cm-1", "what is happening?").await;
    let prompts = phone.host.wait_for_prompt_count(1).await;
    let wire_text = &prompts[0].1;
    assert_eq!(
        wire_text.matches("[Boss handoff update write_id=").count(),
        1,
        "three writes must collapse into one notice: {wire_text}"
    );
    assert!(
        wire_text.contains(&format!("[Boss handoff update write_id={} from=main]", w3.write_id)),
        "{wire_text}"
    );
    assert!(wire_text.contains("- - status: initial"), "{wire_text}");
    assert!(wire_text.contains("+ - status: final"), "{wire_text}");
    assert!(
        !wire_text.contains("step one") && !wire_text.contains("step two"),
        "collapsed diff must skip intermediate writes: {wire_text}"
    );
    assert!(
        !wire_text.contains("stable fact A") && !wire_text.contains("stable fact B"),
        "diff must contain only changed lines: {wire_text}"
    );
    assert!(wire_text.contains("boss handoff show"), "{wire_text}");
    assert!(
        wire_text.contains(&format!("--expected-write-id {}", w3.write_id)),
        "{wire_text}"
    );
    assert!(
        wire_text.contains(boss_engine_coordinator_chat::SIBLING_HANDOFF_DELTA_FOOTER),
        "{wire_text}"
    );
    assert!(wire_text.ends_with("what is happening?"), "{wire_text}");

    // Notice is invisible in chat items and intent log.
    wait_for_delivered_write_id(&state, &phone.instance_id, &phone.spawn_token, &w3.write_id).await;
    let items = phone.service.fetch(0).await.unwrap().items;
    assert!(
        items.iter().all(|item| match &item.kind {
            CoordinatorChatItemKind::Message(msg) => !msg.text.contains("Boss handoff update"),
            _ => true,
        }),
        "handoff notice must never appear in chat items: {items:?}"
    );
    let intents_raw = serde_json::to_string(&read_intent_file_if_exists(&phone.intent_path).unwrap()).unwrap();
    assert!(
        !intents_raw.contains("Boss handoff update"),
        "handoff notice must not be persisted in intent.jsonl: {intents_raw}"
    );

    // Receiving the notice alone triggers no handoff write.
    match state.work_db.coordinator_handoff_state() {
        boss_engine_storage_values::HandoffState::Present(current) => {
            assert_eq!(current.write_id, w3.write_id);
        }
        other => panic!("expected w3 to remain current, got {other:?}"),
    }

    // Subsequent operator input does not repeat the already-delivered notice.
    send_operator_message(&phone.service, "cm-2", "follow up question").await;
    let prompts = phone.host.wait_for_prompt_count(2).await;
    assert_eq!(prompts[1].1, "follow up question");

    // Merging after delivery succeeds implicitly without conflict and never wakes main.
    let w4 = expect_handoff_written(&state, &phone, &format!("{unchanged}\n- status: phone merged"), None).await;
    assert_eq!(w4.writer_instance_id, phone.instance_id);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        main.host.sent_prompts().len(),
        0,
        "phone's handoff write must never start a turn in main"
    );

    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn restart_between_write_and_delivery_preserves_collapsed_diff() {
    let dir = tempfile::tempdir().unwrap();
    let state1 = on_disk_server(dir.path());
    state1
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state1, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state1, dir.path(), "device:iphone-2", "phone-tok", false).await;
    let phone_store_root = phone.store_root.clone();
    let phone_gen_id = phone.generation_id.clone();
    let phone_instance_id = phone.instance_id.clone();
    let phone_spawn_token = phone.spawn_token.clone();

    let unchanged = "- 2026-12-26: keep me";
    let base_body = format!("{unchanged}\n- old item");
    let w0 = expect_handoff_written(&state1, &main, &base_body, None).await;
    assert!(
        state1
            .work_db
            .record_coordinator_handoff_delivered_for_instance(
                &phone_instance_id,
                &phone_spawn_token,
                &w0.write_id,
                Some(&base_body),
            )
            .unwrap()
    );
    let w1 = expect_handoff_written(
        &state1,
        &main,
        &format!("{unchanged}\n- middle item"),
        Some(w0.write_id.clone()),
    )
    .await;

    // Simulate an engine restart before phone receives w1.
    let phone_host = phone.host;
    let phone_service = phone.service;
    let phone_pid = phone._pid_child;
    phone_service.shutdown().await;
    main.service.shutdown().await;
    drop(state1);

    let state2 = on_disk_server(dir.path());
    state2
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    state2.set_boss_pid(main.peer_pid);
    let restarted_main = LiveSession {
        service: start_service(
            &state2,
            "main",
            GenerationStore::new(main.store_root.clone())
                .open(&main.generation_id)
                .unwrap(),
            main.host.socket_path.clone(),
        )
        .await,
        ..main
    };
    let w2 = expect_handoff_written(
        &state2,
        &restarted_main,
        &format!("{unchanged}\n- post-restart item"),
        Some(w1.write_id.clone()),
    )
    .await;

    let phone_generation = GenerationStore::new(phone_store_root).open(&phone_gen_id).unwrap();
    let restarted_phone = start_service(
        &state2,
        &phone_instance_id,
        phone_generation,
        phone_host.socket_path.clone(),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        phone_host.sent_prompts().len(),
        0,
        "restarted sibling must not wake up for pending handoff delta"
    );

    send_operator_message(&restarted_phone, "cm-restart", "hello after restart").await;
    let prompts = phone_host.wait_for_prompt_count(1).await;
    let wire_text = &prompts[0].1;
    assert_eq!(wire_text.matches("[Boss handoff update write_id=").count(), 1);
    assert!(
        wire_text.contains(&format!("[Boss handoff update write_id={} from=main]", w2.write_id)),
        "{wire_text}"
    );
    assert!(wire_text.contains("- - old item"), "{wire_text}");
    assert!(wire_text.contains("+ - post-restart item"), "{wire_text}");
    assert!(!wire_text.contains("middle item"), "{wire_text}");
    assert!(!wire_text.contains("keep me"), "{wire_text}");
    assert!(wire_text.ends_with("hello after restart"), "{wire_text}");

    wait_for_delivered_write_id(&state2, &phone_instance_id, &phone_spawn_token, &w2.write_id).await;
    drop(phone_pid);
    state2.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn large_handoff_change_is_summarized_on_next_operator_input() {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state, dir.path(), "device:iphone-3", "phone-tok", false).await;

    let w0 = expect_handoff_written(&state, &main, "- short initial", None).await;
    assert!(
        state
            .work_db
            .record_coordinator_handoff_delivered_for_instance(
                &phone.instance_id,
                &phone.spawn_token,
                &w0.write_id,
                Some("- short initial"),
            )
            .unwrap()
    );
    let large_body = (0..60)
        .map(|i| format!("- entry {i}: {}", "z".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n");
    let w1 = expect_handoff_written(&state, &main, &large_body, Some(w0.write_id.clone())).await;

    assert_eq!(phone.host.sent_prompts().len(), 0);
    send_operator_message(&phone.service, "cm-large", "status?").await;
    let prompts = phone.host.wait_for_prompt_count(1).await;
    let wire_text = &prompts[0].1;
    assert!(wire_text.contains("too large to inline"), "{wire_text}");
    assert!(wire_text.contains("boss handoff show"), "{wire_text}");
    assert!(!wire_text.contains("--expected-write-id"), "{wire_text}");
    assert!(
        !wire_text.contains("entry 0:") && !wire_text.contains("entry 59:"),
        "large handoff must be summarized instead of sent inline: {wire_text}"
    );
    assert!(
        wire_text.contains(boss_engine_coordinator_chat::SIBLING_HANDOFF_DELTA_FOOTER),
        "{wire_text}"
    );
    assert!(wire_text.ends_with("status?"), "{wire_text}");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let last = state
                .work_db
                .coordinator_last_delivered_handoff(&phone.instance_id, &phone.spawn_token)
                .unwrap()
                .unwrap();
            if last.notified_write_id.as_deref() == Some(&w1.write_id) {
                assert_eq!(last.write_id, w0.write_id);
                assert_eq!(last.body.as_deref(), Some("- short initial"));
                assert_eq!(last.notified_body.as_deref(), Some(large_body.as_str()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        write_handoff(&state, &phone, "- stale overwrite", None).await,
        FrontendEvent::CoordinatorHandoffConflict { .. }
    ));
    send_operator_message(&phone.service, "cm-after-summary", "another question").await;
    assert_eq!(phone.host.wait_for_prompt_count(2).await[1].1, "another question");

    // Read the handoff as advised by the summary notice, then make a one-line edit
    // in the sibling session. The next notice must inline only that one line instead
    // of repeating a cumulative summary, while keeping the CAS cursor stale until an
    // explicit write merges the unread content.
    let shown = read_handoff(&state, &phone).await;
    assert_eq!(shown.write_id, w1.write_id);
    let updated_body = format!("{large_body}\n- one line edit after summary");
    let w2 = expect_handoff_written(&state, &main, &updated_body, Some(w1.write_id.clone())).await;
    send_operator_message(&phone.service, "cm-one-line-after-summary", "next?").await;
    let prompts = phone.host.wait_for_prompt_count(3).await;
    let follow_up_wire = &prompts[2].1;
    assert!(
        follow_up_wire.contains("+ - one line edit after summary"),
        "expected inline diff of only the one-line edit: {follow_up_wire}"
    );
    assert!(
        !follow_up_wire.contains("too large to inline"),
        "follow-up edit must not repeat summary: {follow_up_wire}"
    );
    assert!(
        !follow_up_wire.contains("entry 0:") && !follow_up_wire.contains("entry 59:"),
        "unchanged lines from the summarized handoff must not appear: {follow_up_wire}"
    );
    assert!(
        !follow_up_wire.contains("--expected-write-id"),
        "must not invite an unmerged overwrite after a skipped summary: {follow_up_wire}"
    );
    assert!(follow_up_wire.ends_with("next?"), "{follow_up_wire}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let last = state
                .work_db
                .coordinator_last_delivered_handoff(&phone.instance_id, &phone.spawn_token)
                .unwrap()
                .unwrap();
            if last.notified_write_id.as_deref() == Some(&w2.write_id) {
                assert_eq!(last.write_id, w0.write_id);
                assert_eq!(last.body.as_deref(), Some("- short initial"));
                assert_eq!(last.notified_body.as_deref(), Some(updated_body.as_str()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        write_handoff(&state, &phone, "- still stale overwrite", None).await,
        FrontendEvent::CoordinatorHandoffConflict { .. }
    ));
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn slash_command_leaves_handoff_notice_for_next_ordinary_input() {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state, dir.path(), "device:slash", "phone-tok", false).await;
    let current = expect_handoff_written(&state, &main, "- new fact", None).await;
    send_operator_message(&phone.service, "compact", "  /compact").await;
    assert_eq!(phone.host.wait_for_prompt_count(1).await[0].1, "  /compact");
    assert!(
        state
            .work_db
            .coordinator_last_delivered_handoff(&phone.instance_id, &phone.spawn_token)
            .unwrap()
            .is_none()
    );
    send_operator_message(&phone.service, "ordinary", "status?").await;
    let prompts = phone.host.wait_for_prompt_count(2).await;
    assert!(prompts[1].1.starts_with("[Boss handoff update"));
    wait_for_delivered_write_id(&state, &phone.instance_id, &phone.spawn_token, &current.write_id).await;
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn own_handoff_write_between_prepare_and_confirmation_keeps_newer_baseline() {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state, dir.path(), "device:race", "phone-tok", false).await;
    let sibling = expect_handoff_written(&state, &main, "- sibling fact", None).await;
    let source = state.handoff_delta_source_for_instance(&phone.instance_id);
    let pending = source.prepare(&phone.generation_id).unwrap();
    let own = expect_handoff_written(&state, &phone, "- merged fact", Some(sibling.write_id)).await;
    source.mark_delivered(&phone.generation_id, &pending);
    assert_eq!(
        state
            .work_db
            .coordinator_last_delivered_handoff_write_id(&phone.instance_id, &phone.spawn_token)
            .unwrap(),
        Some(own.write_id)
    );
    assert!(source.prepare(&phone.generation_id).is_none());
    expect_handoff_written(&state, &phone, "- own next fact", None).await;
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn undiffable_handoff_notice_preserves_legacy_baseline_and_conflicts() {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state, dir.path(), "device:legacy", "phone-tok", false).await;
    let old = expect_handoff_written(&state, &main, "- old fact", None).await;
    state
        .work_db
        .record_coordinator_handoff_delivered_for_instance(&phone.instance_id, &phone.spawn_token, &old.write_id, None)
        .unwrap();
    let current = expect_handoff_written(&state, &main, "- new fact", None).await;
    let source = state.handoff_delta_source_for_instance(&phone.instance_id);
    let pending = source.prepare(&phone.generation_id).unwrap();
    assert!(pending.text.contains("could not be diffed"));
    assert!(!pending.text.contains("--expected-write-id"));
    assert!(pending.body.is_none());
    source.mark_delivered(&phone.generation_id, &pending);
    let baseline = state
        .work_db
        .coordinator_last_delivered_handoff(&phone.instance_id, &phone.spawn_token)
        .unwrap()
        .unwrap();
    assert_eq!(baseline.write_id, old.write_id);
    assert_eq!(baseline.body, None);
    assert_eq!(baseline.notified_write_id, Some(current.write_id.clone()));
    assert_eq!(baseline.notified_body.as_deref(), Some("- new fact"));
    assert!(source.prepare(&phone.generation_id).is_none());
    assert!(matches!(
        write_handoff(&state, &phone, "- stale fact", None).await,
        FrontendEvent::CoordinatorHandoffConflict { .. }
    ));

    // After reading the handoff, a one-line sibling edit must produce an inline
    // diff of only that line instead of repeating "could not be diffed".
    let shown = read_handoff(&state, &phone).await;
    assert_eq!(shown.write_id, current.write_id);
    let next_body = "- new fact\n- one line after legacy";
    let next = expect_handoff_written(&state, &main, next_body, Some(current.write_id)).await;
    let follow_up = source.prepare(&phone.generation_id).unwrap();
    assert!(
        follow_up.text.contains("+ - one line after legacy"),
        "expected inline diff after legacy notice: {}",
        follow_up.text
    );
    assert!(
        !follow_up.text.contains("could not be diffed"),
        "follow-up must not repeat undiffable notice: {}",
        follow_up.text
    );
    assert!(
        !follow_up.text.contains("--expected-write-id"),
        "must not invite an unmerged overwrite after legacy baseline: {}",
        follow_up.text
    );
    assert!(follow_up.body.is_none());
    source.mark_delivered(&phone.generation_id, &follow_up);
    let after = state
        .work_db
        .coordinator_last_delivered_handoff(&phone.instance_id, &phone.spawn_token)
        .unwrap()
        .unwrap();
    assert_eq!(after.write_id, old.write_id);
    assert_eq!(after.body, None);
    assert_eq!(after.notified_write_id, Some(next.write_id));
    assert_eq!(after.notified_body.as_deref(), Some(next_body));
    assert!(matches!(
        write_handoff(&state, &phone, "- still stale fact", None).await,
        FrontendEvent::CoordinatorHandoffConflict { .. }
    ));
    state.shutdown_coordinator_chat().await;
}

async fn wait_for_steering_request(session: &LiveSession) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let records = boss_engine_coordinator_chat::read_wire_file_if_exists(
                &GenerationStore::new(session.store_root.clone())
                    .open(&session.generation_id)
                    .unwrap()
                    .wire_path(),
            )
            .unwrap();
            for record in records {
                if record.dir == boss_engine_coordinator_chat::Direction::ToAgent {
                    let value: serde_json::Value = serde_json::from_str(&record.line).unwrap();
                    if value["method"] == "_session/steering" {
                        return value;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("steering request did not reach host")
}

async fn exercise_handoff_steering(inserted: bool) {
    let (state, dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session_with_steering(&state, dir.path(), "device:steer", "phone-tok", false, true).await;
    phone.host.set_auto_reply(false);
    send_operator_message(&phone.service, "work", "work").await;
    let original = phone.host.wait_for_prompt_count(1).await[0].0;
    phone.host.emit_from_agent(serde_json::json!({
        "jsonrpc":"2.0", "method":"session/update", "params":{
            "sessionId":"sess-device_steer", "update":{
                "sessionUpdate":"session_info_update", "_meta":{"codex":{"activeTurnId":"copy-turn"}}
            }
        }
    }));
    let current = expect_handoff_written(&state, &main, "- sibling fact", None).await;
    send_operator_message(&phone.service, "question", "question").await;
    let request = wait_for_steering_request(&phone).await;
    assert!(
        request["params"]["prompt"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[Boss handoff update")
    );
    phone.host.emit_from_agent(serde_json::json!({
        "jsonrpc":"2.0", "id":request["id"], "result": if inserted {
            serde_json::json!({"outcome":"injected", "turnId":"copy-turn"})
        } else {
            serde_json::json!({"outcome":"promptRequired", "reason":"noRunningTurn"})
        }
    }));
    if inserted {
        wait_for_delivered_write_id(&state, &phone.instance_id, &phone.spawn_token, &current.write_id).await;
    } else {
        // Observe the durable rejection before checking that confirmation did not advance CAS.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let records = read_intent_file_if_exists(&phone.intent_path).unwrap();
                if records
                    .iter()
                    .any(|r| matches!(r.kind, boss_engine_coordinator_chat::IntentRecordKind::Requeued { .. }))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            state
                .work_db
                .coordinator_last_delivered_handoff_write_id(&phone.instance_id, &phone.spawn_token)
                .unwrap()
                .is_none()
        );
    }
    phone.host.set_auto_reply(true);
    phone.host.finish_prompt(original);
    if inserted {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let fetched = phone.service.fetch(0).await.unwrap();
                if fetched.items.iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::TurnBoundary(boundary) if boundary.stop_reason.is_some())) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        send_operator_message(&phone.service, "next", "next question").await;
        assert_eq!(phone.host.wait_for_prompt_count(2).await[1].1, "next question");
    } else {
        let prompts = phone.host.wait_for_prompt_count(2).await;
        assert!(prompts[1].1.starts_with("[Boss handoff update"));
        assert!(prompts[1].1.ends_with("question"));
        wait_for_delivered_write_id(&state, &phone.instance_id, &phone.spawn_token, &current.write_id).await;
    }
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn inserted_steering_confirms_handoff_baseline() {
    exercise_handoff_steering(true).await;
}

#[tokio::test]
async fn rejected_steering_keeps_handoff_pending_for_resent_prompt() {
    exercise_handoff_steering(false).await;
}

#[tokio::test]
async fn live_chat_receives_changed_and_retired_v1_carryover_once_via_cursor() {
    let (state, dir) = test_server_state();
    assert!(
        state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG)
    );
    let phone = spawn_live_session(&state, dir.path(), "device:iphone-v2", "phone-v2-tok", false).await;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();

    // Seed initial v1 doc, reconcile into v1_carryover (w1), and add a discrete fact.
    let w1 = state
        .work_db
        .set_coordinator_handoff("- initial v1", "tok-0", now)
        .unwrap();
    let _ = state.work_db.reconcile_v1_handoff_if_needed(now).unwrap();
    let boss_work_db::SharedFactWriteOutcome::Written { fact, .. } = state
        .work_db
        .add_shared_fact(boss_work_db::AddSharedFactInput {
            kind: boss_protocol::SharedFactKind::Prohibition,
            product_id: None,
            body: "do not touch prod",
            writer_instance_id: "main",
            writer_spawn_token: "main-v2-tok",
            expires_at: None,
            now_epoch_secs: now,
        })
        .unwrap()
    else {
        panic!("expected Written");
    };
    state
        .work_db
        .seed_coordinator_fact_cursor(
            &phone.instance_id,
            &phone.spawn_token,
            fact.updated_seq,
            &w1.write_id,
            now,
        )
        .unwrap();

    // Toggle off -> edit v1 -> toggle on.
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let w2 = state
        .work_db
        .set_coordinator_handoff("- edited while off", "main-v2-tok", now + 1)
        .unwrap();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, true)
        .unwrap();

    // First real operator message receives REMOVED fact + updated carryover (w2) once.
    send_operator_message(&phone.service, "v2-1", "status check").await;
    let prompts = phone.host.wait_for_prompt_count(1).await;
    let wire1 = &prompts[0].1;
    assert!(wire1.contains(&format!("- REMOVED {}", fact.id)), "{wire1}");
    assert!(wire1.contains(&w2.write_id), "{wire1}");
    assert!(wire1.contains("- edited while off"), "{wire1}");
    assert_eq!(
        boss_engine_coordinator_chat::strip_wire_header(wire1),
        "status check",
        "strip_wire_header must remove structured delta preamble cleanly"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state
                .work_db
                .coordinator_fact_cursor(&phone.instance_id, &phone.spawn_token)
                .unwrap()
                .is_some_and(|c| c.last_seen_carryover_write_id == w2.write_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("carryover cursor did not advance to w2");

    // Second operator message carries no repeat notice.
    send_operator_message(&phone.service, "v2-2", "follow up").await;
    let prompts = phone.host.wait_for_prompt_count(2).await;
    assert_eq!(prompts[1].1, "follow up");

    // Retire legacy carry-over (with confirm_empty) -> next turn gets RETIRED notice once.
    let retired = state
        .work_db
        .retire_legacy_handoff("main", "main-v2-tok", true, now + 2)
        .unwrap();
    assert!(matches!(retired, boss_work_db::RetireLegacyOutcome::Retired { .. }));
    send_operator_message(&phone.service, "v2-3", "after retire").await;
    let prompts = phone.host.wait_for_prompt_count(3).await;
    let wire3 = &prompts[2].1;
    assert!(
        wire3.contains(&format!("- RETIRED legacy carry-over ({})", w2.write_id)),
        "{wire3}"
    );
    assert_eq!(boss_engine_coordinator_chat::strip_wire_header(wire3), "after retire");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state
                .work_db
                .coordinator_fact_cursor(&phone.instance_id, &phone.spawn_token)
                .unwrap()
                .is_some_and(|c| c.last_seen_carryover_write_id.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("carryover cursor did not clear after retirement");

    send_operator_message(&phone.service, "v2-4", "final ping").await;
    let prompts = phone.host.wait_for_prompt_count(4).await;
    assert_eq!(prompts[3].1, "final ping");

    state.shutdown_coordinator_chat().await;
}

/// Publish one prohibition from another instance, then check that `session`,
/// which has no cursor, gets it on its next operator input and only once.
async fn assert_cursorless_session_is_told_everything_once(
    state: &Arc<ServerState>,
    session: &LiveSession,
    seen: usize,
) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .add_shared_fact(boss_work_db::AddSharedFactInput {
            kind: boss_protocol::SharedFactKind::Prohibition,
            product_id: None,
            body: "do not touch prod",
            writer_instance_id: "device:other",
            writer_spawn_token: "tok-other",
            expires_at: None,
            now_epoch_secs: now,
        })
        .unwrap();

    send_operator_message(&session.service, "cursorless-1", "status check").await;
    let prompts = session.host.wait_for_prompt_count(seen + 1).await;
    let wire = &prompts[seen].1;
    assert!(wire.contains("FULL SNAPSHOT"), "{wire}");
    assert!(wire.contains("do not touch prod"), "{wire}");

    tokio::time::timeout(Duration::from_secs(5), async {
        while state
            .work_db
            .coordinator_fact_cursor(&session.instance_id, &session.spawn_token)
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("confirmed delivery did not create the cursor");

    send_operator_message(&session.service, "cursorless-2", "follow up").await;
    let prompts = session.host.wait_for_prompt_count(seen + 2).await;
    assert_eq!(prompts[seen + 1].1, "follow up");
}

/// A session already live (or adopted) when structured handoff ships has no
/// cursor row: nothing seeded one at its start.
#[tokio::test]
async fn session_live_at_upgrade_receives_a_full_snapshot() {
    let (state, dir) = test_server_state();
    let session = spawn_live_session(&state, dir.path(), "main", "tok-adopted", true).await;

    assert_cursorless_session_is_told_everything_once(&state, &session, 0).await;

    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn session_created_with_the_flag_off_receives_a_full_snapshot_once_enabled() {
    let (state, dir) = test_server_state();
    let flag = boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG;
    state.feature_flags.set(flag, false).unwrap();
    let session = spawn_live_session(&state, dir.path(), "main", "tok-off", true).await;
    send_operator_message(&session.service, "off-1", "before enabling").await;
    session.host.wait_for_prompt_count(1).await;
    state.feature_flags.set(flag, true).unwrap();

    assert_cursorless_session_is_told_everything_once(&state, &session, 1).await;

    state.shutdown_coordinator_chat().await;
}

/// `main`'s reset notes are private: a secondary must not receive them in a
/// show or a mutation reply, while the stored rollback mirror stays complete.
#[tokio::test]
async fn a_secondary_never_receives_mains_notes_in_reads_or_mutation_replies() {
    const PRIVATE_NOTE: &str = "MAIN PRIVATE NOTE";
    let (state, dir) = test_server_state();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .set_coordinator_reset_notes(PRIVATE_NOTE, "main-tok", "main", now)
        .unwrap();
    let main = spawn_live_session(&state, dir.path(), "main", "main-tok", true).await;
    let phone = spawn_live_session(&state, dir.path(), "device:iphone-1", "phone-tok", false).await;

    let added = dispatch_handoff(
        &state,
        &phone,
        FrontendRequest::SetCoordinatorHandoff {
            body: String::new(),
            authorization: state
                .work_db
                .coordinator_handoff_authorization_for_instance(&phone.instance_id)
                .unwrap()
                .unwrap(),
            expected_write_id: None,
            mutation: Some(boss_protocol::CoordinatorHandoffMutation::FactAdd {
                kind: boss_protocol::SharedFactKind::WorldFact,
                product: None,
                expires_at: None,
                body: "from the phone".to_owned(),
            }),
        },
    )
    .await;
    assert!(
        matches!(added, FrontendEvent::CoordinatorHandoffSet { .. }),
        "{added:?}"
    );
    let shown = dispatch_handoff(
        &state,
        &phone,
        boss_protocol::rpc::GetCoordinatorHandoff { redeliver: false }.into(),
    )
    .await;
    for reply in [added, shown] {
        assert!(
            !serde_json::to_string(&reply).unwrap().contains(PRIVATE_NOTE),
            "{reply:?}"
        );
    }

    let shown = dispatch_handoff(
        &state,
        &main,
        boss_protocol::rpc::GetCoordinatorHandoff { redeliver: false }.into(),
    )
    .await;
    assert!(
        serde_json::to_string(&shown).unwrap().contains(PRIVATE_NOTE),
        "{shown:?}"
    );
    let boss_engine_storage_values::HandoffState::Present(mirror) = state.work_db.coordinator_handoff_state() else {
        panic!("expected a stored mirror");
    };
    assert!(mirror.body.contains(PRIVATE_NOTE));
    state.shutdown_coordinator_chat().await;
}

async fn dispatch_handoff(state: &Arc<ServerState>, session: &LiveSession, request: FrontendRequest) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-secondary")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .peer_pid(session.peer_pid)
        .build();
    if matches!(request, FrontendRequest::GetCoordinatorHandoff { .. }) {
        super::coordinator_handoff::handle_get_coordinator_handoff(
            ctx,
            request.try_into().expect("matching typed request"),
        )
        .await;
    } else {
        super::coordinator_handoff::handle_set_coordinator_handoff(
            ctx,
            request.try_into().expect("matching typed request"),
        )
        .await;
    }
    sink.close();
    sink.next().await.expect("handler must reply").payload
}

#[tokio::test]
async fn revoked_phone_notes_reach_main_once_on_its_next_operator_turn() {
    let (state, dir) = test_server_state();
    let main = spawn_live_session(&state, dir.path(), "main", "main-orphan-tok", true).await;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .set_coordinator_reset_notes("- phone was mid rollout", "phone-tok", "device:lost", now)
        .unwrap();
    state
        .work_db
        .hand_over_revoked_device_notes("device:lost", None, true, now)
        .unwrap();

    send_operator_message(&main.service, "first", "status?").await;
    let first = main.host.wait_for_prompt_count(1).await[0].1.clone();
    assert!(first.contains("- phone was mid rollout"), "{first}");
    assert_eq!(boss_engine_coordinator_chat::strip_wire_header(&first), "status?");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.work_db.pending_orphaned_working_notes().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("delivered notes are deleted");

    send_operator_message(&main.service, "second", "and now?").await;
    let second = main.host.wait_for_prompt_count(2).await[1].1.clone();
    assert!(!second.contains("- phone was mid rollout"), "{second}");
    state.shutdown_coordinator_chat().await;
}

#[tokio::test]
async fn revoked_phone_notes_stay_pending_when_structured_handoff_is_off() {
    let (state, dir) = test_server_state();
    let main = spawn_live_session(&state, dir.path(), "main", "main-orphan-off-tok", true).await;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    state
        .work_db
        .set_coordinator_reset_notes("- phone note stays pending", "phone-tok", "device:lost", now)
        .unwrap();
    state
        .work_db
        .hand_over_revoked_device_notes("device:lost", None, true, now)
        .unwrap();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();

    send_operator_message(&main.service, "first", "status?").await;
    let first = main.host.wait_for_prompt_count(1).await[0].1.clone();
    assert!(!first.contains("- phone note stays pending"), "{first}");
    assert_eq!(state.work_db.pending_orphaned_working_notes().unwrap().len(), 1);
    state.shutdown_coordinator_chat().await;
}
