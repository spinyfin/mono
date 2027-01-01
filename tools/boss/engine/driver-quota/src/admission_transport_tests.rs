//! Local transports only: never starts a vendor CLI or reads a real credential.
use crate::admission::{AdmissionFailure, AdmissionOutcome};
use crate::probes::{claude::ClaudeQuotaProbe, codex::CodexQuotaProbe, grok::GrokQuotaProbe};
use crate::{DriverQuotaProbe, GrokCredentialRefresher, GrokRefreshOutcome};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) struct FixtureDir(pub(crate) PathBuf);
impl FixtureDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "admission-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(crate) fn script(&self, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        static NEXT_SCRIPT: AtomicU64 = AtomicU64::new(0);
        let path = self
            .0
            .join(format!("probe-{}", NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)));
        // A separate shell writes the file so this process never holds a write
        // fd on it. Otherwise a child forked by a parallel test inherits that fd
        // until it execs, and Linux fails our exec of the script with ETXTBSY.
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '#!/bin/sh\n%s\n' "$2" > "$1""#, "sh"])
            .arg(&path)
            .arg(body)
            .status()
            .unwrap();
        assert!(written.success(), "writing the fixture script failed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
}
impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn claude_transport_validates_result_and_never_echoes_stderr() {
    let dir = FixtureDir::new();
    let program = dir.script(
        r#"
test -z "${ANTHROPIC_API_KEY+x}" || exit 1
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"usage":{"output_tokens":1}}'
"#,
    );
    let report = ClaudeQuotaProbe::with_program(&program)
        .probe_admission("test-model")
        .await;
    assert_eq!(report.outcome, AdmissionOutcome::Verified);
    assert_eq!(report.requests, 1);
    eprintln!(
        "Claude fixture: requests={}, elapsed={:?}",
        report.requests, report.elapsed
    );
    let failing = dir.script("echo secret >&2; exit 1");
    let report = ClaudeQuotaProbe::with_program(&failing)
        .probe_admission("test-model")
        .await;
    assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Unknown));
    assert!(!format!("{report:?}").contains("secret"));
}

#[tokio::test]
async fn codex_transport_reads_both_windows_with_one_rpc() {
    let dir = FixtureDir::new();
    let program = dir.script(r#"
read -r initialize
printf '%s\n' '{"id":1,"result":{}}'
read -r initialized
read -r request
printf '%s\n' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":1800100000}}}}'
"#);
    let report = CodexQuotaProbe::with_program(&program)
        .probe_admission("test-model")
        .await;
    assert_eq!(
        report.outcome,
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800100000)
        }
    );
    assert_eq!(report.requests, 1);
    eprintln!(
        "Codex fixture: requests={}, elapsed={:?}",
        report.requests, report.elapsed
    );
}

struct NoRefresh;
#[async_trait::async_trait]
impl GrokCredentialRefresher for NoRefresh {
    async fn refresh(&self) -> GrokRefreshOutcome {
        panic!("live fixture must not refresh")
    }
}

#[tokio::test]
async fn grok_transport_one_bounded_minimal_request_and_typed_failures() {
    for (status, body, expected) in [
        (
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"O"},"finish_reason":"length"}]}"#,
            AdmissionOutcome::Verified,
        ),
        (200, "{}", AdmissionOutcome::Failed(AdmissionFailure::Unknown)),
        (
            401,
            "secret",
            AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        ),
        (503, "secret", AdmissionOutcome::Failed(AdmissionFailure::Network)),
    ] {
        let dir = FixtureDir::new();
        let auth = dir.0.join("auth.json");
        std::fs::write(&auth, r#"{"fixture":{"key":"secret"}}"#).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            assert!(request.starts_with("POST /v1/chat/completions "));
            let body_json: serde_json::Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body_json["max_tokens"], 1);
            assert_eq!(body_json["model"], "test-model");
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let started = Instant::now();
        let report = GrokQuotaProbe::with_base_url(auth, url, Arc::new(NoRefresh))
            .probe_admission("test-model")
            .await;
        server.await.unwrap();
        assert_eq!(report.outcome, expected);
        assert_eq!(report.requests, 1);
        assert!(report.elapsed <= started.elapsed());
        eprintln!(
            "Grok fixture HTTP {status}: requests={}, elapsed={:?}",
            report.requests, report.elapsed
        );
        assert!(!format!("{report:?}").contains("secret"));
    }
}

