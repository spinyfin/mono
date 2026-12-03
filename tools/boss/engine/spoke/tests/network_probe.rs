#[path = "../src/network_probe.rs"]
mod executor;
use super::*;

#[tokio::test]
async fn daemon_probes_on_command_and_returns_measured_evidence() {
    let mut hub = Fixture::new().await;
    let _daemon = hub.start_without_tools();
    let mut connection = hub.connection().await;
    assert!(
        connection
            .hello
            .features
            .iter()
            .any(|f| f.name == "network-probe" && f.revision == 1)
    );
    connection.welcome(0).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    connection
        .send(hub_frame::Body::Command(v1::Command {
            sequence: 1,
            command_id: "probe-one".into(),
            not_after_unix_ms: i64::MAX,
            body: Some(command::Body::NetworkProbe(v1::NetworkProbe {
                endpoints: vec![endpoint.clone(), "host://localhost".into()],
            })),
            ..Default::default()
        }))
        .await;
    loop {
        if let spoke_frame::Body::Record(record) = connection.next().await {
            connection.receipt(record.sequence).await;
            if let Some(record::Body::Result(result)) = record.body {
                assert_eq!(result.command_id, "probe-one");
                assert_eq!(result.code, v1::ResultCode::Ok as i32);
                let Some(v1::command_result::Value::NetworkProbe(probe)) = result.value else {
                    panic!("missing evidence");
                };
                assert_eq!(probe.evidence_json.len(), 2);
                let evidence: Vec<serde_json::Value> = probe
                    .evidence_json
                    .iter()
                    .map(|json| serde_json::from_str(json).unwrap())
                    .collect();
                assert!(
                    evidence
                        .iter()
                        .any(|probe| probe["endpoint"] == "host://localhost" && probe["resolve"]["ok"] == true)
                );
                let evidence = evidence.iter().find(|probe| probe["endpoint"] == endpoint).unwrap();
                assert_eq!(evidence["endpoint"], endpoint);
                assert_eq!(evidence["connect_attempts"], 3);
                assert_eq!(evidence["connect_successes"], 3);
                break;
            }
        }
    }
}

#[tokio::test]
async fn daemon_rejects_expired_probe_without_returning_evidence() {
    let mut hub = Fixture::new().await;
    let _daemon = hub.start_without_tools();
    let mut connection = hub.connection().await;
    connection.welcome(0).await;
    connection
        .send(hub_frame::Body::Command(v1::Command {
            sequence: 1,
            command_id: "expired-probe".into(),
            not_after_unix_ms: 1,
            body: Some(command::Body::NetworkProbe(v1::NetworkProbe {
                endpoints: vec!["tcp://127.0.0.1:1".into()],
            })),
            ..Default::default()
        }))
        .await;
    loop {
        if let spoke_frame::Body::Record(record) = connection.next().await {
            connection.receipt(record.sequence).await;
            if let Some(record::Body::Result(result)) = record.body {
                assert_eq!(result.code, v1::ResultCode::Rejected as i32);
                assert!(result.reason.contains("expired"));
                assert!(result.value.is_none());
                break;
            }
        }
    }
}

