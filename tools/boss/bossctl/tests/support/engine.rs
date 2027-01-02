//! The real operator services and feature-flag store behind a real
//! `ClientServer`, and a runner for the `bossctl` binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, ClientServer, ClientServerStart, EngineHealth, EngineStatus, LocalOperationAdmission,
    NavigatorProductSnapshot, RunningServer, board_service,
};
use boss_client_operator::{OperatorServices, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_client_operator_test_support::{RuntimeExtension, TestRuntime};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::{
    CiJobFailureClassification, CiJobLogExcerpt, CiJobRetryReceipt, CoordinatorAccess, CoordinatorConfigStatus,
    CoordinatorsConfigSnapshot, DispatchFocusAction, DispatchFocusState, DispatchFocusTarget, DispatchFocusTargetKind,
    DispatchPauseScope, EngineHealthReport, FrontendEvent, FrontendRequest, FrontendRequestEnvelope, MetricLiveEntry,
    SelectedProductState, StuckReport,
};
use boss_protocol_client::v1::ListAttachmentsResponse;
use boss_work_db::WorkDb;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, watch};
use tonic::Status;

type RetentionCalls = Arc<std::sync::Mutex<Vec<(RetentionPassTarget, Option<RetentionPassPolicy>, bool)>>>;

pub const TRANSCRIPT_LINES: &[&str] = &[
    r#"{"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello from grok"}}}}"#,
    r#"{"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command","rawInput":{"command":"echo hi"}}}}"#,
    r#"{"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","rawOutput":{"exit_code":0,"output":"hi"}}}}"#,
];

pub fn fixture_transcript_reply(run_id: String, lines: usize) -> FrontendEvent {
    let (all, driver) = match run_id.as_str() {
        "run_missing" => {
            return FrontendEvent::Error {
                message: "unknown run: run_missing".into(),
            };
        }
        "run_large_5mb" => {
            let line = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{}"}}]}}}}"#,
                "a".repeat(5 * 1024 * 1024)
            );
            (vec![line], Some("claude".to_owned()))
        }
        "run_large_36mb" => {
            let line = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{}"}}]}}}}"#,
                "b".repeat(9 * 1024 * 1024)
            );
            (vec![line; 4], Some("claude".to_owned()))
        }
        _ => (
            TRANSCRIPT_LINES.iter().map(|line| (*line).to_owned()).collect(),
            Some("grok".to_owned()),
        ),
    };
    let (tail, truncated) = if lines == 0 || lines >= all.len() {
        (all, false)
    } else {
        (all[all.len() - lines..].to_vec(), true)
    };
    FrontendEvent::RunTranscriptTail {
        run_id,
        transcript_path: "/tmp/parity-transcript.jsonl".to_owned(),
        lines: tail,
        truncated,
        driver,
    }
}

/// The metrics, retention, and local-request operations behind the fixture's
/// typed API surface.
#[derive(bon::Builder)]
struct EngineOperations {
    reads: Arc<AtomicUsize>,
    live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    retention_calls: RetentionCalls,
}

fn reset_live_entries(entries: &mut [MetricLiveEntry], name: Option<&str>) -> (u64, u64) {
    let mut counters = 0;
    let mut gauges = 0;
    for entry in entries.iter_mut() {
        if name.is_some_and(|name| entry.name != name) {
            continue;
        }
        entry.value = 0;
        match entry.kind.as_str() {
            "counter" => counters += 1,
            _ => gauges += 1,
        }
    }
    (counters, gauges)
}