#[tokio::test]
async fn grok_network_and_deadline_are_distinct_and_reset_is_retained() {
    let dir = FixtureDir::new();
    let auth = dir.0.join("auth.json");
    std::fs::write(&auth, r#"{"fixture":{"key":"secret"}}"#).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let probe = GrokQuotaProbe::with_base_url(&auth, &url, Arc::new(NoRefresh));
    let report = probe
        .admission_with_timeout("test-model", std::time::Duration::from_millis(50))
        .await;
    assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Timeout));
    assert_eq!(report.requests, 1);
    drop(listener);
    let report = probe.probe_admission("test-model").await;
    assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Network));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // HTTP-date Retry-After is judged against the live clock: a 429 is exhaustion
    // only when reset is far enough ahead of now (a hardcoded 2027-01-01 date
    // became a short throttle once that instant passed).
    let reset_at = chrono::Utc::now() + chrono::Duration::days(1);
    let reset_at_epoch_s = reset_at.timestamp();
    let retry_after = reset_at.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _request = read_request(&mut socket).await;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 429 Limited\r\nRetry-After: {retry_after}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let report = GrokQuotaProbe::with_base_url(auth, url, Arc::new(NoRefresh))
        .probe_admission("test-model")
        .await;
    server.await.unwrap();
    assert_eq!(
        report.outcome,
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(reset_at_epoch_s)
        }
    );
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    loop {
        let mut buffer = [0; 4096];
        let n = socket.read(&mut buffer).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some((headers, body)) = text.split_once("\r\n\r\n") {
            let length: usize = headers
                .lines()
                .find_map(|l| l.to_lowercase().strip_prefix("content-length: ").map(str::to_owned))
                .unwrap()
                .parse()
                .unwrap();
            if body.len() >= length {
                break;
            }
        }
    }
    String::from_utf8(bytes).unwrap()
}

#[tokio::test]
async fn claude_transport_maps_provider_errors_and_missing_program() {
    let dir = FixtureDir::new();
    for (event, expected) in [
        (
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1800000000}}"#,
            AdmissionOutcome::Exhausted {
                resets_at_epoch_s: Some(1800000000),
            },
        ),
        (
            include_str!("claude_admission_auth.jsonl"),
            AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        ),
        (
            include_str!("claude_admission_throttle.jsonl"),
            AdmissionOutcome::Failed(AdmissionFailure::Unknown),
        ),
        (
            r#"{"error":"api_connection_error"}"#,
            AdmissionOutcome::Failed(AdmissionFailure::Network),
        ),
    ] {
        let program = dir.script(&format!("printf '%s\\n' '{event}'"));
        assert_eq!(
            ClaudeQuotaProbe::with_program(program)
                .probe_admission("test-model")
                .await
                .outcome,
            expected
        );
    }
    assert_eq!(
        ClaudeQuotaProbe::with_program(dir.0.join("missing"))
            .probe_admission("test-model")
            .await
            .outcome,
        AdmissionOutcome::Failed(AdmissionFailure::NotInstalled)
    );
}

