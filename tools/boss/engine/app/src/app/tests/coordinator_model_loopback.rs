//! Shared loopback utility model for coordinator classifier tests.
use super::*;
use boss_engine_utility_model::{CallMeter, UtilityCall, UtilityModel, UtilityModelError, UtilityTask};
use serde_json::json;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves Anthropic-shaped message replies on loopback and records each request
/// body. `reply` receives the 1-based call number and the request body.
pub(super) struct Loopback {
    pub(super) endpoint: String,
    pub(super) bodies: Arc<Mutex<Vec<String>>>,
}

impl Loopback {
    pub(super) fn calls(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }

    pub(super) fn prompt(&self, call: usize) -> String {
        let body: serde_json::Value = serde_json::from_str(&self.bodies.lock().unwrap()[call]).unwrap();
        body["messages"][0]["content"].as_str().unwrap().to_owned()
    }
}

pub(super) async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return String::new();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                return String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
            }
        }
    }
}

pub(super) async fn loopback(reply: impl Fn(usize, &str) -> String + Send + Sync + 'static) -> Loopback {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let reply = Arc::new(reply);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (seen, reply) = (seen.clone(), reply.clone());
            tokio::spawn(async move {
                let body = read_request(&mut stream).await;
                let call = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(body.clone());
                    seen.len()
                };
                let payload = json!({"content":[{"type":"text","text":reply(call, &body)}]}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Loopback { endpoint, bodies }
}

/// Always answers with the same text.
pub(super) async fn replying(text: impl Into<String>) -> Loopback {
    let text = text.into();
    loopback(move |_, _| text.clone()).await
}

#[derive(Debug)]
pub(super) struct LoopbackModel {
    pub(super) endpoint: String,
}

impl UtilityModel for LoopbackModel {
    fn provider_id(&self) -> &str {
        "loopback"
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        Ok(UtilityCall {
            provider: "loopback".to_owned(),
            endpoint: self.endpoint.clone(),
            model: task.default_model().to_owned(),
            api_key: "loopback-key".to_owned(),
            meter: CallMeter::unmetered(task),
        })
    }
}
