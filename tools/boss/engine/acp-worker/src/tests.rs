use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use boss_acp_client::JsonRpcMessage;
use boss_acp_client::connection::{Connection, ConnectionOptions};
use boss_acp_client::journal::{Direction, WireRecord, read_records};
use boss_acp_client::schema::RequestId;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::session::LiveBridge;
use crate::{
    AcpControllerTuning, AcpHostEndpoint, AcpSessionConfig, AcpSessionInfo, AcpStopReason, AcpTakeoverConfig,
    AcpWorkerController, AcpWorkerError, AcpWorkerEvent, ActorStart, CloseOutcome, PromptPriority, WorkerPromptQueue,
    build_initialize_request, build_new_session_request, replay_journal_records,
};

const STEP_TIMEOUT: Duration = Duration::from_secs(15);

fn current_pid() -> libc::pid_t {
    libc::pid_t::try_from(std::process::id()).expect("current pid fits in pid_t")
}

fn private_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create tempdir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700 tempdir");
    dir
}

fn mock_agent_bin() -> PathBuf {
    PathBuf::from(
        std::env::var("BOSS_ACP_WORKER_MOCK_AGENT")
            .expect("BOSS_ACP_WORKER_MOCK_AGENT is not set; run tests via bazel test"),
    )
}

fn fast_tuning() -> AcpControllerTuning {
    AcpControllerTuning::builder()
        .connect_timeout(Duration::from_secs(5))
        .takeover_timeout(Duration::from_secs(5))
        .request_timeout(Duration::from_secs(5))
        .write_timeout(Duration::from_secs(3))
        .close_timeout(Duration::from_secs(5))
        .build()
}

struct RunningHost {
    dir: tempfile::TempDir,
    socket: PathBuf,
    journal: PathBuf,
    transcript: PathBuf,
    task: Option<JoinHandle<std::io::Result<i32>>>,
}

impl RunningHost {
    async fn start(agent_args: &[&str]) -> Self {
        let dir = private_tempdir();
        let socket = dir.path().join("acp.sock");
        let journal = dir.path().join("acp-journal.jsonl");
        let transcript = dir.path().join("agent-transcript.jsonl");

        let mut command: Vec<OsString> = vec![
            mock_agent_bin().into_os_string(),
            OsString::from("--transcript-out"),
            transcript.clone().into_os_string(),
        ];
        command.extend(agent_args.iter().map(OsString::from));

        let task = tokio::spawn(boss_agent_host::run(boss_agent_host::Config {
            socket_path: socket.clone(),
            journal_path: journal.clone(),
            command,
        }));

        tokio::time::timeout(STEP_TIMEOUT, async {
            while UnixStream::connect(&socket).await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("boss-agent-host binds socket");

        Self {
            dir,
            socket,
            journal,
            transcript,
            task: Some(task),
        }
    }

    fn endpoint(&self) -> AcpHostEndpoint {
        AcpHostEndpoint::new(&self.socket, current_pid())
    }

    fn cwd(&self) -> &Path {
        self.dir.path()
    }

    fn journal_records(&self) -> Vec<WireRecord> {
        let file = fs::File::open(&self.journal).expect("open journal");
        read_records(std::io::BufReader::new(file)).expect("read journal records")
    }

    fn received_requests(&self) -> Vec<Value> {
        let text = fs::read_to_string(&self.transcript).unwrap_or_default();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).expect("valid json line"))
            .collect()
    }

    async fn finish(&mut self) -> i32 {
        let task = self.task.take().expect("host task already joined");
        tokio::time::timeout(STEP_TIMEOUT, task)
            .await
            .expect("host finishes")
            .expect("host task join")
            .expect("host exits cleanly")
    }
}