#[async_trait::async_trait]
impl RuntimeExtension for EngineOperations {
    fn live_metrics(&self) -> Vec<MetricLiveEntry> {
        self.live_metrics.lock().unwrap().clone()
    }

    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64) {
        reset_live_entries(&mut self.live_metrics.lock().unwrap(), name)
    }

    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        self.retention_calls.lock().unwrap().push((target, policy, dry_run));
        // The engine's retention passes are covered in their own crates. This
        // fixture returns fixed counts so the bossctl test exercises the typed
        // API path and rendering without linking the engine runtime.
        let report = match target {
            RetentionPassTarget::Executions => RetentionPassReport {
                deleted: 2,
                ..RetentionPassReport::default()
            },
            RetentionPassTarget::Attachments => RetentionPassReport {
                scanned: 1,
                reclaimed_rows: 1,
                deleted_blobs: 1,
                reclaimed_bytes: 4,
                ..RetentionPassReport::default()
            },
            RetentionPassTarget::CodexHomes => RetentionPassReport {
                scanned: 1,
                deleted: 1,
                deleted_bytes: 7,
                ..RetentionPassReport::default()
            },
            RetentionPassTarget::GrokHomes | RetentionPassTarget::AgyHomes => RetentionPassReport::default(),
        };
        Ok(report)
    }

    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        match request {
            FrontendRequest::TailRunTranscript { run_id, lines } => {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(fixture_transcript_reply(run_id, lines))
            }
            other => match fixture_operator_event(other) {
                Some(event) => {
                    self.reads.fetch_add(1, Ordering::SeqCst);
                    Ok(event)
                }
                None => Err(Box::new(Status::unimplemented("unexpected local request"))),
            },
        }
    }
}

fn fixture_coordinators() -> CoordinatorsConfigSnapshot {
    let status = CoordinatorConfigStatus::builder()
        .model("opus")
        .effort("high")
        .configured_model("opus")
        .running(true)
        .build();
    CoordinatorsConfigSnapshot {
        interactive: status.clone(),
        background: status,
    }
}

fn fixture_ci_log() -> CiJobLogExcerpt {
    CiJobLogExcerpt::builder()
        .classification(
            CiJobFailureClassification::builder()
                .verdict("infra")
                .source("live")
                .build(),
        )
        .conclusion("FAILURE")
        .job_name("bazel-build-test")
        .pr_url("https://github.com/spinyfin/mono/pull/1")
        .provider("buildkite")
        .url("https://buildkite.com/spinyfin/mono/builds/1")
        .build()
}

fn fixture_ci_receipt(reason: String) -> CiJobRetryReceipt {
    CiJobRetryReceipt::builder()
        .classification_verdict("infra")
        .evidence("disk full")
        .job_id("job-1")
        .job_name("bazel-build-test")
        .pr_url("https://github.com/spinyfin/mono/pull/1")
        .provider_output("retried")
        .reason(reason)
        .build()
}

