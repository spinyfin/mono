//! End-to-end tests for the `RunsService` worker-inspection RPCs: round-trip
//! fidelity, shared admission enforcement, kill-switch trailer handling,
//! validation errors, and caller restrictions.

use std::sync::{Arc, Mutex};

use boss_client_auth::{ClientApiConfig, ClientAuthStore, RedeemInviteInput, RedeemInviteResult};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, ClientServer, ClientServerStart, DISABLED_FLAG_TRAILER, EngineHealth, EngineStatus,
    LocalOperationAdmission, NavigatorProductSnapshot, RunningServer,
};
use boss_client_operator::{OperatorRuntime, OperatorServices};
use boss_feature_flags::{CLIENT_OPERATOR_API_FLAG, FeatureFlagsStore};
use boss_protocol::{
    CoordinatorAccess, DispatcherStatsReport, ExecutionKind, ExecutionStatus, FrontendEvent, FrontendRequest,
    HostedPaneState, HostedPaneStatus, LaunchPromptState, LaunchPromptSummary, LiveStatusDebugReport,
    LiveStatusSlotDebug, LiveWorkerState, ProbeDeliveryState, ProbeResumeEvidence, Task, TaskKind, TaskRuntime,
    TaskStatus, TmuxAdoptionState, TmuxWorkerStatus, WorkAttentionItem, WorkExecution, WorkItem, WorkRun,
    WorkerActivity, WorkerPoolClaimEntry, WorkerPoolEntry, WorkspacePoolEntry,
};
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use boss_protocol_client::v1::ListAttachmentsResponse;
use boss_protocol_client_convert::{
    hosted_pane_status_from_proto, launch_prompt_state_from_proto, launch_prompt_summary_from_proto,
    live_status_debug_report_from_proto, live_worker_state_from_proto, probe_delivery_state_from_proto,
    probe_resume_evidence_from_proto, task_runtime_from_proto, tmux_worker_status_from_proto,
    work_execution_from_proto, work_item_attention_item_from_proto, work_item_from_proto, work_run_from_proto,
    worker_pool_entry_from_proto, workspace_pool_entry_from_proto,
};
use boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient;
use boss_protocol_client_operator::v1::{
    GetExecutionRequest, GetLaunchPromptRequest, GetLiveStatusDiagnosticsRequest, GetPoolSummariesRequest,
    GetProbeStatusRequest, GetRunRequest, GetTaskRuntimeRequest, GetWorkItemDetailRequest, ListLiveWorkersRequest,
    ListRunsRequest, ListWorkItemAttentionItemsRequest, ListWorkerPanesRequest,
};
use boss_work_db::WorkDb;
use hyper_util::rt::TokioIo;
use tokio::sync::{broadcast, watch};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status};

#[derive(bon::Builder)]
struct InspectionData {
    live: LiveWorkerState,
    pane: HostedPaneStatus,
    tmux: TmuxWorkerStatus,
    execution: WorkExecution,
    run: WorkRun,
    runtime: TaskRuntime,
    worker_pool: WorkerPoolEntry,
    workspace: WorkspacePoolEntry,
    launch: LaunchPromptSummary,
    debug_report: LiveStatusDebugReport,
    work_item: WorkItem,
    attention: WorkAttentionItem,
}

