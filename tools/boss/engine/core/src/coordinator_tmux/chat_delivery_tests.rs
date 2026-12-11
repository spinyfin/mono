use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use boss_engine_coordinator_chat::{
    ChatService, CredentialRedactor, Generation, GenerationStore, HostEndpoint, IntentLog, IntentRecordKind,
    PromptOrigin, ServiceConfig, ServiceTuning, WireRecord, WithdrawReason, read_intent_file_if_exists,
};
use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_protocol::CoordinatorBackend;
use boss_tmux::{CommandOutput, CommandRunner, Tmux};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::coordinator_tmux::{
    COORDINATOR_SESSION_NAME, ClaudeVersionProbe, CoordinatorSpawn, CoordinatorTmuxRecord,
    chat_backend::{ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult},
    ensure_for_attach_with_chat,
    inbox::HandoffDelivery,
    reset_handoff::{DELIVERY_FAILED_PREFIX, HandoffRequest, is_request_pending_for, request_and_wait},
};
use crate::work::WorkDb;

fn session_established_records() -> Vec<WireRecord> {
    boss_engine_coordinator_chat_mock_host::session_established_records("sess-chat-test")
}

fn write_initial_wire_records(wire_path: &Path, records: &[WireRecord]) {
    use std::io::Write;
    let mut file = std::fs::File::create(wire_path).unwrap();
    for rec in records {
        writeln!(file, "{}", serde_json::to_string(rec).unwrap()).unwrap();
    }
}

struct StubTmux {
    token: String,
}

#[async_trait::async_trait]
impl CommandRunner for StubTmux {
    async fn run(&self, _: &Path, args: &[std::ffi::OsString], _: Option<&Path>) -> std::io::Result<CommandOutput> {
        let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let stdout = match args.get(2).map(String::as_str) {
            Some("list-sessions") => format!("{COORDINATOR_SESSION_NAME}\t\n"),
            Some("show-environment") => format!("BOSS_SPAWN_TOKEN={}\n", self.token),
            Some("display-message") => match args.last().map(String::as_str) {
                Some("#{pane_pid}") => format!("{}\n", std::process::id()),
                Some("#{pane_id}") => "%1\n".to_owned(),
                _ => "0\n".to_owned(),
            },
            _ => String::new(),
        };
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[std::ffi::OsString],
        cwd: Option<&Path>,
        _: &[u8],
    ) -> std::io::Result<CommandOutput> {
        self.run(program, args, cwd).await
    }
}

fn stub_tmux(token: &str) -> Tmux {
    Tmux::with_runner_and_socket(
        "/usr/bin/tmux",
        Arc::new(StubTmux {
            token: token.to_owned(),
        }),
        boss_tmux::TEST_SOCKET_PATH,
    )
    .unwrap()
}

fn chat_record(spawn_token: &str, generation_id: &str) -> CoordinatorTmuxRecord {
    CoordinatorTmuxRecord::builder()
        .session_name(COORDINATOR_SESSION_NAME)
        .spawn_token(spawn_token)
        .spawn_state("created")
        .model("opus")
        .backend(CoordinatorBackend::Chat)
        .chat_generation_id(generation_id)
        .build()
}

async fn start_live_service(generation: Generation, socket_path: PathBuf, tuning: ServiceTuning) -> ChatService {
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path,
            peer_pid: std::process::id() as i32,
        },
        redactor: CredentialRedactor::none(),
        tuning,
    })
    .await
    .unwrap();
    let mut status = service.status();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(*status.borrow_and_update(), ConnectionStatus::Live) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("chat service must reach Live");
    service
}

struct NoneProbe;

#[async_trait::async_trait]
impl ClaudeVersionProbe for NoneProbe {
    async fn probe(&self) -> Option<String> {
        None
    }
}

struct DummyPreflight;

#[async_trait::async_trait]
impl ChatPreflightProbe for DummyPreflight {
    async fn check(&self, _: Option<&[String]>) -> anyhow::Result<ChatPreflightResult> {
        anyhow::bail!("preflight should not be invoked during adoption")
    }
}