impl Drop for RunningHost {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn wire_record(seq: u64, dir: Direction, value: Value) -> WireRecord {
    WireRecord {
        seq,
        ts_ms: 1_795_000_000_000 + seq,
        dir,
        line: value.to_string(),
        invalid: None,
    }
}

// ── Unit tests: WorkerPromptQueue ────────────────────────────────────────────

#[test]
fn queue_enforces_single_flight_and_fifo_normal_order() {
    let mut queue = WorkerPromptQueue::new();
    assert!(!queue.is_busy());
    assert!(!queue.can_dispatch());

    let p1 = queue.enqueue("brief", PromptPriority::Normal);
    let p2 = queue.enqueue("follow-up-1", PromptPriority::Normal);
    let p3 = queue.enqueue("follow-up-2", PromptPriority::Normal);
    assert!(!p1.should_cancel_active_turn);
    assert!(!p2.should_cancel_active_turn);
    assert!(!p3.should_cancel_active_turn);
    assert_eq!(queue.queued_len(), 3);
    assert!(queue.can_dispatch());

    let first = queue.pop_next_for_dispatch().expect("pop first");
    assert_eq!(first.text, "brief");
    queue.mark_in_flight(first, RequestId::Number(10));
    assert!(queue.is_busy());
    assert!(!queue.can_dispatch());
    assert!(
        queue.pop_next_for_dispatch().is_none(),
        "single-flight blocks second pop"
    );

    queue.note_wire_prompt_seq(&RequestId::Number(10), 42);
    assert_eq!(queue.in_flight().unwrap().wire_seq, Some(42));

    let done = queue
        .note_prompt_finished(&RequestId::Number(10))
        .expect("finish first");
    assert_eq!(done.prompt_id, Some(p1.prompt_id));
    assert!(!queue.is_busy());

    let second = queue.pop_next_for_dispatch().expect("pop second");
    assert_eq!(second.prompt_id, p2.prompt_id);
    assert_eq!(second.text, "follow-up-1");
    queue.mark_in_flight(second, RequestId::Number(11));
    queue
        .note_prompt_finished(&RequestId::Number(11))
        .expect("finish second");

    let third = queue.pop_next_for_dispatch().expect("pop third");
    assert_eq!(third.prompt_id, p3.prompt_id);
    assert_eq!(third.text, "follow-up-2");
}

#[test]
fn queue_prioritizes_urgent_prompts_and_triggers_cancel_once() {
    let mut queue = WorkerPromptQueue::new();
    let active = queue.enqueue("initial", PromptPriority::Normal);
    let popped = queue.pop_next_for_dispatch().unwrap();
    queue.mark_in_flight(popped, RequestId::Number(1));

    let normal = queue.enqueue("normal-queued", PromptPriority::Normal);
    assert!(!normal.should_cancel_active_turn);

    let urgent1 = queue.enqueue("urgent-1", PromptPriority::Urgent);
    assert!(urgent1.should_cancel_active_turn);
    assert!(queue.cancel_requested());

    // A second urgent prompt does not re-trigger cancel for the same active turn.
    let urgent2 = queue.enqueue("urgent-2", PromptPriority::Urgent);
    assert!(!urgent2.should_cancel_active_turn);
    assert!(!queue.request_cancel());

    let order: Vec<u64> = queue.queued().iter().map(|entry| entry.prompt_id).collect();
    assert_eq!(order, vec![urgent1.prompt_id, urgent2.prompt_id, normal.prompt_id]);

    // Completing the cancelled turn resets cancel_requested.
    let finished = queue.note_prompt_finished(&RequestId::Number(1)).unwrap();
    assert_eq!(finished.prompt_id, Some(active.prompt_id));
    assert!(!queue.cancel_requested());
}

#[test]
fn queue_withdraw_removes_queued_but_never_in_flight() {
    let mut queue = WorkerPromptQueue::new();
    let p1 = queue.enqueue("in-flight", PromptPriority::Normal);
    let p2 = queue.enqueue("queued", PromptPriority::Normal);

    let popped = queue.pop_next_for_dispatch().unwrap();
    queue.mark_in_flight(popped, RequestId::Number(1));

    assert!(queue.withdraw(p1.prompt_id).is_none(), "in-flight cannot be withdrawn");
    let removed = queue.withdraw(p2.prompt_id).expect("queued prompt withdrawn");
    assert_eq!(removed.text, "queued");
    assert_eq!(queue.queued_len(), 0);
}

#[test]
fn queue_tracks_external_takeover_prompt_and_clears_on_response() {
    let mut queue = WorkerPromptQueue::new();
    queue.track_external_in_flight(RequestId::Number(7), Some(15), false);
    assert!(queue.is_busy());
    assert_eq!(queue.in_flight().unwrap().prompt_id, None);
    assert_eq!(queue.in_flight().unwrap().wire_seq, Some(15));

    queue.enqueue("after-takeover", PromptPriority::Normal);
    assert!(queue.pop_next_for_dispatch().is_none());

    // String "7" must not match numeric 7.
    assert!(queue.note_prompt_finished(&RequestId::Str("7".into())).is_none());
    assert!(queue.is_busy());

    let done = queue.note_prompt_finished(&RequestId::Number(7)).unwrap();
    assert_eq!(done.prompt_id, None);
    assert!(queue.can_dispatch());
}

// ── Unit tests: StopReason, wire shapes, journal replay ──────────────────────

#[test]
fn stop_reason_maps_to_boss_protocol_and_identifies_max_tokens() {
    assert_eq!(
        AcpStopReason::EndTurn.to_boss_stop_reason(),
        boss_protocol::StopReason::Completed
    );
    assert_eq!(
        AcpStopReason::Cancelled.to_boss_stop_reason(),
        boss_protocol::StopReason::Interrupted
    );
    assert_eq!(
        AcpStopReason::MaxTokens.to_boss_stop_reason(),
        boss_protocol::StopReason::Other
    );
    assert!(AcpStopReason::MaxTokens.is_max_tokens());
    assert!(!AcpStopReason::EndTurn.is_max_tokens());
    assert_eq!(AcpStopReason::from_wire_str("max_tokens"), AcpStopReason::MaxTokens);
}

#[test]
fn initialize_and_new_session_request_wire_shapes() {
    let config = AcpSessionConfig::builder()
        .cwd(PathBuf::from("/tmp/workspace"))
        .session_title("boss-exec-123")
        .expected_agent_version("9.9.9")
        .expected_model_option("provider/model-a")
        .build();

    let (init_method, init_params) = build_initialize_request(&config)
        .to_untyped_message()
        .unwrap()
        .into_parts();
    assert_eq!(init_method, "initialize");
    assert_eq!(init_params["protocolVersion"], 1);
    assert_eq!(init_params["clientCapabilities"]["fs"]["readTextFile"], false);
    assert_eq!(init_params["clientCapabilities"]["fs"]["writeTextFile"], false);
    assert_eq!(init_params["clientCapabilities"]["terminal"], false);

    let (new_method, new_params) = build_new_session_request(&config)
        .to_untyped_message()
        .unwrap()
        .into_parts();
    assert_eq!(new_method, "session/new");
    assert_eq!(new_params["cwd"], "/tmp/workspace");
    assert_eq!(new_params["mcpServers"], json!([]));
    assert_eq!(new_params["_meta"]["title"], "boss-exec-123");
}

#[test]
fn replay_reconstructs_session_metadata_and_unanswered_prompts() {
    let records = vec![
        wire_record(
            1,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        ),
        wire_record(
            2,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": 1,
                    "agentInfo": {"name": "runtime-x", "version": "3.1.4"},
                    "agentCapabilities": {"sessionCapabilities": {"close": {}}}
                }
            }),
        ),
        wire_record(
            3,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/tmp", "mcpServers": []}}),
        ),
        wire_record(
            4,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "sessionId": "sess-replay-1",
                    "configOptions": [{"id": "model", "currentValue": "model-a"}]
                }
            }),
        ),
        wire_record(
            5,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {"sessionId": "sess-replay-1", "prompt": [{"type": "text", "text": "turn 1"}]}}),
        ),
        wire_record(
            6,
            Direction::FromAgent,
            json!({"jsonrpc": "2.0", "id": 3, "result": {"stopReason": "end_turn"}}),
        ),
        wire_record(
            7,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 4, "method": "session/prompt", "params": {"sessionId": "sess-replay-1", "prompt": [{"type": "text", "text": "turn 2"}]}}),
        ),
        wire_record(
            8,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "sess-replay-1"}}),
        ),
    ];

    let replay = replay_journal_records(&records);
    assert_eq!(replay.last_seq, 8);
    assert_eq!(replay.next_request_id(), 5);
    assert_eq!(replay.session_id.as_deref(), Some("sess-replay-1"));
    assert_eq!(replay.agent_name.as_deref(), Some("runtime-x"));
    assert_eq!(replay.agent_version.as_deref(), Some("3.1.4"));
    assert!(replay.supports_session_close);
    assert_eq!(replay.selected_model.as_deref(), Some("model-a"));
    assert_eq!(replay.completed_turns.len(), 1);
    assert_eq!(replay.completed_turns[0].stop_reason, AcpStopReason::EndTurn);
    assert_eq!(replay.in_flight_prompts.len(), 1);
    assert_eq!(replay.in_flight_prompts[0].id, RequestId::Number(4));
    assert!(replay.cancel_sent_for_active_turn);

    let info = replay.into_session_info(None).unwrap();
    assert_eq!(info.session_id, "sess-replay-1");
    assert!(info.supports_session_close);
}

