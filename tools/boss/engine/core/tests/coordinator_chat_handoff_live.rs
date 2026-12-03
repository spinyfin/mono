//! Real isolated-engine live test for a coordinator reset with a fresh handoff
//! on the chat backend (`boss-agent-host` + `@agentclientprotocol/claude-agent-acp`
//! + `claude` + `boss` CLI on a private tmux server).
//!
//! Run: `bazel test --remote_download_outputs=minimal
//! --test_env=CLAUDE_CODE_OAUTH_TOKEN --test_output=streamed
//! //tools/boss/engine/core:coordinator_chat_handoff_live_test`.
//!
//! All executables are declared runfiles; credentials must be supplied
//! explicitly because the test sandbox gives the engine a private HOME.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use boss_protocol::{
    AttachCoordinatorPaneInput, AttachCoordinatorPaneResult, CoordinatorBackend, CoordinatorChatFetchOutcome,
    CoordinatorChatItemKind, CoordinatorChatMessageRole, CoordinatorChatOperation, CoordinatorChatOutcome,
    CoordinatorHandoffView, CoordinatorRecreateReason, EngineToAppRequest, EngineToAppResponse, FrontendEvent,
    FrontendEventEnvelope, FrontendRequest, FrontendRequestEnvelope,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

fn runfile(key: &str) -> PathBuf {
    std::fs::canonicalize(std::env::var(key).unwrap()).unwrap()
}

