//! End-to-end tests for `WorkCatalogService.GetProjectPlan`, operator caller
//! policy coverage, remote/worker/coordinator enforcement, kill switch trailer,
//! and unknown-method `UNIMPLEMENTED` behavior.

use std::collections::BTreeSet;
use std::sync::Arc;

use boss_client_auth::{ClientApiConfig, ClientAuthStore, RedeemInviteInput, RedeemInviteResult};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    ClientServer, ClientServerStart, DISABLED_FLAG_TRAILER, EngineHealth, EngineStatus, LocalOperationAdmission,
    MethodPolicyTable, RunningServer,
};
use boss_client_operator::{
    OperatorRuntime, OperatorServices, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget,
};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::{
    AppUpdatePhase, AppUpdateResult, Confidence, CoordinatorAccess, CreateProjectInput, EffortLevel,
    EngineToAppRequest, EngineToAppResponse, FrontendRequest, ProjectPlan, ProjectPlanEntry,
    ProjectPlanProposalPayload, ProposalKind, ProposalState, TaskKind,
};
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use boss_protocol_client_convert::project_plan_record_from_proto;
use boss_protocol_client_operator::v1::work_catalog_service_client::WorkCatalogServiceClient;
use boss_protocol_client_operator::v1::{GetProjectPlanRequest, GetProjectPlanResponse};
use boss_work_db::{
    CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus, SubmitWorkerProposalInput, WorkDb,
    WorkDbTestCreators,
};
use hyper_util::rt::TokioIo;
use prost::Message;
use prost_types::FileDescriptorSet;
use tokio::sync::watch;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status};

mod admission_parity;
mod app_update;
mod hosts;
mod metrics;
mod request_admission;
mod retention;

type AdmitDenialCheck = Box<dyn Fn(&FrontendRequest) -> Option<String> + Send + Sync>;
type SharedAdmitDenial = Arc<std::sync::Mutex<Option<AdmitDenialCheck>>>;
type AppUpdateReply = Result<EngineToAppResponse, Box<Status>>;
type AppUpdateHandler = Box<dyn FnMut(&EngineToAppRequest) -> AppUpdateReply + Send>;

struct AppUpdateScript {
    calls: Vec<EngineToAppRequest>,
    next: AppUpdateHandler,
}

impl Default for AppUpdateScript {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            next: Box::new(|_| Ok(up_to_date_app_update())),
        }
    }
}

fn up_to_date_app_update() -> EngineToAppResponse {
    EngineToAppResponse::AppUpdate {
        result: Ok(AppUpdateResult {
            status: AppUpdatePhase::UpToDate,
            from: Some("1.0.0".into()),
            to: None,
            attempt: None,
            reason: None,
            app_version: "1.0.0".into(),
        }),
    }
}

type RetentionCalls = Arc<std::sync::Mutex<Vec<(RetentionPassTarget, Option<RetentionPassPolicy>, bool)>>>;

#[derive(bon::Builder)]
struct TestRuntime {
    db: WorkDb,
    provisioning: Arc<std::sync::Mutex<boss_protocol::WrapperPushOutcome>>,
    admit_denial: SharedAdmitDenial,
    app_update: Arc<std::sync::Mutex<AppUpdateScript>>,
    live_metrics: Arc<std::sync::Mutex<Vec<boss_protocol::MetricLiveEntry>>>,
    retention_calls: RetentionCalls,
    retention_report: Arc<std::sync::Mutex<RetentionPassReport>>,
}