// ── End-to-end boss-agent-host + mock ACP agent tests ────────────────────────

#[tokio::test]
async fn handshake_succeeds_with_caller_version_title_and_model_option_update() {
    let mut host = RunningHost::start(&[
        "--agent-name",
        "generic-acp",
        "--agent-version",
        "4.2.1",
        "--initial-model",
        "default-model",
        "--supports-close",
        "true",
    ])
    .await;

    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-worker-session-1")
        .expected_agent_version("4.2.1")
        .expected_model_option("target-model-v1")
        .build();

    let controller = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .expect("handshake succeeds");

    assert_eq!(controller.session_info().session_id, "sess-mock-1");
    assert_eq!(controller.session_info().protocol_version, 1);
    assert_eq!(controller.session_info().agent_name.as_deref(), Some("generic-acp"));
    assert_eq!(controller.session_info().agent_version.as_deref(), Some("4.2.1"));
    assert!(controller.session_info().supports_session_close);
    assert_eq!(
        controller.session_info().selected_model.as_deref(),
        Some("target-model-v1")
    );

    let outcome = controller.close().await.expect("orderly close");
    assert_eq!(outcome, CloseOutcome::SessionClosed);
    assert_eq!(host.finish().await, 0);

    let requests = host.received_requests();
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|req| req.get("method").and_then(Value::as_str))
        .collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/close"
        ]
    );
    assert_eq!(requests[1]["params"]["_meta"]["title"], "boss-worker-session-1");
    assert_eq!(requests[2]["params"]["configId"], "model");
    assert_eq!(requests[2]["params"]["value"], "target-model-v1");
}