#[tokio::test]
async fn deliver_locked_idle_confirms_on_wire_echo_and_turn_ended_resolves_on_response() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(2));
    let tmux = stub_tmux("tok-idle");
    let record = chat_record("tok-idle", generation.id());
    let lock = tokio::sync::Mutex::new(());
    let guard = lock.lock().await;

    let turn_ended = delivery
        .deliver_locked(&tmux, &record, "reset prompt", guard)
        .await
        .unwrap();
    assert!(
        lock.try_lock().is_ok(),
        "deliver_locked must release lifecycle_lock after queueing"
    );
    let prompts = host.wait_for_prompt_count(1).await;
    assert_eq!(prompts[0].1, "reset prompt");

    tokio::pin!(turn_ended);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut turn_ended)
            .await
            .is_err(),
        "turn_ended must stay pending while the adapter has not answered session/prompt"
    );

    host.finish_prompt(prompts[0].0);
    tokio::time::timeout(Duration::from_secs(2), turn_ended)
        .await
        .expect("turn_ended must resolve when the prompt response arrives");

    service.shutdown().await;
}

#[tokio::test]
async fn deliver_locked_mid_turn_waits_in_queue_and_confirms_when_active_turn_ends() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    // Start an operator turn and keep it open.
    service
        .send_operator_message("working on something".to_owned(), "op-1".to_owned())
        .await
        .unwrap();
    let first = host.wait_for_prompt_count(1).await;
    assert_eq!(first[0].1, "working on something");

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(5));
    let tmux = stub_tmux("tok-mid");
    let record = chat_record("tok-mid", generation.id());
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let guard = lock.lock().await;

    let deliver_fut = delivery.deliver_locked(&tmux, &record, "reset mid-turn", guard);
    tokio::pin!(deliver_fut);

    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut deliver_fut)
            .await
            .is_err(),
        "reset request must wait in queue while an operator turn is in flight"
    );
    assert!(
        lock.try_lock().is_ok(),
        "lifecycle lock must be released as soon as the prompt enters the intent log"
    );
    assert_eq!(host.sent_prompts().len(), 1, "active turn must not be pre-empted");

    // Finish the operator turn; the queued reset request dispatches next.
    host.finish_prompt(first[0].0);
    let turn_ended = tokio::time::timeout(Duration::from_secs(2), deliver_fut)
        .await
        .expect("reset delivery must confirm once the active turn finishes")
        .unwrap();
    let prompts = host.wait_for_prompt_count(2).await;
    assert_eq!(prompts[1].1, "reset mid-turn");

    tokio::pin!(turn_ended);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut turn_ended)
            .await
            .is_err()
    );
    host.finish_prompt(prompts[1].0);
    tokio::time::timeout(Duration::from_secs(2), turn_ended)
        .await
        .expect("turn_ended must resolve when the reset turn finishes");

    service.shutdown().await;
}

#[tokio::test]
async fn timed_out_reset_mid_turn_is_withdrawn_and_never_delivered_late() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    // Hold an operator turn open longer than the reset delivery deadline.
    service
        .send_operator_message("long running turn".to_owned(), "op-long".to_owned())
        .await
        .unwrap();
    let first = host.wait_for_prompt_count(1).await;

    let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
    db.record_coordinator_tmux_spawn_intent_with_backend(
        COORDINATOR_SESSION_NAME,
        "tok-timeout",
        "opus",
        None,
        CoordinatorBackend::Chat,
        (Some(generation.id()), None, None),
    )
    .unwrap();
    db.record_coordinator_tmux_session_created("tok-timeout").unwrap();

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_millis(120));
    let tmux = stub_tmux("tok-timeout");
    let lock = tokio::sync::Mutex::new(());
    let written = Notify::new();

    let error = request_and_wait(
        HandoffRequest::builder()
            .work_db(&db)
            .tmux(&tmux)
            .lifecycle_lock(&lock)
            .written(&written)
            .expected_token("tok-timeout")
            .force(false)
            .timeout(Duration::from_secs(30))
            .delivery(&delivery)
            .build(),
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(error.starts_with(DELIVERY_FAILED_PREFIX), "{error}");
    assert!(error.contains("chat delivery failed"), "{error}");
    assert!(error.contains("the coordinator is mid-turn"), "{error}");
    assert!(error.contains("withdrawn from the queue"), "{error}");
    assert!(error.ends_with("The coordinator session is still running."), "{error}");

    // Verify the intent log recorded Withdrawn(Timeout) and the request id was withdrawn.
    let intents = read_intent_file_if_exists(&generation.intent_path()).unwrap();
    let reset_intent = intents
        .iter()
        .find_map(|rec| match &rec.kind {
            IntentRecordKind::Queued {
                intent_id,
                origin: PromptOrigin::Engine,
                text,
                ..
            } if text.starts_with(RESET_REQUEST_MARKER_PREFIX) => Some((*intent_id, text.clone())),
            _ => None,
        })
        .expect("timed-out reset must have been queued in intent.jsonl");
    let reset_id = extract_reset_request_id(&reset_intent.1).unwrap();
    assert!(
        !is_request_pending_for(reset_id, "tok-timeout"),
        "timed-out reset id must be withdrawn"
    );
    assert!(
        intents.iter().any(|rec| matches!(
            rec.kind,
            IntentRecordKind::Withdrawn {
                intent_id,
                reason: WithdrawReason::Timeout,
            } if intent_id == reset_intent.0
        )),
        "timed-out reset must be withdrawn with WithdrawReason::Timeout: {intents:?}"
    );

    // Now finish the active operator turn AND send a subsequent operator prompt:
    // the timed-out reset request must NEVER be delivered late!
    host.finish_prompt(first[0].0);
    service
        .send_operator_message("after timeout".to_owned(), "op-after".to_owned())
        .await
        .unwrap();
    let prompts = host.wait_for_prompt_count(2).await;
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[1].1, "after timeout");
    assert!(
        !prompts
            .iter()
            .any(|(_, text)| text.contains(RESET_REQUEST_MARKER_PREFIX)),
        "timed-out reset request must never be delivered late: {prompts:?}"
    );

    service.shutdown().await;
}