#[async_trait::async_trait]
impl OperatorRuntime for TestRuntime {
    async fn dispatch_local_request(
        &self,
        peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<boss_protocol::FrontendEvent, Box<Status>> {
        self.admit_local_request(peer_pid, &request)?;
        if let Some(event) = boss_client_operator_test_support::control::reply(&request) {
            return Ok(event);
        }
        Ok(match request {
            FrontendRequest::GetDispatchConcurrency => boss_protocol::FrontendEvent::DispatchConcurrencyResult {
                limit: 4,
                max: 32,
                clamped_from: None,
            },
            FrontendRequest::RetryCiJob { reason, .. } => boss_protocol::FrontendEvent::CiJobRetried {
                receipt: boss_protocol::CiJobRetryReceipt::builder()
                    .classification_verdict("infra")
                    .evidence("disk full")
                    .job_id("job-1")
                    .job_name("checks")
                    .pr_url("https://github.com/spinyfin/mono/pull/1")
                    .provider_output("retried")
                    .reason(reason)
                    .build(),
            },
            _ => return Err(Box::new(Status::unimplemented("unexpected request"))),
        })
    }

    fn host_db(&self) -> WorkDb {
        self.db.clone()
    }
    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        self.provisioning.lock().unwrap().clone()
    }

    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, request: &FrontendRequest) -> Result<(), Box<Status>> {
        if let Some(check) = self.admit_denial.lock().unwrap().as_ref()
            && let Some(message) = check(request)
        {
            return Err(Box::new(Status::permission_denied(message)));
        }
        Ok(())
    }

    async fn send_to_app(
        &self,
        request: EngineToAppRequest,
        _wait: std::time::Duration,
    ) -> Result<EngineToAppResponse, Box<Status>> {
        let mut script = self.app_update.lock().unwrap();
        script.calls.push(request.clone());
        (script.next)(&request)
    }

    fn engine_version(&self) -> String {
        "1.0.0".into()
    }

    fn live_metrics(&self) -> Vec<boss_protocol::MetricLiveEntry> {
        self.live_metrics.lock().unwrap().clone()
    }

    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64) {
        let mut entries = self.live_metrics.lock().unwrap();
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

    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        self.retention_calls.lock().unwrap().push((target, policy, dry_run));
        Ok(*self.retention_report.lock().unwrap())
    }
}

struct TestAdmission {
    bg_pid: Option<i32>,
}

impl LocalOperationAdmission for TestAdmission {
    fn admit(
        &self,
        peer_pid: Option<i32>,
        _verb: &str,
        access: CoordinatorAccess,
        is_read: bool,
    ) -> Result<(), String> {
        let is_bg = peer_pid.is_some() && peer_pid == self.bg_pid;
        if is_bg && !(access == CoordinatorAccess::Allow && is_read) {
            return Err("background mutation denied".to_owned());
        }
        Ok(())
    }
}

struct TestHooks {
    provisioning: Arc<std::sync::Mutex<boss_protocol::WrapperPushOutcome>>,
    admit_denial: SharedAdmitDenial,
    app_update: Arc<std::sync::Mutex<AppUpdateScript>>,
}

#[derive(bon::Builder)]
struct TestClients {
    runs: boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient<Channel>,
    runs_remote: boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient<Channel>,
    ci_remote: boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient<Channel>,
    ci: boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient<Channel>,
    local: WorkCatalogServiceClient<Channel>,
    remote: WorkCatalogServiceClient<Channel>,
    hosts: boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient<Channel>,
    hosts_remote: boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient<Channel>,
    hooks: TestHooks,
}

#[derive(bon::Builder)]
struct Fixture {
    _dir: tempfile::TempDir,
    db: WorkDb,
    store: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    server: RunningServer,
    live_metrics: Arc<std::sync::Mutex<Vec<boss_protocol::MetricLiveEntry>>>,
    retention_calls: RetentionCalls,
    retention_report: Arc<std::sync::Mutex<RetentionPassReport>>,
}