impl InspectionData {
    fn sample() -> Self {
        let mut live = LiveWorkerState::new_spawning(3, "exec_1", "opus", 1234, None);
        live.name = "Data".to_owned();
        live.activity = WorkerActivity::Working;
        live.execution_id = Some("exec_1".to_owned());
        live.work_item_id = Some("task_1".to_owned());
        live.live_status = Some("inspecting".to_owned());
        Self {
            work_item: WorkItem::Task(
                Task::builder()
                    .id("task_1")
                    .product_id("prod_1")
                    .kind(TaskKind::Task)
                    .name("Inspect")
                    .description("details")
                    .status(TaskStatus::Todo)
                    .created_at("1800000000")
                    .updated_at("1800000001")
                    .dispatch_failed_reason("churn_guard_parked")
                    .dispatch_failed_error("restarted too often")
                    .build(),
            ),
            attention: WorkAttentionItem {
                id: "attn_1".to_owned(),
                body_markdown: "body".to_owned(),
                created_at: "1800000002".to_owned(),
                kind: "churn_guard_parked".to_owned(),
                status: "open".to_owned(),
                title: "Parked".to_owned(),
                execution_id: Some("exec_1".to_owned()),
                resolved_at: None,
                work_item_id: Some("task_1".to_owned()),
                converted_task_id: None,
            },
            live,
            pane: HostedPaneStatus {
                slot_id: 3,
                run_id: "exec_1".to_owned(),
                crew_name: "Data".to_owned(),
                summary: Some("inspecting".to_owned()),
                task_title: Some("Inspect".to_owned()),
                state: HostedPaneState::Live,
            },
            tmux: TmuxWorkerStatus {
                execution_id: "exec_1".to_owned(),
                session_name: Some("boss-exec_1".to_owned()),
                adoption_state: TmuxAdoptionState::Adopted,
                pane_dead: Some(false),
                last_output_at: Some("2027-01-01T00:00:00Z".to_owned()),
                attach_command: Some("tmux -L boss attach -t boss-exec_1".to_owned()),
            },
            execution: WorkExecution::builder()
                .id("exec_1")
                .work_item_id("task_1")
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Running)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .created_at("1800000000")
                .build(),
            run: WorkRun::builder()
                .id("run_1")
                .agent_id("agent_1")
                .execution_id("exec_1")
                .created_at("1800000001")
                .status("running")
                .build(),
            runtime: TaskRuntime::builder()
                .work_item_id("task_1")
                .execution_id("exec_1")
                .current_run_id("run_1")
                .execution_status(ExecutionStatus::Running)
                .build(),
            worker_pool: WorkerPoolEntry {
                name: "main".to_owned(),
                capacity: 16,
                idle: 15,
                claims: vec![WorkerPoolClaimEntry {
                    worker_id: "worker-1".to_owned(),
                    execution_id: "exec_1".to_owned(),
                    execution_status: Some("running".to_owned()),
                    work_item_id: Some("task_1".to_owned()),
                    live: true,
                    spilled_from_pool: None,
                }],
                effective_cap: Some(8),
            },
            workspace: WorkspacePoolEntry {
                workspace_id: "mono-1".to_owned(),
                workspace_path: "/tmp/mono-1".to_owned(),
                state: "leased".to_owned(),
                lease_id: Some("lease_1".to_owned()),
                holder: Some("boss".to_owned()),
                task: Some("Inspect".to_owned()),
                leased_at_epoch_s: Some(10),
                lease_expires_at_epoch_s: Some(20),
                execution_id: Some("exec_1".to_owned()),
            },
            launch: LaunchPromptSummary {
                launch_id: 2,
                driver: "codex".to_owned(),
                model: "gpt-5".to_owned(),
                transport: "tui".to_owned(),
                created_at: "2027-01-01T00:00:00Z".to_owned(),
                prompt_bytes: 5,
                arms: None,
                applications: Default::default(),
                instruction_payload: None,
                instruction_payloads: Some(Vec::new()),
                experiment_directives: Some(Vec::new()),
                launch_options: None,
            },
            debug_report: LiveStatusDebugReport {
                engine_version: "1.0.0".to_owned(),
                engine_build_sha: "abc".to_owned(),
                engine_build_dirty: false,
                engine_build_time: "2027-01-01T00:00:00Z".to_owned(),
                engine_binary_fingerprint: "fp".to_owned(),
                engine_process_started_at: "2027-01-01T00:00:01Z".to_owned(),
                anthropic_api_key_present: true,
                tracked_slot_count: 1,
                disabled_slot_count: 0,
                review_guide_reenqueue: None,
                dispatcher_stats: DispatcherStatsReport::default(),
                slots: vec![LiveStatusSlotDebug {
                    slot_id: 3,
                    task_running: true,
                    disabled: false,
                    last_trigger_kind: Some("stop".to_owned()),
                    last_trigger_at: None,
                    last_real_trigger_kind: None,
                    last_real_trigger_at: None,
                    last_synthetic_trigger_at: None,
                    last_outcome_tag: None,
                    last_outcome_detail: None,
                    last_outcome_at: None,
                    last_success_at: None,
                    last_success_text: None,
                    transcript_path: None,
                    last_redacted_bytes: None,
                }],
            },
        }
    }
}

struct RecordingRuntime {
    db: WorkDb,
    data: InspectionData,
    admitted: Arc<Mutex<Vec<String>>>,
    dispatched: Arc<Mutex<Vec<String>>>,
    deny: Arc<Mutex<Option<String>>>,
}

