// Behaviour tests for the worker-facing capture RPC surface.
//
// Identity comes from the authenticated worker connection. These tests
// cover authorization, confinement, sanitization, idempotent replay,
// local-fallback eligibility, and the remote_screenshot_capture kill switch.

use super::*;
use crate::app::capture::{self, FakeCapture};
use boss_protocol::{
    CAPTURE_LOCAL_FALLBACK_WARNING, CaptureJobState, CaptureRefusalCode, CaptureSourceKind, FrontendEvent,
    FrontendRequest,
};

const REQUEST_A: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const REQUEST_B: &str = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PLAN_JSON: &str = r#"{
  "version": 1,
  "build": {
    "targets": ["//tools/boss/app-macos:Boss"],
    "artifacts": {
      "app": {
        "target": "//tools/boss/app-macos:Boss",
        "kind": "app_bundle",
        "path": "Boss.app"
      }
    }
  },
  "states": [{
    "name": "board",
    "app": {
      "executable": {"kind": "path", "root": "artifacts", "path": "app"},
      "cwd": "."
    },
    "capture": {"mode": "app_produced"},
    "output_png": "board.png",
    "timeout_ms": 120000
  }]
}"#;

struct CaptureFixture {
    server_state: Arc<ServerState>,
    _dir: tempfile::TempDir,
    workspace: std::path::PathBuf,
    execution_id: String,
    peer_pid: libc::pid_t,
}

impl CaptureFixture {
    fn not_configured() -> Self {
        Self::build(None)
    }

    fn with_fake() -> (Self, Arc<FakeCapture>) {
        let fake = FakeCapture::new();
        (Self::build(Some(fake.clone())), fake)
    }

    fn build(fake: Option<Arc<FakeCapture>>) -> Self {
        let (server_state, dir) = match fake {
            Some(runtime) => test_server_state_with_overrides(ServerStateOverrides {
                capture_runtime: Some(runtime),
                ..Default::default()
            }),
            None => test_server_state(),
        };
        let db = &server_state.work_db;
        let product = boss_engine_runtime::test_support::create_test_product(db);
        let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Capture screenshots");
        let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id.clone());
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET workspace_path = ?2 WHERE id = ?1",
                rusqlite::params![execution.id, workspace.to_string_lossy()],
            )
            .unwrap();
        }
        let peer_pid = std::process::id() as libc::pid_t;
        server_state.worker_registry.register(peer_pid, execution.id.clone());
        Self {
            server_state,
            _dir: dir,
            workspace,
            execution_id: execution.id,
            peer_pid,
        }
    }

    fn submit_request(
        &self,
        request_id: &str,
        repository: &str,
        output_dir: &str,
        plan_json: &str,
        local_after_unavailable: Option<&str>,
    ) -> FrontendRequest {
        FrontendRequest::CaptureSubmit {
            run_id: self.execution_id.clone(),
            request_id: request_id.to_owned(),
            repository: repository.to_owned(),
            commit_sha: COMMIT.to_owned(),
            source: CaptureSourceKind::Remote,
            plan_json: plan_json.to_owned(),
            selected_states: vec![],
            required_render_profile: None,
            wait_timeout_ms: 60_000,
            build_timeout_ms: None,
            capture_timeout_ms: None,
            output_dir: output_dir.to_owned(),
            local_after_unavailable: local_after_unavailable.map(str::to_owned),
            tree_digest: None,
            upload_id: None,
        }
    }

    async fn call(&self, peer_pid: Option<libc::pid_t>, req: FrontendRequest) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(self.server_state.clone())
            .work_db(self.server_state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-test")
            .request_id("req-1")
            .maybe_peer_pid(peer_pid)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        match req {
            r @ FrontendRequest::CaptureSubmit { .. } => {
                capture::handle_capture_submit(ctx, r.try_into().expect("matching capture request")).await
            }
            r @ FrontendRequest::CaptureStatus { .. } => {
                capture::handle_capture_status(ctx, r.try_into().expect("matching capture request")).await
            }
            r @ FrontendRequest::CaptureWatch { .. } => {
                capture::handle_capture_watch(ctx, r.try_into().expect("matching capture request")).await
            }
            r @ FrontendRequest::CancelCapture { .. } => {
                capture::handle_cancel_capture(ctx, r.try_into().expect("matching capture request")).await
            }
            r @ FrontendRequest::CaptureUploadSourceChunk { .. } => {
                capture::handle_capture_upload_source_chunk(ctx, r.try_into().expect("matching capture request")).await
            }
            r @ FrontendRequest::DownloadCaptureResultChunk { .. } => {
                capture::handle_download_capture_result_chunk(ctx, r.try_into().expect("matching capture request"))
                    .await
            }
            r @ FrontendRequest::SetFeatureFlag { .. } => {
                engine_meta::handle_set_feature_flag(ctx, r.try_into().expect("matching capture request")).await
            }
            r @ FrontendRequest::UnsetFeatureFlag { .. } => {
                engine_meta::handle_unset_feature_flag(ctx, r.try_into().expect("matching capture request")).await
            }
            other => panic!("not a capture verb: {other:?}"),
        }
        sink.close();
        let response = sink.next().await.expect("handler must send a response").payload;
        assert!(sink.next().await.is_none(), "handler must send exactly one response");
        response
    }

    async fn submit(&self, request_id: &str) -> FrontendEvent {
        self.call(
            Some(self.peer_pid),
            self.submit_request(request_id, "spinyfin/mono", "captures", PLAN_JSON, None),
        )
        .await
    }
}

