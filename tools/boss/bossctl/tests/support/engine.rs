//! The real operator services and feature-flag store behind a real
//! `ClientServer`, and a runner for the `bossctl` binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    ClientServer, ClientServerStart, EngineHealth, EngineStatus, LocalOperationAdmission, RunningServer,
};
use boss_client_operator::{
    OperatorRuntime, OperatorServices, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget,
};
use boss_engine::work::WorkDb;
use boss_feature_flags::{CLIENT_OPERATOR_API_FLAG, FeatureFlagsStore};
use boss_protocol::{
    AppUpdatePhase, AppUpdateResult, CoordinatorAccess, EngineToAppRequest, EngineToAppResponse, FrontendEvent,
    FrontendRequest, FrontendRequestEnvelope, MetricLiveEntry,
};
use tokio::sync::watch;
use tonic::Status;

type RetentionCalls = Arc<std::sync::Mutex<Vec<(RetentionPassTarget, Option<RetentionPassPolicy>, bool)>>>;

#[derive(bon::Builder)]
struct TestRuntime {
    flags: Arc<FeatureFlagsStore>,
    db: WorkDb,
    reads: Arc<AtomicUsize>,
    state_root: PathBuf,
    live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    retention_calls: RetentionCalls,
    retention_report: Arc<std::sync::Mutex<RetentionPassReport>>,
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
impl OperatorRuntime for TestRuntime {
    fn host_db(&self) -> WorkDb {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.db.clone()
    }

    fn host_provisioning_enabled(&self) -> bool {
        self.flags
            .is_enabled(boss_feature_flags::OPERATOR_HOST_PROVISIONING_FLAG)
    }

    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        boss_protocol::WrapperPushOutcome::Skipped {
            reason: "HOME unset; cannot determine control-socket dir".into(),
        }
    }

    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, _request: &FrontendRequest) -> Result<(), Box<Status>> {
        Ok(())
    }

    async fn send_to_app(
        &self,
        _request: EngineToAppRequest,
        _wait: std::time::Duration,
    ) -> Result<EngineToAppResponse, Box<Status>> {
        Ok(EngineToAppResponse::AppUpdate {
            result: Ok(AppUpdateResult {
                status: AppUpdatePhase::UpToDate,
                from: Some("1.0.0".into()),
                to: None,
                attempt: None,
                reason: None,
                app_version: "1.0.0".into(),
            }),
        })
    }

    fn engine_version(&self) -> String {
        "1.0.0".into()
    }

    fn live_metrics(&self) -> Vec<MetricLiveEntry> {
        self.live_metrics.lock().unwrap().clone()
    }

    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64) {
        reset_live_entries(&mut self.live_metrics.lock().unwrap(), name)
    }

    fn retention_pass_enabled(&self) -> bool {
        self.flags.is_enabled(boss_feature_flags::OPERATOR_RETENTION_PASS_FLAG)
    }

    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        self.retention_calls.lock().unwrap().push((target, policy, dry_run));
        let duration = |secs: i64| std::time::Duration::from_secs(u64::try_from(secs).unwrap_or(0));
        let report = match target {
            RetentionPassTarget::Executions => {
                let policy = policy.unwrap_or(RetentionPassPolicy {
                    max_age_secs: boss_engine::work::DEFAULT_RETENTION_MAX_AGE_SECS,
                    max_total_bytes: 0,
                    keep_per_work_item: boss_engine::work::DEFAULT_RETENTION_KEEP_PER_WORK_ITEM,
                });
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs() as i64)
                    .unwrap_or(0);
                let outcome = self
                    .db
                    .prune_terminal_executions(
                        boss_engine::work::ExecutionRetentionPolicy {
                            max_age_secs: policy.max_age_secs,
                            keep_per_work_item: policy.keep_per_work_item,
                        },
                        now,
                        dry_run,
                    )
                    .map_err(|error| Box::new(Status::internal(format!("{error:#}"))))?;
                RetentionPassReport {
                    deleted: outcome.deleted,
                    driver_homes_reclaimed: outcome.driver_homes_reclaimed,
                    ..RetentionPassReport::default()
                }
            }
            RetentionPassTarget::Attachments => {
                let policy = match policy {
                    Some(policy) => boss_engine::attachments::AttachmentRetentionPolicy::new(
                        duration(policy.max_age_secs),
                        policy.max_total_bytes,
                    ),
                    None => boss_engine::attachments::AttachmentRetentionPolicy::default(),
                };
                let store = boss_engine::attachments::AttachmentStore::under_state_root(&self.state_root);
                let outcome = boss_engine::attachment_retention_sweep::run_one_pass_with_policy(
                    &self.db, &store, &policy, dry_run,
                )
                .await;
                RetentionPassReport {
                    scanned: outcome.scanned,
                    reclaimed_rows: outcome.reclaimed_rows,
                    deleted_blobs: outcome.deleted_blobs,
                    reclaimed_bytes: outcome.reclaimed_bytes,
                    skipped_live: outcome.skipped_live,
                    kept_in_policy: outcome.kept_in_policy,
                    orphans_deleted: outcome.orphans_deleted,
                    errors: outcome.errors,
                    ..RetentionPassReport::default()
                }
            }
            RetentionPassTarget::CodexHomes => {
                run_test_harness_retention(&self.db, boss_engine::driver::HARNESS_CODEX, policy, dry_run).await
            }
            RetentionPassTarget::GrokHomes => {
                run_test_harness_retention(&self.db, boss_engine::driver::HARNESS_GROK, policy, dry_run).await
            }
            RetentionPassTarget::AgyHomes => {
                run_test_harness_retention(&self.db, boss_engine::driver::HARNESS_AGY, policy, dry_run).await
            }
        };
        *self.retention_report.lock().unwrap() = report;
        Ok(report)
    }
}