#[async_trait::async_trait]
impl OperatorRuntime for RecordingRuntime {
    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, request: &FrontendRequest) -> Result<(), Box<Status>> {
        self.admitted.lock().unwrap().push(format!("{request:?}"));
        if let Some(reason) = self.deny.lock().unwrap().clone() {
            return Err(Box::new(Status::permission_denied(reason)));
        }
        Ok(())
    }

    fn host_db(&self) -> WorkDb {
        self.db.clone()
    }

    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        boss_protocol::WrapperPushOutcome::Skipped {
            reason: "unused".to_owned(),
        }
    }

    async fn send_to_app(
        &self,
        _request: boss_protocol::EngineToAppRequest,
        _wait: std::time::Duration,
    ) -> Result<boss_protocol::EngineToAppResponse, Box<Status>> {
        Err(Box::new(Status::unimplemented("unused")))
    }

    fn engine_version(&self) -> String {
        "test-engine".to_owned()
    }

    async fn dispatch_local_request(
        &self,
        peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        self.dispatched.lock().unwrap().push(format!("{request:?}"));
        self.admit_local_request(peer_pid, &request)?;
        Ok(match request {
            FrontendRequest::ListWorkerLiveStates => FrontendEvent::WorkerLiveStatesList {
                sequence: 7,
                states: vec![self.data.live.clone()],
                doing_sections: Default::default(),
                queued_dispatch: Default::default(),
            },
            FrontendRequest::ListHostedPaneStatuses => FrontendEvent::HostedPaneStatusList {
                panes: vec![self.data.pane.clone()],
            },
            FrontendRequest::ListTmuxWorkerStatuses => FrontendEvent::TmuxWorkerStatusesList {
                statuses: vec![self.data.tmux.clone()],
            },
            FrontendRequest::GetExecution { id } if id == "missing" => FrontendEvent::WorkError {
                message: "unknown execution: missing".to_owned(),
            },
            FrontendRequest::GetExecution { .. } => FrontendEvent::ExecutionResult {
                execution: self.data.execution.clone(),
            },
            FrontendRequest::GetRun { .. } => FrontendEvent::RunResult {
                run: self.data.run.clone(),
            },
            FrontendRequest::ListRuns { execution_id } => FrontendEvent::RunsList {
                execution_id,
                runs: vec![self.data.run.clone()],
            },
            FrontendRequest::GetTaskRuntime { .. } => FrontendEvent::TaskRuntimeResult {
                runtime: self.data.runtime.clone(),
            },
            FrontendRequest::GetWorkItem { id } if id == "missing" => FrontendEvent::WorkError {
                message: "unknown work item: missing".to_owned(),
            },
            FrontendRequest::GetWorkItem { .. } => FrontendEvent::WorkItemResult {
                item: self.data.work_item.clone(),
            },
            FrontendRequest::ListAttentionItemsForWorkItem { work_item_id } => {
                FrontendEvent::AttentionItemsForWorkItemList {
                    work_item_id,
                    items: vec![self.data.attention.clone()],
                }
            }
            FrontendRequest::WorkerPoolSummary => FrontendEvent::WorkerPoolSummaryResult {
                pools: vec![self.data.worker_pool.clone()],
            },
            FrontendRequest::WorkspacePoolSummary => FrontendEvent::WorkspacePoolSummaryResult {
                workspaces: vec![self.data.workspace.clone()],
            },
            FrontendRequest::GetExecutionLaunchPrompt { execution_id, .. } => FrontendEvent::ExecutionLaunchPrompt {
                execution_id,
                state: LaunchPromptState::Recorded,
                launch: Some(self.data.launch.clone()),
                prompt: Some("hello".to_owned()),
            },
            FrontendRequest::ProbeStatus { probe_id } if probe_id == "probe-missing" => FrontendEvent::WorkError {
                message: "unknown probe id: probe-missing".to_owned(),
            },
            FrontendRequest::ProbeStatus { probe_id } => FrontendEvent::ProbeStatusResult {
                run_id: "exec_1".to_owned(),
                probe_id,
                state: ProbeDeliveryState::Consumed,
                urgent: true,
                detail: Some("delivered".to_owned()),
                submitted: Some(true),
                resumed: Some(ProbeResumeEvidence::Confirmed),
            },
            FrontendRequest::DebugLiveStatusPipeline => FrontendEvent::LiveStatusDebugReportEvent {
                report: self.data.debug_report.clone(),
            },
            other => {
                return Err(Box::new(Status::unimplemented(format!("unexpected {other:?}"))));
            }
        })
    }
}

struct DummyBoard(broadcast::Sender<BoardChange>);

#[async_trait::async_trait]
impl BoardRuntime for DummyBoard {
    async fn load_navigator_snapshot(&self, _product_id: &str) -> Result<NavigatorProductSnapshot, Box<Status>> {
        Ok(NavigatorProductSnapshot {
            revision: 1,
            cards: Vec::new(),
        })
    }

    async fn get_work_item(&self, _work_item_id: &str) -> Result<boss_protocol_client::v1::WorkItem, Box<Status>> {
        Err(Box::new(Status::not_found("unused")))
    }