/// Shared replies for dispatch, selected-product, devices, and CI fixture
/// requests so the typed API path and the older socket produce the same stdout.
fn fixture_operator_event(request: FrontendRequest) -> Option<FrontendEvent> {
    Some(match request {
        FrontendRequest::GetDispatchState => FrontendEvent::DispatchStateResult {
            paused: false,
            paused_since_epoch_s: None,
            reviews_exempt: false,
            reason: None,
            scope: None,
            origin: None,
        },
        FrontendRequest::SetDispatchPaused { paused, reason, scope } => FrontendEvent::DispatchStateResult {
            paused,
            paused_since_epoch_s: paused.then_some(1_700_000_000),
            reviews_exempt: paused && scope != Some(DispatchPauseScope::AllSpawns),
            reason: if paused { reason } else { None },
            scope: paused.then_some(scope.unwrap_or(DispatchPauseScope::NewWork)),
            origin: paused.then(|| "operator".into()),
        },
        FrontendRequest::GetAutomationState => FrontendEvent::AutomationStateResult {
            paused: false,
            paused_since_epoch_s: None,
            reason: None,
        },
        FrontendRequest::SetAutomationPaused { paused, reason } => FrontendEvent::AutomationStateResult {
            paused,
            paused_since_epoch_s: paused.then_some(1_700_000_100),
            reason: if paused { reason } else { None },
        },
        FrontendRequest::GetEngineHealth => FrontendEvent::EngineHealthResult {
            report: EngineHealthReport::builder()
                .anthropic_api_key_present(true)
                .dispatch_paused(false)
                .automation_paused(false)
                .issues(Vec::new())
                .build(),
        },
        FrontendRequest::GetDispatchFocus => FrontendEvent::DispatchFocusResult {
            focus: DispatchFocusState {
                active: false,
                targets: Vec::new(),
                held_count: 0,
                restore_error: None,
            },
        },
        FrontendRequest::UpdateDispatchFocus { action, targets } => FrontendEvent::DispatchFocusResult {
            focus: DispatchFocusState {
                active: action != DispatchFocusAction::Clear && !targets.is_empty(),
                targets: targets
                    .into_iter()
                    .map(|id| DispatchFocusTarget {
                        kind: DispatchFocusTargetKind::Project,
                        id,
                        short_id: None,
                        name: "Focus".into(),
                    })
                    .collect(),
                held_count: 2,
                restore_error: None,
            },
        },
        FrontendRequest::GetEnginePoolConfig => FrontendEvent::EnginePoolConfig {
            worker_slots: 32,
            automation_slots: 8,
            review_slots: 16,
            coordinator_model: "opus".into(),
            coordinator_effort: Some("high".into()),
            coordinators: Some(fixture_coordinators()),
        },
        FrontendRequest::GetDispatchConcurrency => FrontendEvent::DispatchConcurrencyResult {
            limit: 4,
            max: 32,
            clamped_from: None,
        },
        FrontendRequest::SetDispatchConcurrency { limit } => FrontendEvent::DispatchConcurrencyResult {
            limit: limit.min(32),
            max: 32,
            clamped_from: (limit > 32).then_some(limit),
        },
        FrontendRequest::GetConditions => FrontendEvent::ConditionsResult {
            enabled: true,
            conditions: Vec::new(),
        },
        FrontendRequest::GetStuckReport {
            minimum_age_secs,
            entered_since_epoch_s,
        } => FrontendEvent::StuckReport {
            report: StuckReport::builder()
                .generated_at_epoch_s(20)
                .minimum_age_secs(minimum_age_secs)
                .maybe_since_epoch_s(entered_since_epoch_s)
                .rows(Vec::new())
                .questions_filed(0)
                .unconverted_declared_blockers(0)
                .build(),
        },
        FrontendRequest::SetSetting {
            key,
            enabled,
            value,
            int_value,
        } => FrontendEvent::SettingSet {
            key,
            enabled: enabled.unwrap_or(false),
            value,
            int_value,
            coordinators: None,
        },
        FrontendRequest::GetSelectedProduct => FrontendEvent::SelectedProductResult {
            state: SelectedProductState::Selected {
                product_id: "prod_1".into(),
                name: "Boss".into(),
                slug: "boss".into(),
                reported_at: "2026-12-28T00:00:00Z".into(),
            },
        },
        FrontendRequest::ReadCiJobLog { .. } => FrontendEvent::CiJobLog { log: fixture_ci_log() },
        FrontendRequest::RetryCiJob { reason, .. } => FrontendEvent::CiJobRetried {
            receipt: fixture_ci_receipt(reason),
        },
        _ => return None,
    })
}

struct TestBoardRuntime {
    db: WorkDb,
    reads: Arc<AtomicUsize>,
    changes: broadcast::Sender<BoardChange>,
}

#[async_trait::async_trait]
impl BoardRuntime for TestBoardRuntime {
    async fn load_navigator_snapshot(&self, _product_id: &str) -> Result<NavigatorProductSnapshot, Box<Status>> {
        Ok(NavigatorProductSnapshot {
            revision: 1,
            cards: Vec::new(),
        })
    }