fn expect_refused(event: FrontendEvent) -> (CaptureRefusalCode, bool, String) {
    match event {
        FrontendEvent::CaptureRefused { refusal } => (refusal.code, refusal.fallback_eligible, refusal.message),
        other => panic!("expected CaptureRefused, got {other:?}"),
    }
}

fn json_object_keys(value: &serde_json::Value) -> Vec<String> {
    let mut keys = Vec::new();
    fn walk(value: &serde_json::Value, keys: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    keys.push(key.clone());
                    walk(child, keys);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, keys)),
            _ => {}
        }
    }
    walk(value, &mut keys);
    keys
}

fn assert_no_fleet_keys(event: &FrontendEvent) {
    let value = serde_json::to_value(event).expect("event must serialize");
    let keys = json_object_keys(&value);
    for forbidden in [
        "host",
        "host_id",
        "endpoint",
        "credential",
        "certificate",
        "private_key",
        "inventory",
        "client_crt",
        "ca_crt",
    ] {
        assert!(
            !keys.iter().any(|key| key == forbidden),
            "serialized capture event leaked key {forbidden}: {value}"
        );
    }
}

#[tokio::test]
async fn unattributed_submit_is_unauthorized() {
    let (fixture, _) = CaptureFixture::with_fake();
    let (code, eligible, _) = expect_refused(
        fixture
            .call(
                None,
                fixture.submit_request(REQUEST_A, "spinyfin/mono", "captures", PLAN_JSON, None),
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::Unauthorized);
    assert!(!eligible);
}

#[tokio::test]
async fn missing_manifest_is_not_configured() {
    let fixture = CaptureFixture::not_configured();
    let (code, eligible, message) = expect_refused(fixture.submit(REQUEST_A).await);
    assert_eq!(code, CaptureRefusalCode::NotConfigured);
    assert!(!eligible);
    assert!(message.contains("manifest") || message.contains("trust bundle"));
}

#[tokio::test]
async fn submit_status_cancel_and_download_round_trip() {
    let (fixture, _) = CaptureFixture::with_fake();
    let event = fixture.submit(REQUEST_A).await;
    assert_no_fleet_keys(&event);
    let FrontendEvent::CaptureJob { job } = event else {
        panic!("expected CaptureJob, got {event:?}");
    };
    assert_eq!(job.request_id, REQUEST_A);
    assert_eq!(job.state, CaptureJobState::Succeeded);
    assert!(!job.artifacts.is_empty());

    let status = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::CaptureStatus {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
            },
        )
        .await;
    assert_no_fleet_keys(&status);
    let FrontendEvent::CaptureJob { job: again } = status else {
        panic!("expected CaptureJob, got {status:?}");
    };
    assert_eq!(again.request_id, REQUEST_A);

    let chunk = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::DownloadCaptureResultChunk {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
                artifact: "board.png".into(),
                offset: 0,
                max_bytes: 256 * 1024,
            },
        )
        .await;
    assert_no_fleet_keys(&chunk);
    let FrontendEvent::CaptureResultChunk { chunk } = chunk else {
        panic!("expected CaptureResultChunk, got {chunk:?}");
    };
    assert!(chunk.eof);
    assert!(!chunk.data_base64.is_empty());

    let cancelled = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::CancelCapture {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
            },
        )
        .await;
    let FrontendEvent::CaptureJob { job } = cancelled else {
        panic!("expected CaptureJob, got {cancelled:?}");
    };
    assert_eq!(job.state, CaptureJobState::Cancelled);
}