#[tokio::test]
async fn deliver_accepted_mid_turn_accepts_immediately_and_confirms_after_turn() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    service
        .send_operator_message("turn requesting redeliver".to_owned(), "op-1".to_owned())
        .await
        .unwrap();
    let first = host.wait_for_prompt_count(1).await;

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(2));
    let tmux = stub_tmux("tok-auth");
    let record = chat_record("tok-auth", generation.id());
    let lock = tokio::sync::Mutex::new(());
    let guard = lock.lock().await;

    // Must resolve immediately upon intent-log acceptance, even mid-turn.
    let confirmation = tokio::time::timeout(
        Duration::from_millis(200),
        delivery.deliver_accepted(&tmux, &record, "[Boss handoff authorization id=auth-1] ...", guard),
    )
    .await
    .expect("deliver_accepted must resolve immediately when queued")
    .unwrap();
    assert!(lock.try_lock().is_ok(), "lifecycle lock must be released on acceptance");

    tokio::pin!(confirmation);
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut confirmation)
            .await
            .is_err(),
        "confirmation must wait until the active turn ends and the authorization prompt is sent"
    );

    host.finish_prompt(first[0].0);
    let turn_end = tokio::time::timeout(Duration::from_secs(2), confirmation)
        .await
        .expect("confirmation must resolve once active turn finishes")
        .unwrap();
    let prompts = host.wait_for_prompt_count(2).await;
    assert!(prompts[1].1.starts_with(AUTHORIZATION_MARKER_PREFIX));

    tokio::pin!(turn_end);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut turn_end)
            .await
            .is_err()
    );
    host.finish_prompt(prompts[1].0);
    tokio::time::timeout(Duration::from_secs(2), turn_end)
        .await
        .expect("turn_end must resolve when the authorization turn finishes");

    service.shutdown().await;
}