#[tokio::test]
async fn stalled_probe_does_not_delay_worker_reply_and_deadline_is_recorded() {
    let mut hub = Fixture::new().await;
    let _daemon = hub.start_without_tools();
    let mut connection = hub.connection().await;
    connection.welcome(0).await;
    // Accept the actual HTTP request and withhold its response, so the
    // readiness barrier proves the operation is stalled rather than rejected.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (entered, pending) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            if socket.read(&mut request).await.unwrap() > 0 {
                entered.send(()).unwrap();
                std::future::pending::<()>().await;
                drop(socket);
                break;
            }
        }
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    connection
        .send(hub_frame::Body::Command(v1::Command {
            sequence: 1,
            command_id: "stalled-probe".into(),
            not_after_unix_ms: now + 8000,
            body: Some(command::Body::NetworkProbe(v1::NetworkProbe {
                endpoints: vec![endpoint],
            })),
            ..Default::default()
        }))
        .await;
    tokio::time::timeout(hub::STEP, pending).await.unwrap().unwrap();
    let started = std::time::Instant::now();
    connection
        .send(hub_frame::Body::Command(v1::Command {
            sequence: 2,
            command_id: "prompt-reply".into(),
            not_after_unix_ms: i64::MAX,
            run: Some(v1::Run {
                execution_id: "unknown-execution".into(),
                run_id: "unknown-run".into(),
                spawn_token: "token".into(),
                assignment_generation: 1,
            }),
            body: Some(command::Body::WorkerReply(v1::WorkerReply {
                request_id: "request".into(),
                code: v1::ResultCode::Ok.into(),
                result_json: b"{}".to_vec(),
                revision: "hub".into(),
                observed_unix_ms: now,
                reason: String::new(),
            })),
        }))
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let spoke_frame::Body::Record(record) = connection.next().await {
                connection.receipt(record.sequence).await;
                if let Some(record::Body::Result(result)) = record.body {
                    assert_eq!(
                        result.command_id,
                        "prompt-reply",
                        "probe must still be stalled: {result:?}; daemon log: {}",
                        std::fs::read_to_string(hub.dir.path().join("daemon.log")).unwrap()
                    );
                    // An unknown run is rejected promptly by the gateway; it
                    // must reach that gateway even while a probe is pending.
                    assert_eq!(result.code, v1::ResultCode::Rejected as i32);
                    break;
                }
            }
        }
    })
    .await
    .expect("WorkerReply exceeded its existing two-second deadline");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    loop {
        if let spoke_frame::Body::Record(record) = connection.next().await {
            connection.receipt(record.sequence).await;
            if let Some(record::Body::Result(result)) = record.body {
                assert_eq!(result.command_id, "stalled-probe");
                assert!(result.reason.contains("batch deadline exceeded"), "{result:?}");
                break;
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn malformed_endpoint_is_rejected_by_daemon() {
    let mut hub = Fixture::new().await;
    let _daemon = hub.start_without_tools();
    let mut connection = hub.connection().await;
    connection.welcome(0).await;
    connection
        .send(hub_frame::Body::Command(v1::Command {
            sequence: 1,
            command_id: "malformed".into(),
            not_after_unix_ms: i64::MAX,
            body: Some(command::Body::NetworkProbe(v1::NetworkProbe {
                endpoints: vec!["not an endpoint".into()],
            })),
            ..Default::default()
        }))
        .await;
    loop {
        if let spoke_frame::Body::Record(record) = connection.next().await {
            connection.receipt(record.sequence).await;
            if let Some(record::Body::Result(result)) = record.body {
                assert_eq!(result.code, v1::ResultCode::Rejected as i32);
                assert!(result.reason.contains("invalid network probe endpoint"));
                break;
            }
        }
    }
}

#[tokio::test]
async fn private_ca_tls_executor_accepts_tcp_but_default_probe_cannot_authenticate_it() {
    let mut hub = Fixture::new().await;
    let _daemon = hub.start_without_tools();
    let mut connection = hub.connection().await;
    connection.welcome(0).await;
    // The fixture has a healthy TLS listener with a private CA; the daemon's
    // stream trusts it, while SystemProber intentionally has no such identity.
    let endpoint = hub.endpoint.replace("https://", "grpcs://");
    connection
        .send(hub_frame::Body::Command(v1::Command {
            sequence: 1,
            command_id: "private-ca".into(),
            not_after_unix_ms: i64::MAX,
            body: Some(command::Body::NetworkProbe(v1::NetworkProbe {
                endpoints: vec![endpoint.clone(), "host://localhost".into()],
            })),
            ..Default::default()
        }))
        .await;
    loop {
        if let spoke_frame::Body::Record(record) = connection.next().await {
            connection.receipt(record.sequence).await;
            if let Some(record::Body::Result(result)) = record.body {
                assert_eq!(result.code, v1::ResultCode::Ok as i32);
                let Some(v1::command_result::Value::NetworkProbe(batch)) = result.value else {
                    panic!("missing evidence")
                };
                let evidence: Vec<serde_json::Value> = batch
                    .evidence_json
                    .iter()
                    .map(|json| serde_json::from_str(json).unwrap())
                    .collect();
                let tls = evidence.iter().find(|probe| probe["endpoint"] == endpoint).unwrap();
                assert_eq!(tls["connect_successes"], 3);
                assert_eq!(tls["operation"]["ok"], false);
                let reference = evidence
                    .iter()
                    .find(|probe| probe["endpoint"] == "host://localhost")
                    .unwrap();
                assert_eq!(reference["resolve"]["ok"], true);
                break;
            }
        }
    }
}