#[tokio::test]
async fn idempotent_submit_replays_the_same_job() {
    let (fixture, _) = CaptureFixture::with_fake();
    let first = fixture.submit(REQUEST_A).await;
    let second = fixture.submit(REQUEST_A).await;
    let FrontendEvent::CaptureJob { job: a } = first else {
        panic!("expected CaptureJob");
    };
    let FrontendEvent::CaptureJob { job: b } = second else {
        panic!("expected CaptureJob");
    };
    assert_eq!(a.request_id, b.request_id);
    assert_eq!(a.state, b.state);
}

#[tokio::test]
async fn output_outside_workspace_is_confinement() {
    let (fixture, _) = CaptureFixture::with_fake();
    let (code, ..) = expect_refused(
        fixture
            .call(
                Some(fixture.peer_pid),
                fixture.submit_request(REQUEST_A, "spinyfin/mono", "/etc", PLAN_JSON, None),
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::Confinement);
}

#[tokio::test]
async fn repository_mismatch_is_confinement() {
    let (fixture, _) = CaptureFixture::with_fake();
    let (code, ..) = expect_refused(
        fixture
            .call(
                Some(fixture.peer_pid),
                fixture.submit_request(REQUEST_A, "other/repo", "captures", PLAN_JSON, None),
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::Confinement);
}

#[tokio::test]
async fn invalid_plan_is_refused() {
    let (fixture, _) = CaptureFixture::with_fake();
    let (code, ..) = expect_refused(
        fixture
            .call(
                Some(fixture.peer_pid),
                fixture.submit_request(REQUEST_A, "spinyfin/mono", "captures", "{}", None),
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::Invalid);
}

#[tokio::test]
async fn local_fallback_after_matching_remote_unavailable() {
    let (fixture, fake) = CaptureFixture::with_fake();
    fake.fail_next("remote_unavailable");
    let (code, eligible, _) = expect_refused(fixture.submit(REQUEST_A).await);
    assert_eq!(code, CaptureRefusalCode::RemoteUnavailable);
    assert!(eligible);

    let authorized = fixture
        .call(
            Some(fixture.peer_pid),
            fixture.submit_request(REQUEST_B, "spinyfin/mono", "captures", PLAN_JSON, Some(REQUEST_A)),
        )
        .await;
    assert_no_fleet_keys(&authorized);
    let FrontendEvent::CaptureLocalFallbackAuthorized { authorization } = authorized else {
        panic!("expected local fallback authorization, got {authorized:?}");
    };
    assert_eq!(authorization.after_unavailable, REQUEST_A);
    assert_eq!(authorization.request_id, REQUEST_B);
    assert_eq!(authorization.warning, CAPTURE_LOCAL_FALLBACK_WARNING);
    assert!(
        !authorization.warning.contains("https://") && !authorization.runner_requirement.contains("https://"),
        "fallback must not return fleet endpoints"
    );
}

#[tokio::test]
async fn busy_does_not_authorize_local_fallback() {
    let (fixture, fake) = CaptureFixture::with_fake();
    fake.fail_next("busy");
    let (code, eligible, _) = expect_refused(fixture.submit(REQUEST_A).await);
    assert_eq!(code, CaptureRefusalCode::Busy);
    assert!(!eligible);

    let (code, eligible, _) = expect_refused(
        fixture
            .call(
                Some(fixture.peer_pid),
                fixture.submit_request(REQUEST_B, "spinyfin/mono", "captures", PLAN_JSON, Some(REQUEST_A)),
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::NotEligible);
    assert!(!eligible);
}

#[tokio::test]
async fn other_execution_cannot_read_the_job() {
    let (fixture, _) = CaptureFixture::with_fake();
    let _ = fixture.submit(REQUEST_A).await;

    let db = &fixture.server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product_named(db, "Other product");
    let chore = boss_engine_runtime::test_support::create_test_chore(db, product.id, "Other run");
    let other = boss_engine_runtime::test_support::create_ready_chore_execution(db, chore.id);
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET workspace_path = ?2 WHERE id = ?1",
            rusqlite::params![other.id, fixture.workspace.to_string_lossy()],
        )
        .unwrap();
    }
    fixture
        .server_state
        .worker_registry
        .register(fixture.peer_pid, other.id.clone());

    let (code, ..) = expect_refused(
        fixture
            .call(
                Some(fixture.peer_pid),
                FrontendRequest::CaptureStatus {
                    run_id: other.id,
                    request_id: REQUEST_A.to_owned(),
                },
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::Unauthorized);
}

#[tokio::test]
async fn flag_off_refuses_new_submit_and_keeps_status() {
    let (fixture, _) = CaptureFixture::with_fake();
    let first = fixture.submit(REQUEST_A).await;
    let FrontendEvent::CaptureJob { .. } = first else {
        panic!("expected CaptureJob, got {first:?}");
    };

    fixture
        .call(
            None,
            FrontendRequest::SetFeatureFlag {
                name: boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG.into(),
                enabled: false,
                source: None,
            },
        )
        .await;

    let (code, eligible, _) = expect_refused(fixture.submit(REQUEST_B).await);
    assert_eq!(code, CaptureRefusalCode::Disabled);
    assert!(!eligible);

    let status = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::CaptureStatus {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
            },
        )
        .await;
    let FrontendEvent::CaptureJob { job } = status else {
        panic!("expected status of the existing job, got {status:?}");
    };
    assert_eq!(job.request_id, REQUEST_A);
}

#[tokio::test]
async fn flag_off_never_authorizes_local_fallback() {
    let (fixture, fake) = CaptureFixture::with_fake();
    fake.fail_next("remote_unavailable");
    let (code, eligible, _) = expect_refused(fixture.submit(REQUEST_A).await);
    assert_eq!(code, CaptureRefusalCode::RemoteUnavailable);
    assert!(eligible);

    fixture
        .call(
            None,
            FrontendRequest::SetFeatureFlag {
                name: boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG.into(),
                enabled: false,
                source: None,
            },
        )
        .await;

    let (code, eligible, _) = expect_refused(
        fixture
            .call(
                Some(fixture.peer_pid),
                fixture.submit_request(REQUEST_B, "spinyfin/mono", "captures", PLAN_JSON, Some(REQUEST_A)),
            )
            .await,
    );
    assert_eq!(code, CaptureRefusalCode::Disabled);
    assert!(!eligible);
}

#[tokio::test]
async fn watch_returns_the_owned_job() {
    let (fixture, _) = CaptureFixture::with_fake();
    let _ = fixture.submit(REQUEST_A).await;
    let watched = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::CaptureWatch {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
                cursor: 0,
                timeout_ms: 1_000,
            },
        )
        .await;
    assert_no_fleet_keys(&watched);
    let FrontendEvent::CaptureJob { job } = watched else {
        panic!("expected CaptureJob, got {watched:?}");
    };
    assert_eq!(job.request_id, REQUEST_A);
    assert_eq!(job.state, CaptureJobState::Succeeded);
}

#[tokio::test]
async fn workspace_upload_requires_a_valid_manifest() {
    let (fixture, _) = CaptureFixture::with_fake();
    let ack = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::CaptureUploadSourceChunk {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
                upload_id: "up_1".into(),
                offset: 0,
                data_base64: "b3ZlcmxheQ==".into(),
                manifest_json: None,
                eof: true,
            },
        )
        .await;
    let FrontendEvent::CaptureSourceChunkAccepted { ack } = ack else {
        panic!("expected CaptureSourceChunkAccepted, got {ack:?}");
    };
    assert!(ack.eof);

    let submitted = fixture
        .call(
            Some(fixture.peer_pid),
            FrontendRequest::CaptureSubmit {
                run_id: fixture.execution_id.clone(),
                request_id: REQUEST_A.to_owned(),
                repository: "spinyfin/mono".into(),
                commit_sha: COMMIT.to_owned(),
                source: CaptureSourceKind::Workspace,
                plan_json: PLAN_JSON.to_owned(),
                selected_states: vec![],
                required_render_profile: None,
                wait_timeout_ms: 60_000,
                build_timeout_ms: None,
                capture_timeout_ms: None,
                output_dir: "captures".into(),
                local_after_unavailable: None,
                tree_digest: Some("a".repeat(64)),
                upload_id: Some("up_1".into()),
            },
        )
        .await;
    assert_no_fleet_keys(&submitted);
    let (code, eligible, _) = expect_refused(submitted);
    assert_eq!(code, CaptureRefusalCode::Invalid);
    assert!(!eligible);
}