#[tokio::test]
async fn deliver_accepted_dropped_before_confirmation_withdraws_queued_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    service
        .send_operator_message("busy turn".to_owned(), "op-1".to_owned())
        .await
        .unwrap();
    let first = host.wait_for_prompt_count(1).await;

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(2));
    let tmux = stub_tmux("tok-drop");
    let record = chat_record("tok-drop", generation.id());
    let lock = tokio::sync::Mutex::new(());
    let guard = lock.lock().await;

    let confirmation = delivery
        .deliver_accepted(&tmux, &record, "[Boss handoff authorization id=auth-drop] ...", guard)
        .await
        .unwrap();
    // Simulate AUTHORIZATION_CONFIRMATION_TIMEOUT dropping the pending future.
    drop(confirmation);

    // Wait for the spawned withdrawal to hit intent.jsonl.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let intents = read_intent_file_if_exists(&generation.intent_path()).unwrap();
            if intents.iter().any(|rec| {
                matches!(
                    rec.kind,
                    IntentRecordKind::Withdrawn {
                        reason: WithdrawReason::Timeout,
                        ..
                    }
                )
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("dropping unconfirmed deliver_accepted must withdraw the queued entry");

    host.finish_prompt(first[0].0);
    service
        .send_operator_message("follow-up".to_owned(), "op-2".to_owned())
        .await
        .unwrap();
    let prompts = host.wait_for_prompt_count(2).await;
    assert_eq!(prompts[1].1, "follow-up");
    assert!(
        !prompts.iter().any(|(_, text)| text.contains("auth-drop")),
        "withdrawn authorization prompt must never be delivered late: {prompts:?}"
    );

    service.shutdown().await;
}

#[tokio::test]
async fn deliver_fails_cleanly_on_missing_mismatched_stopped_or_failed_service() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;
    let tmux = stub_tmux("tok-err");
    let record = chat_record("tok-err", generation.id());

    // 1. Missing service.
    let missing = ChatDelivery::from_optional(None, Duration::from_secs(1));
    let err = missing.deliver(&tmux, &record, "hi").await.unwrap_err().to_string();
    assert!(err.contains("not running"), "{err}");

    // 2. Generation mismatch.
    let wrong_record = chat_record("tok-err", "gen-other");
    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(1));
    let err = delivery
        .deliver(&tmux, &wrong_record, "hi")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not match"), "{err}");

    // 3. Session fails mid-turn (-32603 dead Claude) while reset is queued -> fails immediately.
    service
        .send_operator_message("in flight".to_owned(), "op-fail".to_owned())
        .await
        .unwrap();
    let first = host.wait_for_prompt_count(1).await;
    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(30));
    let pending = delivery.deliver(&tmux, &record, "reset while dying");
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut pending)
            .await
            .is_err()
    );
    host.finish_prompt_with(
        first[0].0,
        json!({
            "jsonrpc": "2.0",
            "id": first[0].0,
            "error": { "code": -32603, "message": "Internal error: Claude Code process exited unexpectedly" }
        }),
    );
    let err = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .expect("queued delivery must fail promptly when the session enters Failed")
        .unwrap_err()
        .to_string();
    assert!(err.contains("not running") || err.contains("exited"), "{err}");

    // 4. Stopped service fails before service_resolved.
    service.shutdown().await;
    let err = delivery
        .deliver(&tmux, &record, "after stop")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("stopped"), "{err}");
}

#[tokio::test]
async fn stale_reset_and_authorization_prompts_withdrawn_on_restart_while_other_prompts_survive() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);

    // Pre-populate intent.jsonl as if Engine 1 died with four prompts queued:
    // a stale reset request, a stale authorization delivery, a prompt-changed
    // nudge, and an operator message.
    let mut intent = IntentLog::open(&generation.intent_path()).unwrap();
    let stale_reset = intent
        .append_queued(
            PromptOrigin::Engine,
            "[Boss reset request id=old-reset-id] Run `boss handoff verify old-reset-id`.",
            None,
            Vec::new(),
        )
        .unwrap();
    let stale_auth = intent
        .append_queued(
            PromptOrigin::Engine,
            "[Boss handoff authorization id=old-auth-id] Run `boss handoff verify --authorization old-auth-id`.",
            None,
            Vec::new(),
        )
        .unwrap();
    let live_auth = intent
        .append_queued(
            PromptOrigin::Engine,
            "[Boss handoff authorization id=still-held-id] Run `boss handoff verify --authorization still-held-id`.",
            None,
            Vec::new(),
        )
        .unwrap();
    let nudge = intent
        .append_queued(
            PromptOrigin::Engine,
            "Your coordinator instructions changed since this session started.",
            None,
            Vec::new(),
        )
        .unwrap();
    let operator = intent
        .append_queued(
            PromptOrigin::Operator,
            "operator message across restart",
            Some("op-survive".to_owned()),
            Vec::new(),
        )
        .unwrap();
    drop(intent);

    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, true);
    let checker: AuthorizationPendingChecker = Arc::new(|id, token| id == "still-held-id" && token == "tok-restart");
    let tuning = ServiceTuning::builder()
        .stale_prompt_filter(stale_prompt_filter("tok-restart".to_owned(), Some(checker)))
        .build();
    let service = start_live_service(generation.clone(), host.socket_path.clone(), tuning).await;

    // Wait for the 3 surviving prompts (live_auth, nudge, operator) to be sent.
    let sent = host.wait_for_prompt_count(3).await;
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent[0].1.contains("still-held-id"), "live auth preserved: {sent:?}");
    assert!(
        sent[1].1.contains("Your coordinator instructions changed"),
        "nudge preserved: {sent:?}"
    );
    assert_eq!(sent[2].1, "operator message across restart");
    assert!(
        !sent
            .iter()
            .any(|(_, text)| text.contains("old-reset-id") || text.contains("old-auth-id")),
        "stale reset and authorization prompts must never be sent after restart: {sent:?}"
    );

    let intents = read_intent_file_if_exists(&generation.intent_path()).unwrap();
    for stale_id in [stale_reset.intent_id(), stale_auth.intent_id()] {
        assert!(
            intents.iter().any(|rec| matches!(
                rec.kind,
                IntentRecordKind::Withdrawn {
                    intent_id,
                    reason: WithdrawReason::StaleOnRestart,
                } if intent_id == stale_id
            )),
            "expected StaleOnRestart withdrawal for intent {stale_id}: {intents:?}"
        );
    }
    for kept_id in [live_auth.intent_id(), nudge.intent_id(), operator.intent_id()] {
        assert!(
            !intents
                .iter()
                .any(|rec| matches!(rec.kind, IntentRecordKind::Withdrawn { intent_id, .. } if intent_id == kept_id)),
            "non-stale intent {kept_id} must not be withdrawn"
        );
    }

    service.shutdown().await;
}