#[tokio::test]
async fn handshake_rejects_unsupported_protocol_version() {
    let host = RunningHost::start(&["--protocol-version", "2"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-bad-proto")
        .build();

    let err = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .err()
        .expect("must fail on protocolVersion != 1");
    assert!(
        matches!(
            err,
            AcpWorkerError::UnsupportedProtocolVersion { expected: 1, actual: 2 }
        ),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn handshake_enforces_optional_expected_agent_version() {
    // Mismatched version fails closed.
    let host = RunningHost::start(&["--agent-version", "1.0.0"]).await;
    let strict = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-strict-version")
        .expected_agent_version("2.0.0")
        .build();
    let err = AcpWorkerController::connect_and_initialize(&host.endpoint(), &strict, fast_tuning())
        .await
        .err()
        .expect("must reject mismatched version");
    assert!(
        matches!(
            err,
            AcpWorkerError::AgentVersionMismatch { ref expected, ref actual }
            if expected == "2.0.0" && actual.as_deref() == Some("1.0.0")
        ),
        "unexpected error: {err}"
    );

    // Missing agentInfo fails closed when expected_agent_version is Some, but succeeds when None.
    let host_missing = RunningHost::start(&["--agent-version", "none"]).await;
    let err_missing = AcpWorkerController::connect_and_initialize(&host_missing.endpoint(), &strict, fast_tuning())
        .await
        .err()
        .expect("must reject missing agentInfo when version is required");
    assert!(matches!(
        err_missing,
        AcpWorkerError::AgentVersionMismatch { actual: None, .. }
    ));

    let permissive = AcpSessionConfig::builder()
        .cwd(host_missing.cwd().to_path_buf())
        .session_title("boss-any-version")
        .build();
    let mut host_any = RunningHost::start(&["--agent-version", "none"]).await;
    let controller = AcpWorkerController::connect_and_initialize(&host_any.endpoint(), &permissive, fast_tuning())
        .await
        .expect("None expected_agent_version admits any agent");
    assert_eq!(controller.session_info().agent_version, None);
    controller.close().await.unwrap();
    assert_eq!(host_any.finish().await, 0);
}

#[tokio::test]
async fn handshake_fails_closed_when_model_option_rejected_or_unchanged() {
    // Agent rejects session/set_config_option.
    let host_reject = RunningHost::start(&["--initial-model", "other-model", "--reject-model-set"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host_reject.cwd().to_path_buf())
        .session_title("boss-model-reject")
        .expected_model_option("target-model-v1")
        .build();
    let err = AcpWorkerController::connect_and_initialize(&host_reject.endpoint(), &config, fast_tuning())
        .await
        .err()
        .expect("must fail when set_config_option returns RPC error");
    assert!(matches!(err, AcpWorkerError::Rpc { .. }), "unexpected error: {err}");

    // Agent ignores set_config_option and returns a different currentValue.
    let host_ignore = RunningHost::start(&["--initial-model", "other-model", "--ignore-model-set"]).await;
    let err_ignore = AcpWorkerController::connect_and_initialize(&host_ignore.endpoint(), &config, fast_tuning())
        .await
        .err()
        .expect("must fail when model does not change to expected");
    assert!(
        matches!(
            err_ignore,
            AcpWorkerError::ModelOptionMismatch { ref expected, ref actual }
            if expected == "target-model-v1" && actual.as_deref() == Some("other-model")
        ),
        "unexpected error: {err_ignore}"
    );

    // When session/new already reports expected_model_option, no set_config_option RPC is needed.
    let mut host_matching = RunningHost::start(&["--initial-model", "target-model-v1"]).await;
    let controller = AcpWorkerController::connect_and_initialize(&host_matching.endpoint(), &config, fast_tuning())
        .await
        .expect("already-matching model skips set_config_option");
    assert_eq!(
        controller.session_info().selected_model.as_deref(),
        Some("target-model-v1")
    );
    controller.close().await.unwrap();
    assert_eq!(host_matching.finish().await, 0);
    let requests = host_matching.received_requests();
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|req| req.get("method").and_then(Value::as_str))
        .collect();
    assert_eq!(methods, vec!["initialize", "session/new", "session/close"]);
}

#[tokio::test]
async fn single_flight_brief_and_followup_prompts_execute_strictly_in_order() {
    let mut host = RunningHost::start(&[]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-single-flight")
        .build();
    let controller = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();

    let gate_file = host.cwd().join("release-turn-1");
    let mut brief = controller
        .send_brief(format!("gate:{}", gate_file.display()))
        .await
        .unwrap();
    let dispatched = brief.wait_dispatched().await.unwrap();
    assert!(dispatched.wire_seq.is_some());
    assert!(controller.is_busy());

    let follow1 = controller
        .enqueue_prompt("max_tokens:turn-2", PromptPriority::Normal)
        .await
        .unwrap();
    let follow2 = controller
        .enqueue_prompt("final-turn-3", PromptPriority::Normal)
        .await
        .unwrap();
    let withdrawn = controller
        .enqueue_prompt("never-sent", PromptPriority::Normal)
        .await
        .unwrap();
    assert!(controller.withdraw_prompt(withdrawn.prompt_id()).await.unwrap());
    assert!(matches!(
        withdrawn.wait_completed().await,
        Err(AcpWorkerError::PromptWithdrawn)
    ));
    assert_eq!(controller.queued_len(), 2);

    // Release turn 1; follow1 and follow2 must run sequentially with zero overlap.
    fs::write(&gate_file, b"go").unwrap();
    let r1 = tokio::time::timeout(STEP_TIMEOUT, brief.wait_completed())
        .await
        .unwrap()
        .unwrap();
    let r2 = tokio::time::timeout(STEP_TIMEOUT, follow1.wait_completed())
        .await
        .unwrap()
        .unwrap();
    let r3 = tokio::time::timeout(STEP_TIMEOUT, follow2.wait_completed())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(r1.stop_reason, AcpStopReason::EndTurn);
    assert_eq!(r2.stop_reason, AcpStopReason::MaxTokens);
    assert!(r2.stop_reason.is_max_tokens());
    assert_eq!(r3.stop_reason, AcpStopReason::EndTurn);

    controller.wait_idle().await.unwrap();
    controller.close().await.unwrap();
    assert_eq!(host.finish().await, 0);

    let prompt_texts: Vec<String> = host
        .received_requests()
        .into_iter()
        .filter(|req| req.get("method").and_then(Value::as_str) == Some("session/prompt"))
        .filter_map(|req| {
            req.pointer("/params/prompt/0/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        prompt_texts,
        vec![
            format!("gate:{}", gate_file.display()),
            "max_tokens:turn-2".to_owned(),
            "final-turn-3".to_owned(),
        ]
    );
}

#[tokio::test]
async fn mid_turn_cancel_and_urgent_prompt_steering() {
    let mut host = RunningHost::start(&[]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-cancel-test")
        .build();
    let controller = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();

    // 1. Explicit mid-turn session/cancel.
    let mut turn1 = controller.send_brief("wait_cancel:first").await.unwrap();
    turn1.wait_dispatched().await.unwrap();
    assert!(controller.cancel_active_turn().await.unwrap());
    // Repeated cancel for the same active turn is idempotent (returns false).
    assert!(!controller.cancel_active_turn().await.unwrap());
    let out1 = tokio::time::timeout(STEP_TIMEOUT, turn1.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out1.stop_reason, AcpStopReason::Cancelled);
    assert_eq!(
        out1.stop_reason.to_boss_stop_reason(),
        boss_protocol::StopReason::Interrupted
    );

    // 2. Urgent prompt interrupts active turn and jumps ahead of queued normal prompt.
    let mut turn2 = controller.send_brief("wait_cancel:second").await.unwrap();
    turn2.wait_dispatched().await.unwrap();

    let normal_after = controller
        .enqueue_prompt("normal-after", PromptPriority::Normal)
        .await
        .unwrap();
    let urgent_now = controller
        .enqueue_prompt("urgent-now", PromptPriority::Urgent)
        .await
        .unwrap();

    let out2 = tokio::time::timeout(STEP_TIMEOUT, turn2.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out2.stop_reason, AcpStopReason::Cancelled);

    let out_urgent = tokio::time::timeout(STEP_TIMEOUT, urgent_now.wait_completed())
        .await
        .unwrap()
        .unwrap();
    let out_normal = tokio::time::timeout(STEP_TIMEOUT, normal_after.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out_urgent.stop_reason, AcpStopReason::EndTurn);
    assert_eq!(out_normal.stop_reason, AcpStopReason::EndTurn);

    controller.close().await.unwrap();
    assert_eq!(host.finish().await, 0);

    let prompt_texts: Vec<String> = host
        .received_requests()
        .into_iter()
        .filter(|req| req.get("method").and_then(Value::as_str) == Some("session/prompt"))
        .filter_map(|req| {
            req.pointer("/params/prompt/0/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        prompt_texts,
        vec!["wait_cancel:first", "wait_cancel:second", "urgent-now", "normal-after"]
    );
}

#[tokio::test]
async fn graceful_close_skips_session_close_when_capability_absent() {
    let host = RunningHost::start(&["--supports-close", "false"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-no-close-cap")
        .build();
    let controller = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();
    assert!(!controller.session_info().supports_session_close);

    let outcome = controller.close().await.unwrap();
    assert_eq!(outcome, CloseOutcome::ClosedWithoutRpc);

    let requests = host.received_requests();
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|req| req.get("method").and_then(Value::as_str))
        .collect();
    assert_eq!(methods, vec!["initialize", "session/new"]);
}

#[tokio::test]
async fn takeover_replays_full_journal_and_resumes_in_flight_prompt() {
    let mut host = RunningHost::start(&["--agent-version", "5.0.0"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-takeover-full")
        .expected_agent_version("5.0.0")
        .build();

    let client1 = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();

    let gate_file = host.cwd().join("release-takeover");
    let mut turn1 = client1
        .send_brief(format!("gate:{}", gate_file.display()))
        .await
        .unwrap();
    let dispatched1 = turn1.wait_dispatched().await.unwrap();
    let pre_restart_id = dispatched1.request_id.clone();

    // Simulate engine crash/restart without sending session/close or session/cancel.
    client1.disconnect().await;

    // Client 2 takes over with full replay from seq 1.
    let client2 = AcpWorkerController::takeover(
        &host.endpoint(),
        &AcpTakeoverConfig::builder().replay_from(1).build(),
        fast_tuning(),
    )
    .await
    .expect("takeover succeeds");

    assert_eq!(client2.session_info().session_id, "sess-mock-1");
    assert_eq!(client2.session_info().agent_version.as_deref(), Some("5.0.0"));
    assert!(client2.session_info().supports_session_close);
    assert!(client2.is_busy(), "in-flight pre-restart prompt must keep queue busy");

    let mut events = client2.subscribe();

    // Queue a follow-up prompt while the pre-restart turn is still running.
    let mut followup = client2
        .enqueue_prompt("post-takeover-followup", PromptPriority::Normal)
        .await
        .unwrap();
    assert_eq!(client2.queued_len(), 1);

    // Release the pre-restart turn and verify client 2 receives its completion
    // before dispatching the follow-up prompt with a non-colliding request id.
    fs::write(&gate_file, b"go").unwrap();

    let pre_restart_outcome = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            match events.recv().await.expect("event stream open") {
                AcpWorkerEvent::TurnCompleted(outcome) if outcome.request_id == pre_restart_id => {
                    break outcome;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("pre-restart turn completes on client2");
    assert_eq!(pre_restart_outcome.stop_reason, AcpStopReason::EndTurn);
    assert_eq!(pre_restart_outcome.prompt_id, None);

    let dispatched2 = tokio::time::timeout(STEP_TIMEOUT, followup.wait_dispatched())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        dispatched2.request_id, pre_restart_id,
        "takeover client must allocate request ids strictly above prior client"
    );

    let followup_outcome = tokio::time::timeout(STEP_TIMEOUT, followup.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(followup_outcome.stop_reason, AcpStopReason::EndTurn);

    assert_eq!(client2.close().await.unwrap(), CloseOutcome::SessionClosed);
    assert_eq!(host.finish().await, 0);

    let requests = host.received_requests();
    let init_count = requests
        .iter()
        .filter(|req| req.get("method").and_then(Value::as_str) == Some("initialize"))
        .count();
    let new_count = requests
        .iter()
        .filter(|req| req.get("method").and_then(Value::as_str) == Some("session/new"))
        .count();
    assert_eq!(init_count, 1, "takeover must not re-send initialize");
    assert_eq!(new_count, 1, "takeover must not re-send session/new");
}

#[tokio::test]
async fn takeover_with_incremental_replay_and_disk_journal_resumes_in_flight_prompt() {
    let mut host = RunningHost::start(&["--agent-version", "6.1.0"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-takeover-incremental")
        .expected_agent_version("6.1.0")
        .build();

    let client1 = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();
    let gate_file = host.cwd().join("release-incremental");
    let mut turn1 = client1
        .send_brief(format!("gate:{}", gate_file.display()))
        .await
        .unwrap();
    let dispatched1 = turn1.wait_dispatched().await.unwrap();
    let persisted_seq = dispatched1.wire_seq.expect("wire_seq recorded");

    // Disconnect client 1, then release the gate while nobody is connected so
    // the response lands in the journal after `persisted_seq`.
    client1.disconnect().await;
    fs::write(&gate_file, b"go").unwrap();

    // Wait until the agent's prompt response is written to boss-agent-host's journal.
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            let records = host.journal_records();
            if records
                .iter()
                .any(|rec| rec.dir == Direction::FromAgent && rec.line.contains("\"stopReason\":\"end_turn\""))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("turn 1 response lands in journal");

    // Client 2 reconnects incrementally from persisted_seq + 1 with the journal path.
    let client2 = AcpWorkerController::takeover(
        &host.endpoint(),
        &AcpTakeoverConfig::builder()
            .replay_from(persisted_seq + 1)
            .journal_path(host.journal.clone())
            .build(),
        fast_tuning(),
    )
    .await
    .expect("incremental takeover succeeds");

    assert_eq!(client2.session_info().session_id, "sess-mock-1");
    assert_eq!(client2.session_info().agent_version.as_deref(), Some("6.1.0"));
    assert!(client2.session_info().supports_session_close);
    assert!(
        !client2.is_busy(),
        "turn 1 completed during replay before takeover boundary"
    );
    assert_eq!(client2.replay_completed_turns().len(), 1);
    assert_eq!(client2.replay_completed_turns()[0].stop_reason, AcpStopReason::EndTurn);

    // Client 2 can immediately dispatch a new prompt and close cleanly.
    let turn2 = client2
        .enqueue_prompt("after-incremental", PromptPriority::Normal)
        .await
        .unwrap();
    let out2 = tokio::time::timeout(STEP_TIMEOUT, turn2.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out2.stop_reason, AcpStopReason::EndTurn);

    assert_eq!(client2.close().await.unwrap(), CloseOutcome::SessionClosed);
    assert_eq!(host.finish().await, 0);

    let requests = host.received_requests();
    let init_count = requests
        .iter()
        .filter(|req| req.get("method").and_then(Value::as_str) == Some("initialize"))
        .count();
    let new_count = requests
        .iter()
        .filter(|req| req.get("method").and_then(Value::as_str) == Some("session/new"))
        .count();
    assert_eq!(init_count, 1, "takeover must not re-send initialize");
    assert_eq!(new_count, 1, "takeover must not re-send session/new");
}

#[tokio::test]
async fn unattended_permission_request_is_answered_cancelled() {
    let mut host = RunningHost::start(&[]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-perm-test")
        .build();
    let controller = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();
    let mut events = controller.subscribe();

    let handle = controller.send_brief("permission:bash").await.unwrap();
    let outcome = tokio::time::timeout(STEP_TIMEOUT, handle.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.stop_reason, AcpStopReason::EndTurn);

    let mut saw_cancelled_perm = false;
    while let Ok(event) = events.try_recv() {
        if let AcpWorkerEvent::SessionUpdate { params, .. } = event
            && params.pointer("/update/content/text").and_then(Value::as_str) == Some("perm:cancelled")
        {
            saw_cancelled_perm = true;
        }
    }
    assert!(saw_cancelled_perm, "agent should observe cancelled permission outcome");

    controller.close().await.unwrap();
    assert_eq!(host.finish().await, 0);
}

#[test]
fn takeover_info_falls_back_to_known_session_when_replaying_tail_without_disk_journal() {
    let known = AcpSessionInfo::builder()
        .session_id("sess-known")
        .agent_name("known-agent")
        .agent_version("1.2.3")
        .supports_session_close(true)
        .selected_model("m1")
        .build();
    let replay = replay_journal_records(&[]);
    let resolved = replay.into_session_info(Some(&known)).unwrap();
    assert_eq!(resolved, known);
    assert!(matches!(
        replay.into_session_info(None),
        Err(AcpWorkerError::SessionNotEstablished)
    ));
}

#[tokio::test]
async fn takeover_fences_and_displaces_live_prior_client() {
    let mut host = RunningHost::start(&["--agent-version", "7.0.0"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-live-displace")
        .expected_agent_version("7.0.0")
        .build();

    let client1 = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();
    let mut events1 = client1.subscribe();

    let gate_file = host.cwd().join("release-displace");
    let mut turn1 = client1
        .send_brief(format!("gate:{}", gate_file.display()))
        .await
        .unwrap();
    let dispatched1 = turn1.wait_dispatched().await.unwrap();

    // Client 2 takes over while Client 1 is still connected.
    let client2 = AcpWorkerController::takeover(
        &host.endpoint(),
        &AcpTakeoverConfig::builder().replay_from(1).build(),
        fast_tuning(),
    )
    .await
    .expect("live takeover displaces client1");
    let mut events2 = client2.subscribe();
    assert!(client2.is_busy());

    // Client 1 observes disconnection after being kicked by boss-agent-host.
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            match events1.recv().await {
                Ok(AcpWorkerEvent::Disconnected { .. }) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("client1 observes displacement");

    // Client 2 receives completion of the in-flight turn once the gate opens.
    fs::write(&gate_file, b"go").unwrap();
    let outcome = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            if let Ok(AcpWorkerEvent::TurnCompleted(outcome)) = events2.recv().await
                && outcome.request_id == dispatched1.request_id
            {
                break outcome;
            }
        }
    })
    .await
    .expect("client2 receives pre-takeover turn completion");
    assert_eq!(outcome.stop_reason, AcpStopReason::EndTurn);

    assert_eq!(client2.close().await.unwrap(), CloseOutcome::SessionClosed);
    assert_eq!(host.finish().await, 0);
}

#[tokio::test]
async fn prompt_rpc_error_clears_slot_and_advances_queued_followup() {
    let mut host = RunningHost::start(&[]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-rpc-error")
        .build();
    let controller = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();

    let gate_file = host.cwd().join("release-before-err");
    let mut turn1 = controller
        .send_brief(format!("gate:{}", gate_file.display()))
        .await
        .unwrap();
    turn1.wait_dispatched().await.unwrap();

    let failing_turn = controller
        .enqueue_prompt("rpc_error:upstream throttled", PromptPriority::Normal)
        .await
        .unwrap();
    let recovery_turn = controller
        .enqueue_prompt("after-error", PromptPriority::Normal)
        .await
        .unwrap();

    fs::write(&gate_file, b"go").unwrap();
    assert_eq!(
        tokio::time::timeout(STEP_TIMEOUT, turn1.wait_completed())
            .await
            .unwrap()
            .unwrap()
            .stop_reason,
        AcpStopReason::EndTurn
    );

    let err = tokio::time::timeout(STEP_TIMEOUT, failing_turn.wait_completed())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(
            err,
            AcpWorkerError::Rpc { ref method, code: -32603, ref message }
            if method == "session/prompt" && message == "upstream throttled"
        ),
        "unexpected error: {err}"
    );

    let recovered = tokio::time::timeout(STEP_TIMEOUT, recovery_turn.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.stop_reason, AcpStopReason::EndTurn);

    controller.wait_idle().await.unwrap();
    controller.close().await.unwrap();
    assert_eq!(host.finish().await, 0);
}

#[tokio::test]
async fn takeover_times_out_when_host_never_emits_boundary() {
    use tokio::io::AsyncBufReadExt;
    use tokio::net::UnixListener;

    let dir = private_tempdir();
    let socket = dir.path().join("stalled.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, _write) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let _ = lines.next_line().await;
        // Hold the socket open without sending TAKEOVER_BOUNDARY_LINE.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let short_tuning = AcpControllerTuning::builder()
        .takeover_timeout(Duration::from_millis(120))
        .build();
    let err = AcpWorkerController::takeover(
        &AcpHostEndpoint::new(&socket, current_pid()),
        &AcpTakeoverConfig::default(),
        short_tuning,
    )
    .await
    .err()
    .expect("must time out without takeover boundary");
    assert!(matches!(err, AcpWorkerError::TakeoverTimeout { .. }), "got {err}");
    server.abort();
}

#[tokio::test]
async fn takeover_delivers_in_flight_response_bundled_after_boundary_in_same_read() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let dir = private_tempdir();
    let socket = dir.path().join("bundled.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let handshake = lines.next_line().await.unwrap().unwrap();
        assert!(handshake.contains("\"takeover\":true"), "handshake={handshake}");

        // Write pre-boundary journal records, TAKEOVER_BOUNDARY_LINE, AND the
        // live response to in-flight prompt id=3 in one coalesced socket write.
        let r1 = serde_json::to_string(&wire_record(
            1,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        ))
        .unwrap();
        let r2 = serde_json::to_string(&wire_record(
            2,
            Direction::FromAgent,
            json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}}),
        ))
        .unwrap();
        let r3 = serde_json::to_string(&wire_record(
            3,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/tmp", "mcpServers": []}}),
        ))
        .unwrap();
        let r4 = serde_json::to_string(&wire_record(
            4,
            Direction::FromAgent,
            json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "sess-bundled"}}),
        ))
        .unwrap();
        let r5 = serde_json::to_string(&wire_record(
            5,
            Direction::ToAgent,
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {"sessionId": "sess-bundled", "prompt": [{"type": "text", "text": "hi"}]}}),
        ))
        .unwrap();
        let r6_live = serde_json::to_string(&wire_record(
            6,
            Direction::FromAgent,
            json!({"jsonrpc": "2.0", "id": 3, "result": {"stopReason": "end_turn"}}),
        ))
        .unwrap();

        let payload = format!(
            "{r1}\n{r2}\n{r3}\n{r4}\n{r5}\n{}\n{r6_live}\n",
            boss_agent_host::TAKEOVER_BOUNDARY_LINE
        );
        write.write_all(payload.as_bytes()).await.unwrap();
        write.flush().await.unwrap();

        // Keep connection alive briefly until client finishes reading.
        let _ = lines.next_line().await;
    });

    let controller = AcpWorkerController::takeover(
        &AcpHostEndpoint::new(&socket, current_pid()),
        &AcpTakeoverConfig::default(),
        fast_tuning(),
    )
    .await
    .expect("takeover succeeds");
    assert_eq!(controller.session_info().session_id, "sess-bundled");

    // Because r6_live arrived after the boundary, wait_idle completes once
    // PreparedConnection delivers it to the registered PendingResponse.
    tokio::time::timeout(STEP_TIMEOUT, controller.wait_idle())
        .await
        .expect("coalesced post-boundary response resolves in-flight turn")
        .unwrap();
    assert_eq!(controller.last_seq(), 6);

    // Even when subscribing AFTER wait_idle has already observed completion,
    // the pre-subscribed initial event receiver must deliver TurnCompleted.
    let mut events = controller.subscribe();
    let completed = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            if let AcpWorkerEvent::TurnCompleted(outcome) = events.recv().await.expect("event stream open") {
                break outcome;
            }
        }
    })
    .await
    .expect("TurnCompleted must not be dropped before first subscribe");
    assert_eq!(completed.request_id, RequestId::Number(3));
    assert_eq!(completed.prompt_id, None);
    assert_eq!(completed.stop_reason, AcpStopReason::EndTurn);
    assert_eq!(completed.seq, 6);

    controller.disconnect().await;
    let _ = server.await;
}

#[tokio::test]
async fn takeover_rejects_incremental_replay_without_journal_path() {
    let dir = private_tempdir();
    let socket = dir.path().join("unused.sock");
    let known = AcpSessionInfo::builder().session_id("sess-known").build();

    let err = AcpWorkerController::takeover(
        &AcpHostEndpoint::new(&socket, current_pid()),
        &AcpTakeoverConfig::builder().replay_from(5).known_session(known).build(),
        fast_tuning(),
    )
    .await
    .err()
    .expect("replay_from > 1 without journal_path must be rejected");
    assert!(
        matches!(
            err,
            AcpWorkerError::JournalRequiredForIncrementalTakeover { replay_from: 5 }
        ),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn takeover_past_unanswered_prompt_with_disk_journal_preserves_in_flight_turn_and_request_ids() {
    let mut host = RunningHost::start(&["--agent-version", "6.2.0"]).await;
    let config = AcpSessionConfig::builder()
        .cwd(host.cwd().to_path_buf())
        .session_title("boss-takeover-unanswered-incremental")
        .expected_agent_version("6.2.0")
        .build();

    let client1 = AcpWorkerController::connect_and_initialize(&host.endpoint(), &config, fast_tuning())
        .await
        .unwrap();
    let gate_file = host.cwd().join("release-unanswered-incremental");
    let mut turn1 = client1
        .send_brief(format!("gate:{}", gate_file.display()))
        .await
        .unwrap();
    let dispatched1 = turn1.wait_dispatched().await.unwrap();
    let pre_restart_id = dispatched1.request_id.clone();
    let persisted_seq = dispatched1.wire_seq.expect("wire_seq recorded");

    // Disconnect client 1 while turn 1 is still unanswered (gate closed).
    client1.disconnect().await;

    // Client 2 takes over with replay_from strictly past the session/prompt
    // request, supplying the on-disk journal so the unanswered prompt and
    // request-id high-water mark are reconstructed.
    let client2 = AcpWorkerController::takeover(
        &host.endpoint(),
        &AcpTakeoverConfig::builder()
            .replay_from(persisted_seq + 1)
            .journal_path(host.journal.clone())
            .build(),
        fast_tuning(),
    )
    .await
    .expect("incremental takeover past unanswered prompt succeeds");

    assert!(
        client2.is_busy(),
        "in-flight prompt before replay_from must keep queue busy"
    );
    let mut events = client2.subscribe();

    let mut followup = client2
        .enqueue_prompt("after-unanswered-incremental", PromptPriority::Normal)
        .await
        .unwrap();
    assert_eq!(client2.queued_len(), 1);

    // Release turn 1; client 2 must receive turn 1's completion first and then
    // dispatch the follow-up with a strictly higher, non-colliding request id.
    fs::write(&gate_file, b"go").unwrap();
    let pre_restart_outcome = tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            match events.recv().await.expect("event stream open") {
                AcpWorkerEvent::TurnCompleted(outcome) if outcome.request_id == pre_restart_id => {
                    break outcome;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("pre-restart unanswered prompt completes on client2");
    assert_eq!(pre_restart_outcome.stop_reason, AcpStopReason::EndTurn);
    assert_eq!(pre_restart_outcome.prompt_id, None);

    let dispatched2 = tokio::time::timeout(STEP_TIMEOUT, followup.wait_dispatched())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(dispatched2.request_id, pre_restart_id);
    let out2 = tokio::time::timeout(STEP_TIMEOUT, followup.wait_completed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out2.stop_reason, AcpStopReason::EndTurn);

    assert_eq!(client2.close().await.unwrap(), CloseOutcome::SessionClosed);
    assert_eq!(host.finish().await, 0);
}

#[tokio::test]
async fn connect_refuses_non_private_socket_directory_and_wrong_peer_pid() {
    use tokio::net::UnixListener;

    // 1. World-readable socket directory is refused immediately (no retry timeout).
    let open_dir = tempfile::tempdir().unwrap();
    fs::set_permissions(open_dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let open_socket = open_dir.path().join("open.sock");
    let _open_listener = UnixListener::bind(&open_socket).unwrap();

    let config = AcpSessionConfig::builder()
        .cwd(open_dir.path().to_path_buf())
        .session_title("boss-peer-check")
        .build();
    let err = AcpWorkerController::connect_and_initialize(
        &AcpHostEndpoint::new(&open_socket, current_pid()),
        &config,
        fast_tuning(),
    )
    .await
    .err()
    .expect("must refuse non-private socket directory");
    assert!(matches!(err, AcpWorkerError::PeerRefused(_)), "got {err}");

    // 2. Wrong peer PID is refused immediately.
    let priv_dir = private_tempdir();
    let priv_socket = priv_dir.path().join("priv.sock");
    let _priv_listener = UnixListener::bind(&priv_socket).unwrap();
    let err = AcpWorkerController::takeover(
        &AcpHostEndpoint::new(&priv_socket, current_pid().saturating_add(1)),
        &AcpTakeoverConfig::default(),
        fast_tuning(),
    )
    .await
    .err()
    .expect("must refuse wrong peer pid");
    assert!(matches!(err, AcpWorkerError::PeerRefused(_)), "got {err}");
}

#[tokio::test]
async fn dropping_controller_closes_host_socket_and_aborts_bridge_tasks() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let dir = private_tempdir();
    let socket = dir.path().join("drop.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        // Handshake
        let _ = lines.next_line().await.unwrap().unwrap();
        write
            .write_all(format!("{}\n", boss_agent_host::TAKEOVER_BOUNDARY_LINE).as_bytes())
            .await
            .unwrap();
        // initialize
        let init_line = lines.next_line().await.unwrap().unwrap();
        let init_msg: Value = serde_json::from_str(&init_line).unwrap();
        let init_resp = serde_json::to_string(&wire_record(
            1,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "id": init_msg["id"],
                "result": {"protocolVersion": 1, "agentCapabilities": {}}
            }),
        ))
        .unwrap();
        write.write_all(format!("{init_resp}\n").as_bytes()).await.unwrap();
        // session/new
        let new_line = lines.next_line().await.unwrap().unwrap();
        let new_msg: Value = serde_json::from_str(&new_line).unwrap();
        let new_resp = serde_json::to_string(&wire_record(
            2,
            Direction::FromAgent,
            json!({
                "jsonrpc": "2.0",
                "id": new_msg["id"],
                "result": {"sessionId": "sess-drop"}
            }),
        ))
        .unwrap();
        write.write_all(format!("{new_resp}\n").as_bytes()).await.unwrap();
        write.flush().await.unwrap();

        // Wait for the client to close the socket when the controller is dropped.
        let next = lines.next_line().await.expect("read until EOF");
        assert!(next.is_none(), "expected EOF after controller drop, got {next:?}");
    });

    let config = AcpSessionConfig::builder()
        .cwd(dir.path().to_path_buf())
        .session_title("boss-drop-test")
        .build();
    let controller = AcpWorkerController::connect_and_initialize(
        &AcpHostEndpoint::new(&socket, current_pid()),
        &config,
        fast_tuning(),
    )
    .await
    .expect("connect succeeds");

    // Drop without calling close() or disconnect().
    drop(controller);

    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server observes socket EOF promptly on controller drop")
        .expect("server task finishes cleanly");
}

#[tokio::test]
async fn cancelling_connect_and_initialize_closes_host_socket() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let dir = private_tempdir();
    let socket = dir.path().join("cancel-init.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (init_seen_tx, init_seen_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let _ = lines.next_line().await.unwrap().unwrap();
        write
            .write_all(format!("{}\n", boss_agent_host::TAKEOVER_BOUNDARY_LINE).as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
        // Read `initialize` and intentionally stall without replying.
        let _ = lines.next_line().await.unwrap().unwrap();
        let _ = init_seen_tx.send(());
        let next = lines.next_line().await.expect("read until EOF");
        assert!(next.is_none(), "expected EOF after init cancellation, got {next:?}");
    });

    let config = AcpSessionConfig::builder()
        .cwd(dir.path().to_path_buf())
        .session_title("boss-cancel-init")
        .build();
    let endpoint = AcpHostEndpoint::new(&socket, current_pid());
    {
        let init_fut = AcpWorkerController::connect_and_initialize(&endpoint, &config, fast_tuning());
        tokio::pin!(init_fut);

        tokio::select! {
            _ = &mut init_fut => panic!("init should not complete while server stalls"),
            res = init_seen_rx => res.expect("server received initialize"),
        }
        // Exiting this block drops `init_fut`, which must drop `LiveBridge` and
        // abort its tasks.
    }

    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("server observes socket EOF promptly on init cancellation")
        .expect("server task finishes cleanly");
}

#[tokio::test]
async fn failed_prompt_dispatch_does_not_remain_queued_or_wedge_wait_idle() {
    let (_from_agent_tx, from_agent_rx) = tokio::io::duplex(4096);
    let (to_agent_tx, to_agent_rx) = tokio::io::duplex(4096);
    // Drop the read end of `to_agent` so `Connection::send_request` fails with
    // a broken-pipe write error while `from_agent` remains open.
    drop(to_agent_rx);

    let (connection, incoming) = Connection::prepare(
        from_agent_rx,
        to_agent_tx,
        None,
        ConnectionOptions { first_request_id: 1 },
    )
    .start();
    let (_from_seq_tx, from_agent_seq_rx) = mpsc::unbounded_channel();
    let (_echo_tx, to_agent_echo_rx) = mpsc::unbounded_channel();
    let (_last_seq_tx, last_seq_rx) = watch::channel(0u64);
    let live_bridge = LiveBridge::for_test(from_agent_seq_rx, to_agent_echo_rx);

    let controller = AcpWorkerController::spawn_actor(
        ActorStart::builder()
            .session(AcpSessionInfo::builder().session_id("sess-broken-writer").build())
            .connection(connection)
            .incoming(incoming)
            .live_bridge(live_bridge)
            .last_seq_rx(last_seq_rx)
            .tuning(fast_tuning())
            .build(),
    );

    let mut handle = controller.send_brief("will-fail-to-send").await.unwrap();
    assert!(matches!(
        handle.wait_dispatched().await,
        Err(AcpWorkerError::Connection(_))
    ));
    assert!(matches!(
        handle.wait_completed().await,
        Err(AcpWorkerError::Connection(_))
    ));
    assert_eq!(controller.queued_len(), 0, "failed dispatch must not remain queued");
    assert!(!controller.is_busy());
    tokio::time::timeout(Duration::from_secs(2), controller.wait_idle())
        .await
        .expect("wait_idle must not hang after failed dispatch")
        .unwrap();
}

#[tokio::test]
async fn failed_cancel_notification_rolls_back_cancel_requested() {
    let (_from_agent_tx, from_agent_rx) = tokio::io::duplex(4096);
    let (to_agent_tx, to_agent_rx) = tokio::io::duplex(4096);
    drop(to_agent_rx);

    let (connection, incoming) = Connection::prepare(
        from_agent_rx,
        to_agent_tx,
        None,
        ConnectionOptions { first_request_id: 2 },
    )
    .start();
    let (_from_seq_tx, from_agent_seq_rx) = mpsc::unbounded_channel();
    let (_echo_tx, to_agent_echo_rx) = mpsc::unbounded_channel();
    let (_last_seq_tx, last_seq_rx) = watch::channel(0u64);
    let live_bridge = LiveBridge::for_test(from_agent_seq_rx, to_agent_echo_rx);

    let mut queue = WorkerPromptQueue::new();
    queue.track_external_in_flight(RequestId::Number(1), Some(1), false);

    let controller = AcpWorkerController::spawn_actor(
        ActorStart::builder()
            .session(AcpSessionInfo::builder().session_id("sess-broken-cancel").build())
            .connection(connection)
            .incoming(incoming)
            .live_bridge(live_bridge)
            .last_seq_rx(last_seq_rx)
            .tuning(fast_tuning())
            .queue(queue)
            .build(),
    );

    // 1. Explicit cancel_active_turn fails to send -> cancel_requested must roll back to false.
    let err = controller.cancel_active_turn().await.unwrap_err();
    assert!(matches!(err, AcpWorkerError::Connection(_)), "got {err}");
    assert!(
        !controller.status().cancel_requested,
        "cancel_requested must be cleared when session/cancel fails"
    );

    // 2. Urgent enqueue fails to send cancel -> prompt is withdrawn and cancel_requested rolls back.
    let err = controller
        .enqueue_prompt("urgent-fail", PromptPriority::Urgent)
        .await
        .err()
        .expect("urgent enqueue must fail when cancel notification fails");
    assert!(matches!(err, AcpWorkerError::Connection(_)), "got {err}");
    assert!(!controller.status().cancel_requested);
    assert_eq!(controller.queued_len(), 0);
}