fn prepare_fixture_session_dir(root: &Path) -> PathBuf {
    let session_dir = root.join("engine.boss-session");
    let claude_dir = session_dir.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        session_dir.join("CLAUDE.md"),
        "# Boss coordinator handoff test instructions\n\n\
         When you receive a `[Boss reset request id=<id>]` message from Boss:\n\
         1. Immediately run `boss handoff verify <id>`.\n\
         2. If it reports the request is pending, immediately run `boss handoff write --authorization <credential> -` \
            with a concise handoff carrying forward every fact the user asked you to remember in this session, then stop.\n\
         Do not ask follow-up questions before running those commands.\n",
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("settings.local.json"),
        serde_json::json!({
            "permissions": {
                "allow": [
                    "Bash(boss handoff *)"
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    session_dir
}

fn prepare_boss_bin_dir(root: &Path) -> PathBuf {
    let bin_dir = root.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    symlink(runfile("BOSS_CHAT_TEST_BOSS"), bin_dir.join("boss")).unwrap();
    bin_dir
}

struct Engine(std::process::Child);

impl Engine {
    fn start(root: &Path, tmux: &Path, boss_bin_dir: &Path) -> Self {
        let adapter = [runfile("BOSS_CHAT_TEST_NODE"), runfile("BOSS_CHAT_TEST_ADAPTER")]
            .iter()
            .map(|path| boss_tmux::quote_for_shell(path.to_str().unwrap()))
            .collect::<Vec<_>>()
            .join(" ");
        let path = std::env::join_paths(
            [boss_bin_dir.to_path_buf(), tmux.parent().unwrap().to_path_buf()]
                .into_iter()
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = std::process::Command::new(runfile("BOSS_CHAT_TEST_ENGINE"));
        command
            .env_clear()
            .env("HOME", std::env::var_os("HOME").unwrap())
            .env("PATH", path)
            .env("BOSS_BIN_DIR", boss_bin_dir)
            .env("BOSS_DB_PATH", root.join("state.db"))
            .env("BOSS_ENGINE_CONTROL_TOKEN_PATH", root.join("control.json"))
            .env("BOSS_AGENT_HOST_BIN", runfile("BOSS_AGENT_HOST_BIN"))
            .env("CLAUDE_CODE_EXECUTABLE", runfile("CLAUDE_CODE_EXECUTABLE"))
            .env("BOSS_COORDINATOR_ACP_ADAPTER_CMD", adapter)
            .arg("--socket-path")
            .arg(root.join("engine.sock"))
            .current_dir(root)
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(root.join("engine-stderr.log")).unwrap());
        if let Some(token) = std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN") {
            command.env("CLAUDE_CODE_OAUTH_TOKEN", token);
        }
        Self(command.spawn().unwrap())
    }

    async fn shutdown(&mut self, app: &mut App, root: &Path) {
        let token: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("control.json")).unwrap()).unwrap();
        assert!(matches!(
            app.request(FrontendRequest::Shutdown {
                token: token["token"].as_str().unwrap().to_owned(),
            })
            .await,
            FrontendEvent::ShutdownAccepted
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "engine shutdown failed: {status}");
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "engine did not shut down");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct App {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    attachments: Vec<AttachCoordinatorPaneInput>,
}

impl App {
    async fn connect(root: &Path) -> Self {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(root.join("engine.sock")).await {
                break stream;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "engine did not bind isolated socket"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let (reader, writer) = stream.into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
            attachments: Vec::new(),
        }
    }

    async fn send(&mut self, payload: FrontendRequest) -> String {
        self.next_id += 1;
        let request_id = self.next_id.to_string();
        let mut line = serde_json::to_vec(&FrontendRequestEnvelope {
            request_id: request_id.clone(),
            payload,
        })
        .unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
        request_id
    }

    async fn receive(&mut self) -> FrontendEventEnvelope {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(90), self.reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "engine connection closed");
        let envelope: FrontendEventEnvelope = serde_json::from_str(&line).unwrap();
        if let FrontendEvent::EngineRequest {
            request_id,
            request: EngineToAppRequest::AttachCoordinatorPane(input),
        } = &envelope.payload
        {
            assert_eq!(input.backend, CoordinatorBackend::Chat);
            self.attachments.push(input.clone());
            self.send(FrontendRequest::EngineResponse {
                request_id: request_id.clone(),
                response: EngineToAppResponse::AttachCoordinatorPane {
                    result: Ok(AttachCoordinatorPaneResult {}),
                },
            })
            .await;
        }
        envelope
    }

    async fn request(&mut self, payload: FrontendRequest) -> FrontendEvent {
        let id = self.send(payload).await;
        loop {
            let reply = self.receive().await;
            if reply.request_id.as_deref() == Some(&id) {
                return reply.payload;
            }
        }
    }

    async fn attach(&mut self) -> AttachCoordinatorPaneInput {
        self.request(FrontendRequest::RegisterAppSession).await;
        while self.attachments.is_empty() {
            self.receive().await;
        }
        self.attachments.last().unwrap().clone()
    }

    async fn fetch_snapshot(&mut self) -> CoordinatorChatFetchOutcome {
        match self
            .request(FrontendRequest::CoordinatorChat {
                operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
            })
            .await
        {
            FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::Fetch(snapshot),
            } => *snapshot,
            other => panic!("expected chat snapshot, got {other:?}"),
        }
    }

    async fn get_handoff(&mut self) -> Option<CoordinatorHandoffView> {
        match self
            .request(FrontendRequest::GetCoordinatorHandoff { redeliver: false })
            .await
        {
            FrontendEvent::CoordinatorHandoffResult { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffResult, got {other:?}"),
        }
    }

    async fn wait_for_coordinator_reply_after(&mut self, after_seq: u64) -> CoordinatorChatFetchOutcome {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        loop {
            let snapshot = self.fetch_snapshot().await;
            if snapshot.items.iter().any(|item| {
                item.seq > after_seq
                    && matches!(&item.kind, CoordinatorChatItemKind::Message(message)
                    if message.role == CoordinatorChatMessageRole::Coordinator && !message.text.trim().is_empty())
            }) {
                return snapshot;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no coordinator reply after seq {after_seq}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[tokio::test]
async fn live_chat_reset_delivers_request_writes_fresh_handoff_and_briefs_replacement() {
    let temp = tempfile::Builder::new()
        .prefix("chat-handoff-live-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path();
    let session_dir = prepare_fixture_session_dir(root);
    let boss_bin_dir = prepare_boss_bin_dir(root);
    let tmux_bin = tmux_fixture::declared_tmux_binary().unwrap();
    let _tmux_guard = tmux_fixture::TmuxServerGuard::new(tmux_bin.clone(), root.join("engine.tmux.sock"));

    let mut engine = Engine::start(root, &tmux_bin, &boss_bin_dir);
    let mut app = App::connect(root).await;
    assert!(matches!(
        app.request(FrontendRequest::SetFeatureFlag {
            name: "coordinator_native_chat".to_owned(),
            enabled: true,
            source: None,
        })
        .await,
        FrontendEvent::FeatureFlagSet { .. }
    ));

    let initial = app.attach().await;
    let after_brief = app.wait_for_coordinator_reply_after(0).await;

    // Give the outgoing session a unique fact to preserve across the reset.
    let canary = format!(
        "HANDOFF-CANARY-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    app.request(FrontendRequest::CoordinatorChat {
        operation: CoordinatorChatOperation::Send {
            text: format!(
                "Remember this world-state fact for any handoff you write: \
                 `{canary}` is offline for maintenance. Reply briefly to confirm."
            ),
            client_message_id: canary.clone(),
            attachments: vec![],
        },
    })
    .await;
    app.wait_for_coordinator_reply_after(after_brief.last_seq).await;

    // Trigger a non-forced reset on the chat backend.
    let reset_req_id = app
        .send(FrontendRequest::RecreateCoordinator {
            expected_spawn_token: initial.spawn_token.clone(),
            reason: CoordinatorRecreateReason::OperatorReset,
            force_without_handoff: false,
        })
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut recreated = false;
    while !recreated || app.attachments.last().unwrap().spawn_token == initial.spawn_token {
        assert!(
            tokio::time::Instant::now() < deadline,
            "chat reset did not complete with replacement attachment"
        );
        let envelope = app.receive().await;
        if envelope.request_id.as_deref() == Some(reset_req_id.as_str()) {
            match envelope.payload {
                FrontendEvent::CoordinatorRecreated => recreated = true,
                FrontendEvent::Error { message } => {
                    panic!("reset must succeed with a fresh handoff, got error: {message}");
                }
                other => panic!("unexpected reset reply: {other:?}"),
            }
        }
    }

    let replacement = app.attachments.last().unwrap().clone();
    assert_ne!(replacement.spawn_token, initial.spawn_token);
    assert_eq!(replacement.backend, CoordinatorBackend::Chat);

    // Confirm the outgoing session wrote a fresh handoff carrying the canary.
    let handoff = app
        .get_handoff()
        .await
        .expect("outgoing chat coordinator must write a fresh handoff on reset");
    assert_eq!(handoff.writer_spawn_token, initial.spawn_token);
    assert!(
        handoff.body.contains(&canary),
        "fresh handoff must include canary {canary}: {}",
        handoff.body
    );

    // Confirm the replacement session's brief marks the handoff PRESENT with the canary.
    let brief = std::fs::read_to_string(session_dir.join(".claude").join("handoff-brief.txt")).unwrap();
    assert!(brief.contains("HANDOFF PRESENT:"), "{brief}");
    assert!(brief.contains(&canary), "{brief}");

    // Wait for the replacement coordinator's first reply on the new generation.
    app.wait_for_coordinator_reply_after(0).await;
    engine.shutdown(&mut app, root).await;
}