#[tokio::test]
async fn unset_capture_flag_restores_default_admissions_through_the_real_handler() {
    let (fixture, _) = CaptureFixture::with_fake();
    fixture
        .call(
            None,
            FrontendRequest::SetFeatureFlag {
                name: boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG.into(),
                enabled: false,
                source: None,
            },
        )
        .await;
    let (code, ..) = expect_refused(fixture.submit(REQUEST_A).await);
    assert_eq!(code, CaptureRefusalCode::Disabled);
    fixture
        .call(
            None,
            FrontendRequest::UnsetFeatureFlag {
                name: boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG.into(),
                source: None,
            },
        )
        .await;
    let result = fixture.submit(REQUEST_A).await;
    assert!(matches!(result, FrontendEvent::CaptureJob { .. }), "{result:?}");
}

#[tokio::test]
async fn capture_failure_text_is_sanitized_at_the_worker_socket_writer() {
    use tokio::io::AsyncReadExt;
    let (state, _dir) = test_server_state();
    state.feature_flags.set("worker_rpc_tier", true).unwrap();
    let sink = make_session_sink();
    let secrets = "sentinel-host https://sentinel-endpoint /fleet/spool/private credential=sentinel-secret";
    send_response(
        &sink,
        "capture-failed",
        FrontendEvent::CaptureJob {
            job: boss_protocol::CaptureJobView::builder()
                .cleanup_verified(false)
                .cursor(1)
                .fallback_eligible(false)
                .request_id(REQUEST_A)
                .state(CaptureJobState::Failed)
                .original_failure(secrets)
                .cleanup_failure(secrets)
                .build(),
        },
    );
    sink.close();
    let (writer, mut reader) = tokio::io::duplex(8192);
    let writer = crate::app::session_writer::SessionWriter::builder()
        .sink(sink)
        .writer(writer)
        .session_id("capture-worker".into())
        .peer_is_worker(true)
        .peer_is_progression(false)
        .feature_flags(state.feature_flags.clone())
        .build();
    let read = async {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        bytes
    };
    let (_, bytes) = tokio::join!(writer.run(), read);
    let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["payload"]["job"]["original_failure"], "capture job failed");
    assert_eq!(response["payload"]["job"]["cleanup_failure"], "capture cleanup failed");
    assert!(!String::from_utf8(bytes).unwrap().contains("sentinel"));
}