#[tokio::test]
async fn codex_transport_verifies_healthy_plan_for_real_model_slug() {
    let dir = FixtureDir::new();
    let program = dir.script(r#"
read -r initialize
printf '%s\n' '{"id":1,"result":{}}'
read -r initialized
read -r request
printf '%s\n' '{"id":2,"result":{"rateLimits":{"limitId":"codex","limitName":"Codex","primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":26,"windowDurationMins":10080,"resetsAt":1800100000}},"rateLimitsByLimitId":{"codex":{"limitId":"codex","limitName":"Codex","primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":26,"windowDurationMins":10080,"resetsAt":1800100000}}}}}'
"#);
    let report = CodexQuotaProbe::with_program(&program)
        .probe_admission("gpt-5.6-terra")
        .await;
    assert_eq!(report.outcome, AdmissionOutcome::Verified);
    assert_eq!(report.requests, 1);
}

#[tokio::test]
async fn codex_transport_maps_auth_malformed_exit_missing_and_timeout() {
    let dir = FixtureDir::new();
    for (reply, expected) in [
        (
            r#"{"id":2,"error":{"code":-32000,"message":"Not Authenticated"}}"#,
            AdmissionFailure::Authentication,
        ),
        (
            r#"{"id":2,"error":{"code":-32000,"message":"error sending request: connection refused"}}"#,
            AdmissionFailure::Network,
        ),
        (
            r#"{"id":2,"error":{"code":-32000,"message":"author unavailable"}}"#,
            AdmissionFailure::Unknown,
        ),
        (
            r#"{"id":2,"result":{"rateLimits":null}}"#,
            AdmissionFailure::Authentication,
        ),
        (r#"{"id":2,"result":{"wrong":true}}"#, AdmissionFailure::Unknown),
    ] {
        let program = dir.script(&format!("read -r init\nprintf '%s\\n' '{{\"id\":1,\"result\":{{}}}}'\nread -r initialized\nread -r request\nprintf '%s\\n' '{reply}'"));
        assert_eq!(
            CodexQuotaProbe::with_program(program)
                .probe_admission("test-model")
                .await
                .outcome,
            AdmissionOutcome::Failed(expected)
        );
    }
    let program = dir.script("exit 0");
    assert_eq!(
        CodexQuotaProbe::with_program(program)
            .probe_admission("test-model")
            .await
            .outcome,
        AdmissionOutcome::Failed(AdmissionFailure::Unknown)
    );
    assert_eq!(
        CodexQuotaProbe::with_program(dir.0.join("missing"))
            .probe_admission("test-model")
            .await
            .outcome,
        AdmissionOutcome::Failed(AdmissionFailure::NotInstalled)
    );
}

struct RefreshToken {
    path: PathBuf,
    calls: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl GrokCredentialRefresher for RefreshToken {
    async fn refresh(&self) -> GrokRefreshOutcome {
        assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0);
        std::fs::write(&self.path, r#"{"fixture":{"key":"renewed","refresh_token":"refresh"}}"#).unwrap();
        GrokRefreshOutcome::LoggedIn
    }
}

#[tokio::test]
async fn grok_rejected_token_refreshes_once_and_counts_both_requests() {
    for final_status in [200, 403] {
        let dir = FixtureDir::new();
        let auth = dir.0.join("auth.json");
        std::fs::write(&auth, r#"{"fixture":{"key":"rejected","refresh_token":"refresh"}}"#).unwrap();
        let refresher = Arc::new(RefreshToken {
            path: auth.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (status, token) in [(401, "rejected"), (final_status, "renewed")] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains(&format!("authorization: bearer {token}"))
                );
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}"#;
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let report = GrokQuotaProbe::with_base_url(auth, url, refresher.clone())
            .probe_admission("test-model")
            .await;
        server.await.unwrap();
        assert_eq!(refresher.calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.requests, 2);
        assert_eq!(
            report.outcome,
            if final_status == 200 {
                AdmissionOutcome::Verified
            } else {
                AdmissionOutcome::Failed(AdmissionFailure::Authentication)
            }
        );
    }
}

#[tokio::test]
async fn codex_transport_rejects_matching_groups_without_windows() {
    use serde_json::json;
    for (key, group) in [
        ("test-model", json!({})),
        ("alias", json!({"limitId":"TEST-MODEL"})),
        ("alias", json!({"limitId":"test-model","primary":null,"secondary":null})),
        ("alias", json!({"limitName":"TEST-MODEL"})),
        (
            "alias",
            json!({"limitName":"test-model","primary":null,"secondary":null}),
        ),
    ] {
        let dir = FixtureDir::new();
        let reply = json!({"id":2,"result":{
            "rateLimits":{
                "primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1800000000},
                "secondary":{"usedPercent":0,"windowDurationMins":10080,"resetsAt":1800100000}
            },
            "rateLimitsByLimitId":{key:group}
        }});
        let program = dir.script(&format!("read -r init\nprintf '%s\\n' '{{\"id\":1,\"result\":{{}}}}'\nread -r initialized\nread -r request\nprintf '%s\\n' '{reply}'"));
        let report = CodexQuotaProbe::with_program(program)
            .probe_admission("test-model")
            .await;
        assert_eq!(
            report.outcome,
            AdmissionOutcome::Failed(AdmissionFailure::Unknown),
            "{reply}"
        );
        assert_eq!(report.requests, 1);
    }
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Wait until the stub has recorded its descendant pid. Call this while
/// the probe is still in flight so a loaded worker has time to spawn
/// the stub and write the file before the deadline fires.
pub(crate) async fn wait_for_pid_file(path: &std::path::Path) {
    for _ in 0..250 {
        if std::fs::read_to_string(path)
            .ok()
            .is_some_and(|contents| !contents.trim().is_empty())
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("descendant pid file was never created at {}", path.display());
}

pub(crate) async fn assert_gone(path: &std::path::Path) {
    wait_for_pid_file(path).await;
    let pid = std::fs::read_to_string(path).unwrap();
    for _ in 0..250 {
        if !alive(pid.trim()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!alive(pid.trim()), "descendant survived probe cleanup");
}
