//! Real isolated-engine acceptance test, requiring authenticated Claude
//! access. The ACP adapter is the pinned standalone `claude-agent-acp` from
//! `//tools/boss/claude-agent-acp`, so nothing has to be installed on the host.
//! Run: `bazel test --remote_download_outputs=minimal
//! --test_env=CLAUDE_CODE_OAUTH_TOKEN --test_output=streamed
//! //tools/boss/engine/core:coordinator_chat_live_test`.
//! All executables are declared runfiles; credentials must be supplied
//! explicitly because the test sandbox gives the engine a private HOME.

use std::path::Path;
use std::time::Duration;

use boss_protocol::{
    AttachCoordinatorPaneInput, AttachCoordinatorPaneResult, CoordinatorBackend, CoordinatorChatFetchOutcome,
    CoordinatorChatItemKind, CoordinatorChatMessageRole, CoordinatorChatOperation, CoordinatorChatOutcome,
    EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendEventEnvelope, FrontendRequest,
    FrontendRequestEnvelope,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

mod isolated_live_engine;
use isolated_live_engine::IsolatedEngine;

async fn shutdown_engine(engine: &mut IsolatedEngine, app: &mut App, root: &Path) {
    let token: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("control.json")).unwrap()).unwrap();
    assert!(matches!(
        app.request(FrontendRequest::Shutdown {
            token: token["token"].as_str().unwrap().to_owned(),
        })
        .await,
        FrontendEvent::ShutdownAccepted
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = engine.0.try_wait().unwrap() {
            assert!(status.success(), "engine shutdown failed: {status}");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "engine did not shut down");
        tokio::time::sleep(Duration::from_millis(100)).await;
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

    async fn wait_for_reply(&mut self) {
        self.wait_for_coordinator_reply_after(0).await;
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

    async fn wait_for_coordinator_reply_after(&mut self, after_seq: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        loop {
            let reply = self
                .request(FrontendRequest::CoordinatorChat {
                    operation: CoordinatorChatOperation::Fetch { after_seq },
                })
                .await;
            if let FrontendEvent::CoordinatorChatResult {
                outcome: CoordinatorChatOutcome::Fetch(snapshot),
            } = reply
                && snapshot.items.iter().any(|item| {
                    item.seq > after_seq
                        && matches!(&item.kind, CoordinatorChatItemKind::Message(message)
                        if message.role == CoordinatorChatMessageRole::Coordinator && !message.text.trim().is_empty())
                })
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no coordinator reply after seq {after_seq}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn find_child_claude_pid(pane_pid: i32) -> Option<i32> {
    let output = std::process::Command::new("pgrep")
        .args(["-P", &pane_pid.to_string()])
        .output()
        .ok()?;
    let mut queue: Vec<i32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .collect();
    while let Some(pid) = queue.pop() {
        let comm = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();
        if comm.contains("claude") {
            return Some(pid);
        }
        if let Ok(children) = std::process::Command::new("pgrep")
            .args(["-P", &pid.to_string()])
            .output()
        {
            for line in String::from_utf8_lossy(&children.stdout).lines() {
                if let Ok(child) = line.trim().parse::<i32>() {
                    queue.push(child);
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn live_chat_backend_launch_adopt_and_s16_recovery() {
    let temp = tempfile::Builder::new()
        .prefix("chat-live-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path();
    let tmux_bin = tmux_fixture::declared_tmux_binary().unwrap();
    let _tmux_guard = tmux_fixture::TmuxServerGuard::new(tmux_bin.clone(), root.join("engine.tmux.sock"));
    let mut engine = IsolatedEngine::start_with(root, &tmux_bin, &[], &[]);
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
    app.wait_for_reply().await;
    shutdown_engine(&mut engine, &mut app, root).await;
    drop(app);
    drop(engine);

    // Boot a new engine process against the same isolated state. Registration
    // and the supervisor both use the production adoption path.
    let mut engine = IsolatedEngine::start_with(root, &tmux_bin, &[], &[]);
    let mut app = App::connect(root).await;
    let adopted = app.attach().await;
    assert_eq!(adopted.spawn_token, initial.spawn_token);
    let adopted_snapshot = app.fetch_snapshot().await;
    let max_seq_at_adoption = adopted_snapshot.last_seq;
    let adopt_tag = format!(
        "ADOPT-TURN-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    app.request(FrontendRequest::CoordinatorChat {
        operation: CoordinatorChatOperation::Send {
            active_thread_id: None,
            text: format!("Reply briefly to {adopt_tag}"),
            client_message_id: adopt_tag,
            attachments: vec![],
        },
    })
    .await;
    app.wait_for_coordinator_reply_after(max_seq_at_adoption).await;

    let tmux = boss_tmux::Tmux::from_path_with_socket(&tmux_bin, &adopted.tmux_socket_path).unwrap();
    let pane_pid: i32 = tmux
        .display_message(&adopted.session_name, boss_tmux::DisplayField::PanePid)
        .await
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let claude_pid =
        find_child_claude_pid(pane_pid).expect("S16 must locate the real Claude child; skipping is not a pass");
    assert!(
        std::process::Command::new("kill")
            .args(["-9", &claude_pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    app.request(FrontendRequest::CoordinatorChat {
        operation: CoordinatorChatOperation::Send {
            active_thread_id: None,
            text: "Reply briefly after the crash".to_owned(),
            client_message_id: "s16-probe".to_owned(),
            attachments: vec![],
        },
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while app.attachments.last().unwrap().spawn_token == initial.spawn_token {
        assert!(
            tokio::time::Instant::now() < deadline,
            "supervisor did not replace the failed generation"
        );
        app.receive().await;
    }
    app.wait_for_reply().await;
    shutdown_engine(&mut engine, &mut app, root).await;
}