    async fn get_work_item(&self, _work_item_id: &str) -> Result<boss_protocol_client::v1::WorkItem, Box<Status>> {
        Err(Box::new(Status::not_found("not found")))
    }

    async fn list_attachments(&self, work_item_id: Option<&str>) -> Result<ListAttachmentsResponse, Box<Status>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let db = self
            .db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))?;
        let attachments = match work_item_id {
            Some(ref_id) => {
                let resolved = db.resolve_work_item_ref_strict(ref_id).map_err(|error| {
                    let message = error.to_string();
                    if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
                        Box::new(Status::not_found(message))
                    } else {
                        Box::new(Status::invalid_argument(message))
                    }
                })?;
                db.list_work_attachments_for_work_item(&resolved)
                    .map_err(|error| Box::new(Status::internal(error.to_string())))?
            }
            None => db
                .list_all_work_attachments()
                .map_err(|error| Box::new(Status::internal(error.to_string())))?,
        };
        Ok(ListAttachmentsResponse {
            attachments: attachments.iter().map(board_service::attachment_to_proto).collect(),
            next_offset: None,
        })
    }

    fn subscribe_board_changes(&self) -> broadcast::Receiver<BoardChange> {
        self.changes.subscribe()
    }
}

struct AllowAll;

impl LocalOperationAdmission for AllowAll {
    fn admit(
        &self,
        _peer_pid: Option<i32>,
        _verb: &str,
        _access: CoordinatorAccess,
        _is_read: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// The real operator services and feature-flag store behind a real
/// `ClientServer`, listening beside a frontend socket that answers
/// live-metrics reads/resets and fixture transcript/pane reads.
#[derive(bon::Builder)]
pub struct Engine {
    pub frontend: PathBuf,
    pub flags: Arc<FeatureFlagsStore>,
    /// Calls that reached the gRPC service handler.
    reads: Arc<AtomicUsize>,
    pub live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    pub retention_calls: RetentionCalls,
    /// Calls that reached the legacy `TailRunTranscript` frontend handler.
    legacy_transcripts: Arc<AtomicUsize>,
    server: RunningServer,
    frontend_task: tokio::task::JoinHandle<()>,
}

impl Engine {
    pub async fn start(dir: &Path, db: WorkDb) -> Self {
        let frontend = dir.join("engine.sock");
        let live_metrics = Arc::new(std::sync::Mutex::new(Vec::new()));
        let legacy_transcripts = Arc::new(AtomicUsize::new(0));
        let frontend_task =
            bind_fixture_frontend(&frontend, db.clone(), live_metrics.clone(), legacy_transcripts.clone()).await;
        let flags = Arc::new(FeatureFlagsStore::new(dir.join("flags.toml")));
        let reads = Arc::new(AtomicUsize::new(0));
        let retention_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let (changes_tx, _) = broadcast::channel(16);
        let operations = EngineOperations::builder()
            .reads(reads.clone())
            .live_metrics(live_metrics.clone())
            .retention_calls(retention_calls.clone())
            .build();
        let operator = OperatorServices::new(Arc::new(
            TestRuntime::new(db.clone())
                .with_read_counter(reads.clone())
                .with_feature_flags(flags.clone())
                .with_extension(Arc::new(operations)),
        ));
        let board = Arc::new(TestBoardRuntime {
            db: db.clone(),
            reads: reads.clone(),
            changes: changes_tx,
        });
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(dir.join("engine.grpc.sock"))
                .config(
                    ClientApiConfig::builder()
                        .listen("127.0.0.1:0")
                        .tls_dir(dir.join("tls"))
                        .build(),
                )
                .fixture(true)
                .auth(ClientAuthStore::open(db).unwrap())
                .flags(flags.clone())
                .classify(Arc::new(|_| LocalPeerClass::Operator))
                .status(status_rx)
                .board(board)
                .local_admission(Arc::new(AllowAll))
                .extra_services(vec![Arc::new(operator)])
                .build(),
        )
        .await
        .unwrap();
        Engine::builder()
            .frontend(frontend)
            .flags(flags)
            .reads(reads)
            .live_metrics(live_metrics)
            .retention_calls(retention_calls)
            .legacy_transcripts(legacy_transcripts)
            .server(server)
            .frontend_task(frontend_task)
            .build()
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub fn legacy_transcripts(&self) -> usize {
        self.legacy_transcripts.load(Ordering::SeqCst)
    }

    pub async fn stop(self) {
        self.server.shutdown().await;
        self.frontend_task.abort();
    }
}

async fn bind_fixture_frontend(
    path: &Path,
    db: WorkDb,
    live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    legacy_transcripts: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let db = db.clone();
            let live_metrics = live_metrics.clone();
            let legacy_transcripts = legacy_transcripts.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(req) = serde_json::from_str::<FrontendRequestEnvelope>(&line) else {
                        break;
                    };
                    let event = match req.payload {
                        FrontendRequest::MetricsShowLive { name } => {
                            let entry = live_metrics
                                .lock()
                                .unwrap()
                                .iter()
                                .find(|entry| entry.name == name)
                                .cloned();
                            FrontendEvent::MetricsShowLiveResult { entry }
                        }
                        FrontendRequest::MetricsReset { name } => {
                            let (counters_reset, gauges_reset) =
                                reset_live_entries(&mut live_metrics.lock().unwrap(), name.as_deref());
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|duration| duration.as_millis() as i64)
                                .unwrap_or(0);
                            match &name {
                                Some(name) => {
                                    let _ = db.metrics_reset_one(name, now);
                                }
                                None => {
                                    let _ = db.metrics_reset_all(now);
                                }
                            }
                            FrontendEvent::MetricsResetDone {
                                name,
                                counters_reset,
                                gauges_reset,
                            }
                        }
                        FrontendRequest::ListWorkerLiveStates => FrontendEvent::WorkerLiveStatesList {
                            sequence: 0,
                            states: Vec::new(),
                            doing_sections: Default::default(),
                            queued_dispatch: Default::default(),
                        },
                        FrontendRequest::ListHostedPaneStatuses => {
                            FrontendEvent::HostedPaneStatusList { panes: Vec::new() }
                        }
                        FrontendRequest::TailRunTranscript { run_id, lines } => {
                            legacy_transcripts.fetch_add(1, Ordering::SeqCst);
                            fixture_transcript_reply(run_id, lines)
                        }
                        other => match fixture_operator_event(other) {
                            Some(event) => {
                                legacy_transcripts.fetch_add(1, Ordering::SeqCst);
                                event
                            }
                            None => FrontendEvent::Error {
                                message: "unexpected legacy request".into(),
                            },
                        },
                    };
                    let reply = boss_protocol::FrontendEventEnvelope::response(req.request_id, event);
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
pub async fn bind_dummy_frontend(path: &Path) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    })
}

/// Run `bossctl --no-retry <args>` with only the given engine environment.
pub async fn bossctl(args: &[&str], env: &[(&str, &Path)]) -> std::process::Output {
    bossctl_with_home(args, env, false).await
}

pub async fn bossctl_with_home(args: &[&str], env: &[(&str, &Path)], unset_home: bool) -> std::process::Output {
    let mut cmd = tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap());
    if unset_home {
        cmd.env_remove("HOME").env_remove("BOSS_RUNTIME_DIR");
    }
    for name in [
        "BOSS_SOCKET_PATH",
        "BOSS_DB_PATH",
        "BOSS_RUN_ID",
        "BOSS_ENGINE_PID_PATH",
        "BOSS_ENGINE_CONTROL_TOKEN_PATH",
    ] {
        cmd.env_remove(name);
    }
    cmd.envs(env.iter().copied());
    cmd.arg("--no-retry").args(args).kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output())
        .await
        .expect("bossctl timed out")
        .unwrap()
}