#[test]
fn prompt_change_nudge_on_chat_backend_is_queued_and_delivered_at_turn_boundary() {
    let _audit = crate::audit::lock_audit_globals_for_tests();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let audit_path = crate::audit::default_audit_log_path().unwrap();
        let before_len = std::fs::read_to_string(&audit_path).map(|s| s.len()).unwrap_or(0);
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("boss-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("CLAUDE.md"), "prompt v1").unwrap();

        let sock_dir = temp.path().join("sock");
        std::fs::create_dir_all(&sock_dir).unwrap();
        let store_root = temp.path().join("store");
        let generation = GenerationStore::new(store_root.clone()).create().unwrap();
        std::fs::write(generation.dir().join("setup-complete"), b"").unwrap();
        let initial = session_established_records();
        write_initial_wire_records(&generation.wire_path(), &initial);
        let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
        let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

        // Make the coordinator busy on an operator turn.
        service
            .send_operator_message("busy during upgrade".to_owned(), "op-busy".to_owned())
            .await
            .unwrap();
        let first = host.wait_for_prompt_count(1).await;

        let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_backend(
            COORDINATOR_SESSION_NAME,
            "tok-nudge",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (Some(generation.id()), None, None),
        )
        .unwrap();
        db.record_coordinator_tmux_session_created("tok-nudge").unwrap();
        let hash_v1 = super::super::hash_rendered_prompt(&session_dir).unwrap();
        db.set_metadata(super::super::PROMPT_NUDGE_HASH_KEY, &hash_v1).unwrap();

        // Update CLAUDE.md while the coordinator is mid-turn: the nudge is queued
        // durably, attach returns without waiting for the turn, and the hash advances.
        std::fs::write(session_dir.join("CLAUDE.md"), "prompt v2").unwrap();
        let tmux = stub_tmux("tok-nudge");
        let docs = Arc::new(boss_engine_design_docs::DesignDocsService::new(
            temp.path().join("docs-cache"),
        ));
        let chat_ctx = ChatLaunchContext::builder()
            .host_socket_path_override(host.socket_path.clone())
            .generation_store_root_override(store_root.clone())
            .preflight_override(Arc::new(DummyPreflight))
            .live_service(service.clone())
            .build();
        let spawn = CoordinatorSpawn::builder()
            .work_db(&db)
            .tmux(&tmux)
            .create_tmux(&tmux)
            .model("opus")
            .working_directory(&session_dir)
            .version_probe(&NoneProbe)
            .design_docs(&docs)
            .backend(CoordinatorBackend::Chat)
            .chat(&chat_ctx)
            .build();
        let lock = tokio::sync::Mutex::new(());
        let guard = lock.lock().await;
        let attach = ensure_for_attach_with_chat(&spawn);
        tokio::time::timeout(Duration::from_secs(5), attach)
            .await
            .expect("attach must not wait on the mid-turn coordinator")
            .unwrap();
        drop(guard);
        assert!(
            lock.try_lock().is_ok(),
            "confirmation must not retain the lifecycle lock"
        );
        assert_ne!(
            db.get_metadata(super::super::PROMPT_NUDGE_HASH_KEY).unwrap(),
            Some(hash_v1),
            "queued nudge must advance PROMPT_NUDGE_HASH_KEY"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(host.sent_prompts().len(), 1, "nudge must wait for the turn boundary");

        let log = std::fs::read_to_string(&audit_path).unwrap();
        let events: Vec<Value> = log[before_len..]
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            events
                .iter()
                .any(|v| v["event"] == "coordinator_prompt_nudge" && v["outcome"] == "queued")
        );
        assert!(
            !events
                .iter()
                .any(|v| v["event"] == "coordinator_prompt_nudge" && v["outcome"] == "delivered")
        );
        assert!(!events.iter().any(|v| v["event"] == CHAT_DELIVERY_STAGE_EVENT
            && v["spawn_token"] == "tok-nudge"
            && v["stage"] == "prompt_sent"));

        // Finish the active turn: the nudge is delivered at the boundary, not withdrawn.
        host.set_auto_reply(true);
        host.finish_prompt(first[0].0);
        let sent = host.wait_for_prompt_count(2).await;
        assert!(sent[1].1.contains("Your coordinator instructions changed"));

        service.shutdown().await;
    });
}

