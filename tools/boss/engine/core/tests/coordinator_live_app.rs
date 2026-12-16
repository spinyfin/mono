//! App-protocol client shared by isolated coordinator acceptance scenarios.

use crate::isolated_live_engine::IsolatedEngine;
use boss_protocol::*;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

pub async fn shutdown_engine(engine: &mut IsolatedEngine, app: &mut App, root: &Path) {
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

pub struct App {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
    replies: std::collections::HashMap<String, FrontendEvent>,
    pub attachments: Vec<AttachCoordinatorPaneInput>,
}

impl App {
    pub async fn connect(root: &Path) -> Self {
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
            replies: std::collections::HashMap::new(),
            attachments: Vec::new(),
        }
    }

    pub async fn send(&mut self, payload: FrontendRequest) -> String {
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

    pub async fn receive(&mut self) -> FrontendEventEnvelope {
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

    pub async fn request(&mut self, payload: FrontendRequest) -> FrontendEvent {
        let id = self.send(payload).await;
        loop {
            if let Some(reply) = self.take_reply(&id) {
                return reply;
            }
            let reply = self.receive().await;
            if reply.request_id.as_deref() == Some(&id) {
                return reply.payload;
            }
            if let Some(id) = reply.request_id {
                self.replies.insert(id, reply.payload);
            }
        }
    }

    pub fn take_reply(&mut self, id: &str) -> Option<FrontendEvent> {
        self.replies.remove(id)
    }

    pub async fn attach(&mut self) -> AttachCoordinatorPaneInput {
        assert!(matches!(
            self.request(FrontendRequest::RegisterAppSession).await,
            FrontendEvent::AppSessionRegistered
        ));
        let attached = tokio::time::timeout(Duration::from_secs(120), async {
            while self.attachments.is_empty() {
                let envelope = self.receive().await;
                if let FrontendEvent::Error { message } = envelope.payload {
                    panic!("coordinator attach failed: {message}");
                }
            }
        })
        .await;
        if attached.is_err() {
            let outcome = self
                .request(FrontendRequest::CoordinatorChat {
                    operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
                })
                .await;
            panic!("coordinator did not attach within 120 seconds: {outcome:?}");
        }
        self.attachments.last().unwrap().clone()
    }

    pub async fn fetch_snapshot(&mut self) -> CoordinatorChatFetchOutcome {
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

    #[allow(
        dead_code,
        reason = "used by the handoff and acceptance crates, not every crate that includes this module"
    )]
    pub async fn get_handoff(&mut self) -> Option<CoordinatorHandoffView> {
        match self
            .request(FrontendRequest::GetCoordinatorHandoff { redeliver: false })
            .await
        {
            FrontendEvent::CoordinatorHandoffResult { handoff, .. } => handoff,
            other => panic!("expected CoordinatorHandoffResult, got {other:?}"),
        }
    }

    #[allow(
        dead_code,
        reason = "used by the chat crates, not the Codex acceptance crate that includes this module"
    )]
    pub async fn wait_for_coordinator_reply_after(&mut self, after_seq: u64) -> CoordinatorChatFetchOutcome {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn harness_request_retains_an_in_flight_recreate_reply() {
        let (client, server) = UnixStream::pair().unwrap();
        let (reader, writer) = client.into_split();
        let mut app = App {
            reader: BufReader::new(reader),
            writer,
            next_id: 0,
            replies: std::collections::HashMap::new(),
            attachments: Vec::new(),
        };
        let server = tokio::spawn(async move {
            let (reader, mut writer) = server.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let recreate: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let fetch: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
            for (id, payload) in [
                (recreate.request_id, FrontendEvent::CoordinatorRecreated),
                (fetch.request_id, FrontendEvent::AppSessionRegistered),
            ] {
                let mut bytes = serde_json::to_vec(&FrontendEventEnvelope::response(id, payload)).unwrap();
                bytes.push(b'\n');
                writer.write_all(&bytes).await.unwrap();
            }
        });
        let recreate = app
            .send(FrontendRequest::RecreateCoordinator {
                expected_spawn_token: "source".into(),
                reason: CoordinatorRecreateReason::ModelMismatch,
                force_without_handoff: false,
            })
            .await;
        assert!(matches!(
            app.request(FrontendRequest::RegisterAppSession).await,
            FrontendEvent::AppSessionRegistered
        ));
        assert!(matches!(
            app.take_reply(&recreate),
            Some(FrontendEvent::CoordinatorRecreated)
        ));
        assert!(app.take_reply(&recreate).is_none());
        server.await.unwrap();
    }
}
