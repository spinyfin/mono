//! Switch-on and switch-off parity tests for worker- and run-inspection
//! commands gated by `client_operator_api`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{FrontendEvent, FrontendRequestEnvelope};
use boss_work_db::WorkDb;
use bossctl_test_support::engine::{
    AMBIGUOUS_SELECTOR, Engine, LIVE_SELECTOR, PARKED_SELECTOR, PARKED_WORK_ITEM_ID, UNKNOWN_SELECTOR, bossctl,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_stream::wrappers::UnixListenerStream;

const UNKNOWN_RUN_PROMPT: &[&str] = &["agents", "prompt", "run_parity_missing"];

const INSPECTION_COMMANDS: &[&[&str]] = &[
    &["agents", "status", "Data"],
    &["agents", "status", "Riker"],
    &["agents", "status", "run_parity_1"],
    &["agents", "list"],
    &["agents", "list", "--all"],
    &["agents", "attach", "Data"],
    &["agents", "pools"],
    &["agents", "prompt", "exec_parity_1"],
    &["agents", "prompt", "exec_parity_1", "--launch", "3"],
    UNKNOWN_RUN_PROMPT,
    &["probe-status", "probe-1"],
    &["probe-status", "probe-missing"],
    &["live-status", "debug"],
    &["workspace", "summary"],
];

async fn run_cmd(socket: &std::path::Path, args: &[&str], json: bool) -> std::process::Output {
    let mut full = vec!["--socket-path", socket.to_str().unwrap()];
    if json {
        full.push("--json");
    }
    full.extend_from_slice(args);
    bossctl(&full, &[]).await
}

async fn bind_counting_frontend(path: &std::path::Path, count: Arc<AtomicUsize>) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    count.fetch_add(1, Ordering::SeqCst);
                    let Ok(req) = serde_json::from_str::<FrontendRequestEnvelope>(&line) else {
                        break;
                    };
                    let reply = boss_protocol::FrontendEventEnvelope::response(
                        req.request_id,
                        FrontendEvent::Error {
                            message: "legacy socket must not be reached".to_owned(),
                        },
                    );
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    if writer.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
}

#[tokio::test]
async fn worker_inspection_commands_match_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db).await;

    let mut on_outputs = Vec::new();
    for command in INSPECTION_COMMANDS {
        for json in [false, true] {
            let reads_before = engine.reads();
            let legacy_before = engine.legacy_inspection();
            let out = run_cmd(&engine.frontend, command, json).await;
            assert!(
                engine.reads() > reads_before,
                "switch ON must hit gRPC for {command:?} (json={json})"
            );
            assert_eq!(
                engine.legacy_inspection(),
                legacy_before,
                "switch ON must not hit legacy socket for {command:?} (json={json})"
            );
            if *command == UNKNOWN_RUN_PROMPT {
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(!out.status.success(), "{command:?} (json={json})");
                assert!(
                    stderr.contains("engine rejected run lookup: unknown run: run_parity_missing"),
                    "{command:?} (json={json}) stderr: {stderr}"
                );
            } else if *command == ["probe-status", "probe-missing"] {
                assert!(!out.status.success(), "{command:?} (json={json})");
            } else {
                assert!(
                    out.status.success(),
                    "{command:?} (json={json}) stderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            on_outputs.push(out);
        }
    }

    engine.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    let mut index = 0usize;
    for command in INSPECTION_COMMANDS {
        for json in [false, true] {
            let reads_before = engine.reads();
            let legacy_before = engine.legacy_inspection();
            let off_out = run_cmd(&engine.frontend, command, json).await;
            assert_eq!(
                engine.reads(),
                reads_before,
                "switch OFF must stop at policy layer for {command:?} (json={json})"
            );
            assert!(
                engine.legacy_inspection() > legacy_before,
                "switch OFF must fall back to legacy socket for {command:?} (json={json})"
            );
            let on_out = &on_outputs[index];
            index += 1;
            assert_eq!(
                off_out.status.code(),
                on_out.status.code(),
                "exit code mismatch for {command:?} (json={json})"
            );
            assert_eq!(
                String::from_utf8_lossy(&off_out.stdout),
                String::from_utf8_lossy(&on_out.stdout),
                "stdout mismatch for {command:?} (json={json})"
            );
            assert_eq!(
                String::from_utf8_lossy(&off_out.stderr),
                String::from_utf8_lossy(&on_out.stderr),
                "stderr mismatch for {command:?} (json={json})"
            );
        }
    }

    engine.stop().await;
}

/// `agents status` and `agents prompt` given a work-item selector: the lookup
/// and the attention read follow the switch like every other inspection read.
#[tokio::test]
async fn work_item_selector_commands_match_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db).await;
    let served = |log: &[String], request: &str| log.iter().any(|entry| entry.starts_with(request));
    // Command, whether it succeeds, and text its combined output must carry.
    let cases: &[(&str, &str, bool, &str)] = &[
        ("status", PARKED_WORK_ITEM_ID, true, "Parked by the restart guard"),
        ("status", PARKED_SELECTOR, true, "restarted too often"),
        ("status", LIVE_SELECTOR, true, "exec_parity_1"),
        ("status", "task_parity_1", true, "exec_parity_1"),
        ("status", UNKNOWN_SELECTOR, false, "unknown run"),
        ("status", AMBIGUOUS_SELECTOR, false, "matches task_a, task_b"),
        ("prompt", LIVE_SELECTOR, true, "codex"),
        ("prompt", "task_parity_1", true, "codex"),
        ("prompt", PARKED_SELECTOR, false, PARKED_SELECTOR),
        ("prompt", UNKNOWN_SELECTOR, false, UNKNOWN_SELECTOR),
        ("prompt", AMBIGUOUS_SELECTOR, false, "matches task_a, task_b"),
    ];

    for &(verb, selector, succeeds, expected) in cases {
        let command = ["agents", verb, selector];
        for json in [false, true] {
            let case = format!("{command:?} (json={json})");
            engine.flags.set(CLIENT_OPERATOR_API_FLAG, true).unwrap();
            let on_out = run_cmd(&engine.frontend, &command, json).await;
            let on_api = engine.take_api_inspection_requests();
            let on_legacy = engine.take_legacy_inspection_requests();
            assert!(on_legacy.is_empty(), "{case}: {on_legacy:?}");
            assert!(served(&on_api, "GetWorkItem"), "{case}: {on_api:?}");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&on_out.stdout),
                String::from_utf8_lossy(&on_out.stderr)
            );
            assert_eq!(on_out.status.success(), succeeds, "{case}: {text}");
            assert!(text.contains(expected), "{case}: {text}");
            if verb == "status" && (selector == PARKED_WORK_ITEM_ID || selector == PARKED_SELECTOR) {
                assert!(served(&on_api, "ListAttentionItemsForWorkItem"), "{case}: {on_api:?}");
            }

            engine.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
            let off_out = run_cmd(&engine.frontend, &command, json).await;
            let off_api = engine.take_api_inspection_requests();
            let off_legacy = engine.take_legacy_inspection_requests();
            assert!(off_api.is_empty(), "{case}: {off_api:?}");
            assert!(served(&off_legacy, "GetWorkItem"), "{case}: {off_legacy:?}");
            assert_eq!(off_out.status.code(), on_out.status.code(), "{case}");
            assert_eq!(
                String::from_utf8_lossy(&off_out.stdout),
                String::from_utf8_lossy(&on_out.stdout),
                "{case}"
            );
            assert_eq!(
                String::from_utf8_lossy(&off_out.stderr),
                String::from_utf8_lossy(&on_out.stderr),
                "{case}"
            );
        }
    }

    engine.stop().await;
}