    async fn list_attachments(&self, _work_item_id: Option<&str>) -> Result<ListAttachmentsResponse, Box<Status>> {
        Ok(ListAttachmentsResponse::default())
    }

    fn subscribe_board_changes(&self) -> broadcast::Receiver<BoardChange> {
        self.0.subscribe()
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

#[derive(bon::Builder)]
struct Fixture {
    _dir: tempfile::TempDir,
    store: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    admitted: Arc<Mutex<Vec<String>>>,
    dispatched: Arc<Mutex<Vec<String>>>,
    deny: Arc<Mutex<Option<String>>>,
    server: RunningServer,
    local: RunsServiceClient<Channel>,
    remote: RunsServiceClient<Channel>,
}

impl Fixture {
    async fn start(class: LocalPeerClass) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("state.db")).unwrap();
        let store = ClientAuthStore::open(db.clone()).unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        let admitted = Arc::new(Mutex::new(Vec::new()));
        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let deny = Arc::new(Mutex::new(None));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let (changes_tx, _) = broadcast::channel(8);
        let runtime = Arc::new(RecordingRuntime {
            db,
            data: InspectionData::sample(),
            admitted: admitted.clone(),
            dispatched: dispatched.clone(),
            deny: deny.clone(),
        });
        let tls_dir = dir.path().join("tls");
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
                .board(Arc::new(DummyBoard(changes_tx)))
                .local_admission(Arc::new(AllowAll))
                .extra_services(vec![Arc::new(OperatorServices::new(runtime))])
                .build(),
        )
        .await
        .unwrap();
        let path = server.local_path.clone();
        let local_ch = Endpoint::from_static("http://localhost")
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
            }))
            .await
            .unwrap();
        let ca = std::fs::read(tls_dir.join("ca.pem")).unwrap();
        let remote_ch = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
            .unwrap()
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            _dir: dir,
            store,
            flags,
            admitted,
            dispatched,
            deny,
            server,
            local: RunsServiceClient::new(local_ch),
            remote: RunsServiceClient::new(remote_ch),
        }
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