#[test]
fn chat_delivery_records_equivalent_audit_stages() {
    let _audit = crate::audit::lock_audit_globals_for_tests();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let temp = tempfile::tempdir().unwrap();
        let audit_path = crate::audit::default_audit_log_path().expect("test process resolves isolated audit path");
        let before_len = std::fs::read_to_string(&audit_path).map(|s| s.len()).unwrap_or(0);
        let sock_dir = temp.path().join("sock");
        std::fs::create_dir_all(&sock_dir).unwrap();
        let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
        let initial = session_established_records();
        write_initial_wire_records(&generation.wire_path(), &initial);
        let host = MockHost::start(&sock_dir, generation.wire_path(), initial, true);
        let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

        let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_secs(2));
        let tmux = stub_tmux("tok-audit");
        let record = chat_record("tok-audit", generation.id());
        let lock = tokio::sync::Mutex::new(());
        let guard = lock.lock().await;
        let turn_ended = delivery
            .deliver_locked(&tmux, &record, "audit check", guard)
            .await
            .unwrap();
        turn_ended.await;

        let log = std::fs::read_to_string(&audit_path).unwrap();
        let stages: Vec<String> = log[before_len..]
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["event"] == CHAT_DELIVERY_STAGE_EVENT && v["spawn_token"] == "tok-audit")
            .filter_map(|v| v["stage"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            stages,
            vec![
                "service_resolved",
                "intent_queued",
                "lifecycle_lock_released",
                "prompt_sent"
            ]
        );

        service.shutdown().await;
    });
}