async fn run_test_harness_retention(
    db: &WorkDb,
    harness: &str,
    policy: Option<RetentionPassPolicy>,
    dry_run: bool,
) -> RetentionPassReport {
    let spec = boss_engine::home_retention_sweep::spec_for_harness(harness).unwrap();
    let policy = match policy {
        Some(policy) => boss_engine::driver_home_retention::RetentionPolicy::new(
            std::time::Duration::from_secs(u64::try_from(policy.max_age_secs).unwrap_or(0)),
            policy.max_total_bytes,
        ),
        None => spec.policy_from_env(),
    };
    let outcome = boss_engine::home_retention_sweep::run_harness_pass_with_policy(db, spec, &policy, dry_run).await;
    RetentionPassReport {
        scanned: outcome.scanned,
        deleted: outcome.deleted,
        already_absent: outcome.already_absent,
        deleted_bytes: outcome.deleted_bytes,
        skipped_live: outcome.skipped_live,
        kept_in_policy: outcome.kept_in_policy,
        errors: outcome.errors,
        kept_for_transcripts: outcome.kept_for_transcripts,
        kept_for_transcripts_bytes: outcome.kept_for_transcripts_bytes,
        ..RetentionPassReport::default()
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

/// An isolated engine API, listening beside a frontend socket that answers
/// live-metrics reads and resets and otherwise only accepts.
#[derive(bon::Builder)]
pub struct Engine {
    pub frontend: PathBuf,
    pub flags: Arc<FeatureFlagsStore>,
    /// Calls that reached a service handler.
    reads: Arc<AtomicUsize>,
    pub live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    pub retention_calls: RetentionCalls,
    server: RunningServer,
    frontend_task: tokio::task::JoinHandle<()>,
}

impl Engine {
    pub async fn start(dir: &Path, db: WorkDb) -> Self {
        let frontend = dir.join("engine.sock");
        let live_metrics = Arc::new(std::sync::Mutex::new(Vec::new()));
        let frontend_task = bind_metrics_frontend(&frontend, db.clone(), live_metrics.clone()).await;
        let flags = Arc::new(FeatureFlagsStore::new(dir.join("flags.toml")));
        let reads = Arc::new(AtomicUsize::new(0));
        let retention_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let retention_report = Arc::new(std::sync::Mutex::new(RetentionPassReport::default()));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let operator = OperatorServices::new(Arc::new(TestRuntime {
            db: db.clone(),
            flags: flags.clone(),
            reads: reads.clone(),
            state_root: dir.to_path_buf(),
            live_metrics: live_metrics.clone(),
            retention_calls: retention_calls.clone(),
            retention_report: retention_report.clone(),
        }));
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
                .local_admission(Arc::new(AllowAll))
                .extra_services(vec![Arc::new(operator)])
                .build(),
        )
        .await
        .unwrap();
        Self {
            frontend,
            flags,
            reads,
            live_metrics,
            retention_calls,
            server,
            frontend_task,
        }
    }

    pub fn set_switch(&self, on: bool) {
        self.flags.set(CLIENT_OPERATOR_API_FLAG, on).unwrap();
    }

    pub fn set_retention_switch(&self, on: bool) {
        self.flags
            .set(boss_feature_flags::OPERATOR_RETENTION_PASS_FLAG, on)
            .unwrap();
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub async fn stop(self) {
        self.server.shutdown().await;
        self.frontend_task.abort();
    }
}

async fn bind_metrics_frontend(
    path: &Path,
    db: WorkDb,
    live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let db = db.clone();
            let live_metrics = live_metrics.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(envelope) = serde_json::from_str::<FrontendRequestEnvelope>(&line) else {
                        continue;
                    };
                    let event = match envelope.payload {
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
                        _ => FrontendEvent::Error {
                            message: "unsupported test frontend request".into(),
                        },
                    };
                    let mut payload = serde_json::to_string(&boss_protocol::FrontendEventEnvelope::response(
                        envelope.request_id,
                        event,
                    ))
                    .unwrap();
                    payload.push('\n');
                    if write.write_all(payload.as_bytes()).await.is_err() {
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
    tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
        .await
        .expect("bossctl timed out")
        .unwrap()
}