#[tokio::test]
async fn all_inspection_rpcs_round_trip_and_admit_legacy_requests() {
    let mut fx = Fixture::start(LocalPeerClass::Operator).await;
    let sample = InspectionData::sample();

    let live = fx
        .local
        .list_live_workers(req(ListLiveWorkersRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(live.sequence, 7);
    assert_eq!(
        live_worker_state_from_proto(live.states[0].clone()).unwrap(),
        sample.live
    );

    let panes = fx
        .local
        .list_worker_panes(req(
            ListWorkerPanesRequest {
                include_hosted: true,
                include_tmux: true,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        hosted_pane_status_from_proto(panes.hosted_panes[0].clone()).unwrap(),
        sample.pane
    );
    assert_eq!(
        tmux_worker_status_from_proto(panes.tmux_statuses[0].clone()).unwrap(),
        sample.tmux
    );
    let hosted_only = fx
        .local
        .list_worker_panes(req(
            ListWorkerPanesRequest {
                include_hosted: true,
                include_tmux: false,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(hosted_only.hosted_panes.len(), 1);
    assert!(hosted_only.tmux_statuses.is_empty());
    assert_eq!(
        fx.local
            .list_worker_panes(req(
                ListWorkerPanesRequest {
                    include_hosted: false,
                    include_tmux: false,
                },
                None,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );

    let exec = fx
        .local
        .get_execution(req(
            GetExecutionRequest {
                id: "exec_1".to_owned(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        serde_json::to_value(work_execution_from_proto(exec.execution.unwrap()).unwrap()).unwrap(),
        serde_json::to_value(&sample.execution).unwrap()
    );
    let missing_exec = fx
        .local
        .get_execution(req(
            GetExecutionRequest {
                id: "missing".to_owned(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(missing_exec.code(), Code::FailedPrecondition);
    assert!(missing_exec.message().contains("unknown execution: missing"));

    let run = fx
        .local
        .get_run(req(GetRunRequest { id: "run_1".to_owned() }, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        serde_json::to_value(work_run_from_proto(run.run.unwrap())).unwrap(),
        serde_json::to_value(&sample.run).unwrap()
    );

    let runs = fx
        .local
        .list_runs(req(
            ListRunsRequest {
                execution_id: "exec_1".to_owned(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(runs.execution_id, "exec_1");
    assert_eq!(runs.runs.len(), 1);

    let runtime = fx
        .local
        .get_task_runtime(req(
            GetTaskRuntimeRequest {
                work_item_id: "task_1".to_owned(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        serde_json::to_value(task_runtime_from_proto(runtime.runtime.unwrap()).unwrap()).unwrap(),
        serde_json::to_value(&sample.runtime).unwrap()
    );

    let detail = fx
        .local
        .get_work_item_detail(req(
            GetWorkItemDetailRequest {
                work_item: "T1".to_owned(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        serde_json::to_value(work_item_from_proto(detail.work_item.unwrap()).unwrap()).unwrap(),
        serde_json::to_value(&sample.work_item).unwrap()
    );
    let missing_item = fx
        .local
        .get_work_item_detail(req(
            GetWorkItemDetailRequest {
                work_item: "missing".to_owned(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(missing_item.code(), Code::FailedPrecondition);
    assert!(missing_item.message().contains("unknown work item: missing"));

    let attention = fx
        .local
        .list_work_item_attention_items(req(
            ListWorkItemAttentionItemsRequest {
                work_item_id: "task_1".to_owned(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(attention.work_item_id, "task_1");
    assert_eq!(
        serde_json::to_value(work_item_attention_item_from_proto(attention.items[0].clone())).unwrap(),
        serde_json::to_value(&sample.attention).unwrap()
    );

    let pools = fx
        .local
        .get_pool_summaries(req(
            GetPoolSummariesRequest {
                include_workers: true,
                include_workspaces: true,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        worker_pool_entry_from_proto(pools.worker_pools[0].clone()).unwrap(),
        sample.worker_pool
    );
    assert_eq!(
        workspace_pool_entry_from_proto(pools.workspaces[0].clone()),
        sample.workspace
    );
    assert_eq!(
        fx.local
            .get_pool_summaries(req(
                GetPoolSummariesRequest {
                    include_workers: false,
                    include_workspaces: false,
                },
                None,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );

    let prompt = fx
        .local
        .get_launch_prompt(req(
            GetLaunchPromptRequest {
                execution_id: "exec_1".to_owned(),
                launch_id: Some(2),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        launch_prompt_state_from_proto(prompt.state).unwrap(),
        LaunchPromptState::Recorded
    );
    assert_eq!(launch_prompt_summary_from_proto(prompt.launch.unwrap()), sample.launch);
    assert_eq!(prompt.prompt.as_deref(), Some("hello"));

    let probe = fx
        .local
        .get_probe_status(req(
            GetProbeStatusRequest {
                probe_id: "probe-1".to_owned(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        probe_delivery_state_from_proto(probe.state).unwrap(),
        ProbeDeliveryState::Consumed
    );
    assert_eq!(
        probe_resume_evidence_from_proto(probe.resumed.unwrap()).unwrap(),
        ProbeResumeEvidence::Confirmed
    );

    let debug = fx
        .local
        .get_live_status_diagnostics(req(GetLiveStatusDiagnosticsRequest {}, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        live_status_debug_report_from_proto(debug.report.unwrap()).unwrap(),
        sample.debug_report
    );

    let admitted = fx.admitted.lock().unwrap().clone();
    let dispatched = fx.dispatched.lock().unwrap().clone();
    assert!(!dispatched.is_empty());
    assert_eq!(
        admitted, dispatched,
        "every dispatched request must be admitted exactly once, and nothing else"
    );

    // Admission refusal propagates as PermissionDenied.
    *fx.deny.lock().unwrap() = Some("blocked by admission".to_owned());
    let err = fx
        .local
        .list_live_workers(req(ListLiveWorkersRequest {}, None))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert!(err.message().contains("blocked by admission"));
    fx.server.shutdown().await;
}

#[tokio::test]
async fn kill_switch_workers_and_remote_devices_are_enforced() {
    let mut fx = Fixture::start(LocalPeerClass::Operator).await;
    let token = fx.paired_token();

    assert_eq!(
        fx.remote
            .list_live_workers(req(ListLiveWorkersRequest {}, Some(&token)))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );

    fx.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    let status = fx
        .local
        .list_live_workers(req(ListLiveWorkersRequest {}, None))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(
        status
            .metadata()
            .get(DISABLED_FLAG_TRAILER)
            .and_then(|v| v.to_str().ok()),
        Some(CLIENT_OPERATOR_API_FLAG)
    );
    assert!(
        fx.admitted.lock().unwrap().is_empty(),
        "kill switch must run before handler"
    );
    fx.server.shutdown().await;

    let mut worker = Fixture::start(LocalPeerClass::Worker).await;
    assert_eq!(
        worker
            .local
            .list_live_workers(req(ListLiveWorkersRequest {}, None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    worker.server.shutdown().await;
}