impl Fixture {
    async fn start(class: LocalPeerClass, bg_pid: Option<i32>) -> (Self, TestClients) {
        let (dir, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db.clone()).unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let tls_dir = dir.path().join("tls");
        let provisioning = Arc::new(std::sync::Mutex::new(boss_protocol::WrapperPushOutcome::Ok {
            version: "engine-wrapper-version".into(),
            capabilities: vec!["os=linux".into()],
        }));
        let admit_denial: SharedAdmitDenial = Arc::new(std::sync::Mutex::new(None));
        let app_update = Arc::new(std::sync::Mutex::new(AppUpdateScript::default()));
        let live_metrics = Arc::new(std::sync::Mutex::new(Vec::new()));
        let retention_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let retention_report = Arc::new(std::sync::Mutex::new(RetentionPassReport::default()));
        let operator = Arc::new(OperatorServices::new(Arc::new(TestRuntime {
            db: db.clone(),
            provisioning: provisioning.clone(),
            admit_denial: admit_denial.clone(),
            app_update: app_update.clone(),
            live_metrics: live_metrics.clone(),
            retention_calls: retention_calls.clone(),
            retention_report: retention_report.clone(),
        })));
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(dir.path().join("engine.grpc.sock"))
                .config(
                    ClientApiConfig::builder()
                        .listen("127.0.0.1:0")
                        .tls_dir(tls_dir.clone())
                        .build(),
                )
                .fixture(true)
                .auth(store.clone())
                .flags(flags.clone())
                .classify(Arc::new(move |_| class))
                .status(status_rx)
                .local_admission(Arc::new(TestAdmission { bg_pid }))
                .extra_services(vec![operator])
                .build(),
        )
        .await
        .unwrap();
        let path = server.local_path.clone();
        let local = Endpoint::from_static("http://localhost")
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
            }))
            .await
            .unwrap();
        let ca = std::fs::read(tls_dir.join("ca.pem")).unwrap();
        let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
            .unwrap()
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .unwrap()
            .connect()
            .await
            .unwrap();
        (
            Self {
                _dir: dir,
                db,
                store,
                flags,
                server,
                live_metrics,
                retention_calls,
                retention_report,
            },
            TestClients {
                runs: boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient::new(local.clone()),
                runs_remote: boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient::new(
                    remote.clone(),
                ),
                ci_remote:
                    boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient::new(
                        remote.clone(),
                    ),
                ci: boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient::new(
                    local.clone(),
                ),
                hosts: boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient::new(
                    local.clone(),
                ),
                hosts_remote: boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient::new(
                    remote.clone(),
                ),
                local: WorkCatalogServiceClient::new(local),
                remote: WorkCatalogServiceClient::new(remote),
                hooks: TestHooks {
                    provisioning,
                    admit_denial,
                    app_update,
                },
            },
        )
    }

    fn seed_project_plan(&self) -> String {
        let product = self
            .db
            .create_product(
                CreateProductInput::builder()
                    .name("Operator API")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        let project = self
            .db
            .create_project(CreateProjectInput {
                product_id: product.id.clone(),
                name: "Operator API Project".into(),
                description: None,
                goal: None,
                autostart: false,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let design_task = self
            .db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|task| task.kind == TaskKind::Design)
            .unwrap();
        let execution = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(design_task.id.clone())
                    .kind(ExecutionKind::ProjectDesign)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/100', pr_head_sha = 'deadbeef' WHERE id = ?1",
                [&design_task.id],
            )
            .unwrap();
        let plan = ProjectPlan {
            entries: vec![ProjectPlanEntry {
                target_repo_remote_url: None,
                handle: Some("foundation".into()),
                id: None,
                title: "Foundation".into(),
                kind: TaskKind::ProjectTask,
                deliverables: vec!["Caller policy".into()],
                likely_changed_files: vec!["a.rs".into()],
                estimated_changed_files: 1,
                estimated_changed_lines: 20,
                generated_deletions: None,
                effort: EffortLevel::Small,
                reasoning: "Start here".into(),
                description: "First PR".into(),
                ordinal: Some(1),
                deferred: false,
            }],
            edges: Vec::new(),
            merge_order_hints: Vec::new(),
            confidence: Confidence::High,
            notes: "Test plan".into(),
        };
        let payload = ProjectPlanProposalPayload {
            design_task_id: design_task.id.clone(),
            submitted_execution_id: execution.id.clone(),
            pr_url: Some("https://github.com/spinyfin/mono/pull/100".into()),
            pr_head_sha: Some("deadbeef".into()),
            plan,
            continues: vec![],
        };
        let submitted = self
            .db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &design_task.id,
                kind: ProposalKind::ProjectPlan,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "plan-1",
            })
            .unwrap()
            .unwrap();
        assert_eq!(submitted.proposal.state, ProposalState::Applied);
        design_task.id
    }

    fn paired_token(&self) -> String {
        let invite = self.store.create_invite("Phone", 1_000).unwrap();
        let RedeemInviteResult::Redeemed { bearer_token, .. } = self
            .store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret)
                    .device_name("Phone")
                    .platform("ios")
                    .client_version("1")
                    .build(),
                1_000,
            )
            .unwrap()
        else {
            panic!("invite must redeem");
        };
        bearer_token.as_str().to_owned()
    }
}