#[tokio::test]
async fn replay_is_counted_separately_from_a_new_submission() {
    let (fixture, _) = CaptureFixture::with_fake();
    assert!(matches!(
        fixture.submit(REQUEST_A).await,
        FrontendEvent::CaptureJob { .. }
    ));
    assert!(matches!(
        fixture.submit(REQUEST_A).await,
        FrontendEvent::CaptureJob { .. }
    ));
    assert_eq!(fixture.server_state.metrics.counter_value("capture.submitted"), Some(1));
    assert_eq!(fixture.server_state.metrics.counter_value("capture.replayed"), Some(1));
}

#[tokio::test]
async fn corrupt_capture_state_does_not_abort_engine_startup() {
    let temp = tempfile::tempdir().unwrap();
    let capture_dir = temp.path().join("capture");
    std::fs::create_dir_all(&capture_dir).unwrap();
    std::fs::write(capture_dir.join("ownership.sqlite"), b"not a sqlite database").unwrap();
    let cfg = Arc::new(boss_engine_runtime::config::RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let server = crate::app::test_api::TestServer::from_config(cfg, ServerStateOverrides::default());
    let caller = boss_engine_capture::CaptureCaller {
        execution_id: "capture-owner".into(),
        work_item_id: "capture-work".into(),
        workspace: temp.path().to_path_buf(),
        product_slug: "spinyfin/mono".into(),
    };
    let event = server
        .inner
        .capture
        .handle(
            &caller,
            FrontendRequest::CaptureStatus {
                run_id: caller.execution_id.clone(),
                request_id: REQUEST_A.into(),
            },
        )
        .await;
    let (code, eligible, _) = expect_refused(event);
    assert_eq!(code, CaptureRefusalCode::NotConfigured);
    assert!(!eligible);
}