#[tokio::test]
async fn worker_inspection_commands_never_fall_back_on_missing_api_unimplemented_or_other_flag() {
    let dir = tempfile::tempdir().unwrap();
    let frontend = dir.path().join("engine.sock");
    let grpc = dir.path().join("engine.grpc.sock");
    let legacy_hits = Arc::new(AtomicUsize::new(0));
    let frontend_task = bind_counting_frontend(&frontend, legacy_hits.clone()).await;

    let representative: &[&[&str]] = &[
        &["agents", "status", "Data"],
        &["agents", "list"],
        &["agents", "attach", "Data"],
        &["agents", "pools"],
        &["agents", "prompt", "exec_parity_1"],
        &["probe-status", "probe-1"],
        &["live-status", "debug"],
        &["workspace", "summary"],
    ];

    // 1. Missing API socket.
    for command in representative {
        let out = run_cmd(&frontend, command, false).await;
        assert!(!out.status.success(), "missing API must fail for {command:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("missing or unavailable"), "{command:?}: {stderr}");
        assert_eq!(legacy_hits.load(Ordering::SeqCst), 0, "{command:?}");
    }

    // 2. UNIMPLEMENTED from an older API server.
    #[derive(Clone)]
    struct RunsStub(Option<String>);
    impl tonic::server::NamedService for RunsStub {
        const NAME: &'static str = "boss.client.v1.RunsService";
    }
    impl tower::Service<tonic::codegen::http::Request<tonic::body::BoxBody>> for RunsStub {
        type Response = tonic::codegen::http::Response<tonic::body::BoxBody>;
        type Error = std::convert::Infallible;
        type Future = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;
        fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(&mut self, _req: tonic::codegen::http::Request<tonic::body::BoxBody>) -> Self::Future {
            let status = match &self.0 {
                Some(flag) => boss_client_grpc::disabled_by_flag_status(flag),
                None => tonic::Status::unimplemented("old engine"),
            };
            Box::pin(async move { Ok(status.into_http()) })
        }
    }

    for (flag, expected) in [
        (None, "older than this bossctl"),
        (Some("other_switch"), "other_switch"),
    ] {
        let listener = tokio::net::UnixListener::bind(&grpc).unwrap();
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(RunsStub(flag.map(str::to_owned)))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        for command in representative {
            let out = run_cmd(&frontend, command, false).await;
            assert!(!out.status.success(), "{flag:?} must fail for {command:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(expected), "{command:?} ({flag:?}): {stderr}");
            assert_eq!(legacy_hits.load(Ordering::SeqCst), 0, "{command:?} ({flag:?})");
        }
        server.abort();
        let _ = std::fs::remove_file(&grpc);
    }

    frontend_task.abort();
}