fn req<T>(body: T, token: Option<&str>) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert(WIRE_EPOCH_METADATA, WIRE_EPOCH.to_string().parse().unwrap());
    if let Some(token) = token {
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    request
}

#[test]
fn every_operator_rpc_has_a_local_only_policy() {
    let path = std::env::var("CLIENT_OPERATOR_V1_DESCRIPTOR").expect("operator descriptor runfile");
    let bytes = std::fs::read(path).expect("read operator descriptor");
    let set = FileDescriptorSet::decode(bytes.as_slice()).expect("decode FileDescriptorSet");
    let mut descriptor_paths = BTreeSet::new();
    for file in &set.file {
        let package = file.package();
        for service in &file.service {
            for method in &service.method {
                descriptor_paths.insert(format!("/{package}.{}/{}", service.name(), method.name()));
            }
        }
    }
    assert!(!descriptor_paths.is_empty());

    let policies = OperatorServices::all_policies();
    let table = MethodPolicyTable::from_policies(policies.iter().copied());
    let policy_paths: BTreeSet<String> = policies.iter().map(|p| p.path.to_owned()).collect();
    assert_eq!(table.len(), policy_paths.len());
    assert_eq!(descriptor_paths, policy_paths);
    for policy in &policies {
        assert!(!policy.device_allowed, "{} must not be device-allowed", policy.path);
    }
}

#[tokio::test]
async fn get_project_plan_enforces_callers_and_round_trips() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let task_id = fixture.seed_project_plan();
    let token = fixture.paired_token();

    // Operator succeeds and round-trips identically.
    let response: GetProjectPlanResponse = clients
        .local
        .get_project_plan(req(
            GetProjectPlanRequest {
                design_task_id: task_id.clone(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.design_task_id, task_id);
    let converted = project_plan_record_from_proto(response.project_plan.unwrap()).unwrap();
    let expected = fixture.db.project_plan_for_design_task(&task_id).unwrap().unwrap();
    assert_eq!(converted, expected);

    // Paired remote device is refused even with a valid token.
    let remote_err = clients
        .remote
        .get_project_plan(req(
            GetProjectPlanRequest {
                design_task_id: task_id.clone(),
            },
            Some(&token),
        ))
        .await
        .unwrap_err();
    assert_eq!(remote_err.code(), Code::PermissionDenied);

    // Unknown method returns UNIMPLEMENTED, never disabled-by-flag.
    let path = fixture.server.local_path.clone();
    let channel = Endpoint::from_static("http://localhost")
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    let mut raw = tonic::client::Grpc::new(channel);
    raw.ready().await.unwrap();
    let request = req((), None);
    let status = raw
        .unary::<(), (), _>(
            request.map(|_| ()),
            tonic::codegen::http::uri::PathAndQuery::from_static("/boss.client.v1.WorkCatalogService/UnknownMethod"),
            tonic::codec::ProstCodec::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);
    assert!(status.metadata().get(DISABLED_FLAG_TRAILER).is_none());

    fixture.server.shutdown().await;
}

#[tokio::test]
async fn workers_are_refused_and_coordinators_are_allowed_for_reads() {
    let (worker, mut worker_clients) = Fixture::start(LocalPeerClass::Worker, None).await;
    let task_id = worker.seed_project_plan();
    let worker_err = worker_clients
        .local
        .get_project_plan(req(
            GetProjectPlanRequest {
                design_task_id: task_id.clone(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(worker_err.code(), Code::PermissionDenied);
    worker.server.shutdown().await;

    let (coordinator, mut coord_clients) = Fixture::start(LocalPeerClass::Coordinator, None).await;
    let coord_task_id = coordinator.seed_project_plan();
    let response = coord_clients
        .local
        .get_project_plan(req(
            GetProjectPlanRequest {
                design_task_id: coord_task_id.clone(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.design_task_id, coord_task_id);
    coordinator.server.shutdown().await;

    let (bg, mut bg_clients) = Fixture::start(LocalPeerClass::Coordinator, Some(std::process::id() as i32)).await;
    let bg_task_id = bg.seed_project_plan();
    let response = bg_clients
        .local
        .get_project_plan(req(
            GetProjectPlanRequest {
                design_task_id: bg_task_id.clone(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.design_task_id, bg_task_id);
    bg.server.shutdown().await;
}