/// A host that stops reading must not hold the lifecycle lock or the caller
/// past the delivery deadline, and the prompt whose write stalled must never
/// reach the host after the deadline has passed.
#[tokio::test]
async fn stalled_host_write_releases_the_lock_fails_at_the_deadline_and_never_dispatches_late() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, true);
    let tuning = ServiceTuning::builder()
        .write_timeout(Duration::from_millis(150))
        .build();
    let service = start_live_service(generation.clone(), host.socket_path.clone(), tuning).await;

    host.pause_reads();
    // Large enough to overflow the socket buffers, so the write cannot finish
    // while the host is not reading.
    let prompt = format!("{RESET_REQUEST_MARKER_PREFIX}stalled] {}", "x".repeat(2 * 1024 * 1024));
    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_millis(500));
    let tmux = stub_tmux("tok-stall");
    let record = chat_record("tok-stall", generation.id());
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let started = std::time::Instant::now();
    let deliver = {
        let lock = lock.clone();
        tokio::spawn(async move {
            let guard = lock.lock().await;
            delivery
                .deliver_locked(&tmux, &record, &prompt, guard)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    };

    // Acceptance releases the lifecycle lock while the write is still stalled.
    tokio::time::timeout(Duration::from_millis(100), async {
        loop {
            if lock.try_lock().is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("lifecycle lock must be released at acceptance, not after the stalled write");

    let error = tokio::time::timeout(Duration::from_secs(25), deliver)
        .await
        .expect("a stalled host must not hang the delivery")
        .unwrap()
        .unwrap_err();
    assert!(error.contains("delivery deadline"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "failure must be bounded: {:?}",
        started.elapsed()
    );

    // Let the host read again: whatever the service writes after reconnecting
    // must not include the prompt whose delivery already failed.
    host.resume_reads();
    service
        .send_operator_message("after the stall".to_owned(), "op-after-stall".to_owned())
        .await
        .unwrap();
    let prompts = host.wait_for_prompt_count(1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let prompts_after = host.sent_prompts();
    assert!(
        prompts_after
            .iter()
            .all(|(_, text)| !text.starts_with(RESET_REQUEST_MARKER_PREFIX)),
        "the failed reset must never be dispatched late: {} prompts, first {:?}",
        prompts_after.len(),
        prompts.first().map(|(id, _)| id)
    );
    assert_eq!(prompts_after.last().unwrap().1, "after the stall");

    service.shutdown().await;
}

/// A prompt already written to the host cannot be withdrawn. When its wire
/// echo is withheld past the deadline the failure says it may still run, does
/// not claim a withdrawal, and the prompt does reach the agent.
#[tokio::test]
async fn dispatched_prompt_without_echo_is_reported_unconfirmed_not_withdrawn() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = MockHost::start(&sock_dir, generation.wire_path(), initial, false);
    host.hold_prompt_echoes();
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_millis(200));
    let tmux = stub_tmux("tok-unconfirmed");
    let record = chat_record("tok-unconfirmed", generation.id());
    let lock = tokio::sync::Mutex::new(());
    let guard = lock.lock().await;
    let error = delivery
        .deliver_locked(&tmux, &record, "unechoed reset", guard)
        .await
        .map(|_| ())
        .unwrap_err()
        .to_string();

    assert!(error.contains("delivery deadline"), "{error}");
    assert!(error.contains("may still run"), "{error}");
    assert!(
        !error.contains("withdrawn from the queue"),
        "a prompt already on the wire must not be reported as withdrawn: {error}"
    );
    let prompts = host.wait_for_prompt_count(1).await;
    assert_eq!(prompts[0].1, "unechoed reset", "the prompt did reach the agent");

    host.release_prompt_echoes();
    service.shutdown().await;
}

/// The echo arriving inside the short grace after the deadline confirms the
/// delivery instead of failing it.
#[tokio::test]
async fn echo_arriving_within_the_grace_after_the_deadline_confirms_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let sock_dir = temp.path().join("sock");
    std::fs::create_dir_all(&sock_dir).unwrap();
    let generation = GenerationStore::new(temp.path().join("store")).create().unwrap();
    let initial = session_established_records();
    write_initial_wire_records(&generation.wire_path(), &initial);
    let host = Arc::new(MockHost::start(&sock_dir, generation.wire_path(), initial, false));
    host.hold_prompt_echoes();
    let service = start_live_service(generation.clone(), host.socket_path.clone(), ServiceTuning::default()).await;

    let delivery = ChatDelivery::with_timeout(service.clone(), Duration::from_millis(200));
    let tmux = stub_tmux("tok-grace");
    let record = chat_record("tok-grace", generation.id());
    let lock = tokio::sync::Mutex::new(());
    let guard = lock.lock().await;
    let releaser = {
        let host = host.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            host.release_prompt_echoes();
        })
    };
    delivery
        .deliver_locked(&tmux, &record, "late echo reset", guard)
        .await
        .map(|_| ())
        .expect("an echo inside the grace window must confirm the delivery");
    releaser.await.unwrap();

    service.shutdown().await;
}

/// The reset and authorization prompts the engine really builds carry ids the
/// extractors recover, so the stale-prompt filter and the markers cannot drift
/// from the prompt formats.
#[test]
fn generated_reset_prompt_round_trips_through_its_id_extractor() {
    let prompt = super::reset_handoff::handoff_request_prompt("req-123", "secret-authorization");
    assert!(prompt.starts_with(RESET_REQUEST_MARKER_PREFIX), "{prompt}");
    assert_eq!(extract_reset_request_id(&prompt), Some("req-123"));
}

#[test]
fn engine_message_kind_follows_the_engine_composed_marker() {
    assert_eq!(
        engine_message_kind("[Boss handoff authorization id=a1] verify"),
        Some(CoordinatorChatEngineMessageKind::HandoffAuthorization)
    );
    assert_eq!(
        engine_message_kind("[Boss reset request id=r1] reset"),
        Some(CoordinatorChatEngineMessageKind::ResetRequest)
    );
    assert_eq!(engine_message_kind("Session start brief"), None);
}
