//! End-to-end tests for `RunsService` read RPCs and `BoardService.ListAttachments`
//! caller policy, kill switch, and database read round-trips.

use std::sync::Arc;

use boss_client_auth::{ClientApiConfig, ClientAuthStore, RedeemInviteInput, RedeemInviteResult};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, ClientServer, ClientServerStart, DISABLED_FLAG_TRAILER, EngineHealth, EngineStatus,
    LocalOperationAdmission, NavigatorProductSnapshot, RunningServer, board_service,
};
use boss_client_operator::{OperatorRuntime, OperatorServices};
use boss_feature_flags::{CLIENT_OPERATOR_API_FLAG, FeatureFlagsStore};
use boss_protocol::{
    CoordinatorAccess, CreateProjectInput, FrontendEvent, FrontendRequest, ProposalKind, ProposalState,
};
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use boss_protocol_client::v1::board_service_client::BoardServiceClient;
use boss_protocol_client::v1::{ListAttachmentsRequest, ListAttachmentsResponse};
use boss_protocol_client_convert::{
    task_field_audit_row_from_proto, work_execution_from_proto, work_run_from_proto, worker_proposal_from_proto,
};
use boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient;
use boss_protocol_client_operator::v1::{
    GetExecutionTranscriptRequest, GetWorkerProposalRequest, ListExecutionsRequest, ListWorkerProposalsRequest,
    ProposalKind as ProtoProposalKind, ProposalState as ProtoProposalState, TranscriptFormat,
};
use boss_work_db::{
    CreateExecutionInput, CreateProductInput, CreateRunInput, CreateTaskInput, ExecutionKind, ExecutionStatus,
    SubmitWorkerProposalInput, WorkDb, WorkDbTestCreators,
};
use hyper_util::rt::TokioIo;
use tokio::sync::{broadcast, watch};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status};

struct TestOperatorRuntime {
    db: WorkDb,
}

#[async_trait::async_trait]
impl OperatorRuntime for TestOperatorRuntime {
    fn host_db(&self) -> WorkDb {
        self.db.clone()
    }

    fn host_provisioning_enabled(&self) -> bool {
        false
    }

    async fn provision_host(&self, _id: &str, _ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        boss_protocol::WrapperPushOutcome::Skipped {
            reason: "not configured in runs_reads test".into(),
        }
    }

    fn read_db(&self) -> Result<WorkDb, Box<Status>> {
        self.db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))
    }

    fn admit_local_request(&self, _peer_pid: Option<i32>, _request: &FrontendRequest) -> Result<(), Box<Status>> {
        Ok(())
    }

    async fn send_to_app(
        &self,
        _request: boss_protocol::EngineToAppRequest,
        _wait: std::time::Duration,
    ) -> Result<boss_protocol::EngineToAppResponse, Box<Status>> {
        Err(Box::new(Status::unimplemented(
            "app update is not configured in runs read tests",
        )))
    }

    fn engine_version(&self) -> String {
        "test-engine".to_owned()
    }

    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        match request {
            FrontendRequest::TailRunTranscript { run_id, lines } => {
                if run_id == "exec_missing" {
                    Ok(FrontendEvent::WorkError {
                        message: "unknown run: exec_missing".to_owned(),
                    })
                } else {
                    let all = vec![
                        r#"{"type":"user","message":{"content":[{"type":"text","text":"prompt"}]}}"#.to_owned(),
                        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#.to_owned(),
                    ];
                    let (tail, truncated) = if lines == 0 || lines >= all.len() {
                        (all, false)
                    } else {
                        (all[all.len() - lines..].to_vec(), true)
                    };
                    Ok(FrontendEvent::RunTranscriptTail {
                        run_id,
                        transcript_path: "/tmp/fixture.jsonl".to_owned(),
                        lines: tail,
                        truncated,
                        driver: Some("claude".to_owned()),
                    })
                }
            }
            other => Err(Box::new(Status::unimplemented(format!("unexpected {other:?}")))),
        }
    }
}

struct TestBoardRuntime {
    db: WorkDb,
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
                db.list_work_attachments_for_work_item(&resolved).unwrap()
            }
            None => db.list_all_work_attachments().unwrap(),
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

struct TestAdmission;

impl LocalOperationAdmission for TestAdmission {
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

struct TestClients {
    runs: RunsServiceClient<Channel>,
    board: BoardServiceClient<Channel>,
    remote_runs: RunsServiceClient<Channel>,
    remote_board: BoardServiceClient<Channel>,
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: WorkDb,
    store: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    server: RunningServer,
}

impl Fixture {
    async fn start(class: LocalPeerClass) -> (Self, TestClients) {
        let (dir, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db.clone()).unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let (changes_tx, _) = broadcast::channel(16);
        let tls_dir = dir.path().join("tls");
        let operator = Arc::new(OperatorServices::new(Arc::new(TestOperatorRuntime { db: db.clone() })));
        let board_runtime = Arc::new(TestBoardRuntime {
            db: db.clone(),
            changes: changes_tx,
        });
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
                .board(board_runtime)
                .local_admission(Arc::new(TestAdmission))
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
            },
            TestClients {
                runs: RunsServiceClient::new(local.clone()),
                board: BoardServiceClient::new(local),
                remote_runs: RunsServiceClient::new(remote.clone()),
                remote_board: BoardServiceClient::new(remote),
            },
        )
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

    fn seed(&self) -> (String, String, String, String, ProposalState) {
        let product = self
            .db
            .create_product(
                CreateProductInput::builder()
                    .name("Runs API")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        let project = self
            .db
            .create_project(CreateProjectInput {
                product_id: product.id.clone(),
                name: "Runs project".into(),
                description: None,
                goal: None,
                autostart: false,
                no_design_task: true,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let task = self
            .db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product.id.clone())
                    .project_id(project.id)
                    .name("Runs task")
                    .build(),
            )
            .unwrap();
        let exec = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(task.id.clone())
                    .kind(ExecutionKind::TaskImplementation)
                    .status(ExecutionStatus::Failed)
                    .build(),
            )
            .unwrap();
        let run = self
            .db
            .create_run(
                CreateRunInput::builder()
                    .execution_id(exec.id.clone())
                    .agent_id("worker-1")
                    .status("failed")
                    .error_text("pre-start failure on run")
                    .build(),
            )
            .unwrap();
        self.db
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO task_status_audit (work_item_id, property, old_value, new_value, actor, basis, changed_at, detail)
                 VALUES (?1, 'reconciliation', 'running', 'orphaned', 'engine', 'reconcile', '1700000000', 'reconciled test')",
                [&task.id],
            )
            .unwrap();
        let proposal = self
            .db
            .submit_worker_proposal_with_liveness(
                SubmitWorkerProposalInput {
                    execution_id: &exec.id,
                    work_item_id: &task.id,
                    kind: ProposalKind::Blocked,
                    payload_json: r#"{"reason":"waiting"}"#,
                    idempotency_key: "p-1",
                },
                &|_| false,
            )
            .unwrap()
            .unwrap()
            .proposal;
        self.db
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attachments (
                     id, execution_id, work_item_id, caption, content_digest,
                     media_type, pixel_width, pixel_height, size_bytes, source_name,
                     created_at, reclaimed_at
                 ) VALUES (?1, ?2, ?3, 'After shot', 'abc123', 'png', 800, 600, 4096, 'shot.png', '1700000010', NULL)",
                [&"atc_test_1", &exec.id.as_str(), &task.id.as_str()],
            )
            .unwrap();
        (task.id, exec.id, run.id, proposal.id, proposal.state)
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
async fn runs_and_attachments_round_trip_and_respect_kill_switch_and_callers() {
    let (fx, mut clients) = Fixture::start(LocalPeerClass::Operator).await;
    let (task_id, exec_id, run_id, proposal_id, proposal_state) = fx.seed();
    let token = fx.paired_token();

    // ListExecutions returns execution, fallback run for failed execution without last_error, and reconciliation audit.
    let execs = clients
        .runs
        .list_executions(req(
            ListExecutionsRequest {
                work_item_id: task_id.clone(),
                offset: 0,
                reconciliation_offset: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(execs.work_item_id, task_id);
    assert_eq!(execs.executions.len(), 1);
    let round_exec = work_execution_from_proto(execs.executions[0].execution.clone().unwrap()).unwrap();
    assert_eq!(round_exec.id, exec_id);
    assert_eq!(execs.executions[0].runs.len(), 1);
    let round_run = work_run_from_proto(execs.executions[0].runs[0].clone());
    assert_eq!(round_run.id, run_id);
    assert_eq!(round_run.error_text.as_deref(), Some("pre-start failure on run"));
    assert_eq!(execs.reconciliation.len(), 1);
    let round_audit = task_field_audit_row_from_proto(execs.reconciliation[0].clone());
    assert_eq!(round_audit.detail.as_deref(), Some("reconciled test"));

    // ListWorkerProposals and GetWorkerProposal round-trip.
    let listed = clients
        .runs
        .list_worker_proposals(req(
            ListWorkerProposalsRequest {
                execution_id: Some(exec_id.clone()),
                work_item_id: Some(task_id.clone()),
                kind: ProtoProposalKind::Blocked as i32,
                state: ProtoProposalState::Unspecified as i32,
                limit: Some(10),
                offset: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.proposals.len(), 1);
    let decoded = worker_proposal_from_proto(listed.proposals[0].clone()).unwrap();
    assert_eq!(decoded.id, proposal_id);
    assert_eq!(decoded.kind, ProposalKind::Blocked);
    assert_eq!(decoded.state, proposal_state);

    let shown = clients
        .runs
        .get_worker_proposal(req(
            GetWorkerProposalRequest {
                proposal_id: proposal_id.clone(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(worker_proposal_from_proto(shown.proposal.unwrap()).unwrap(), decoded);

    let missing_prop = clients
        .runs
        .get_worker_proposal(req(
            GetWorkerProposalRequest {
                proposal_id: "prp_missing".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(missing_prop.code(), Code::NotFound);

    // GetExecutionTranscript parses & renders on engine, honoring tail limit.
    let transcript = clients
        .runs
        .get_execution_transcript(req(
            GetExecutionTranscriptRequest {
                run_id: exec_id.clone(),
                lines: 1,
                format: TranscriptFormat::Text as i32,
                no_tools: false,
                chunk_offset: 0,
                max_response_bytes: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(transcript.line_count, 1);
    assert!(transcript.truncated);
    assert!(
        transcript.events.is_empty(),
        "TEXT must not duplicate events alongside rendered"
    );
    assert!(transcript.rendered.unwrap().contains("done"));

    // BoardService.ListAttachments works locally across all items and scoped to one item.
    let all_att = clients
        .board
        .list_attachments(req(
            ListAttachmentsRequest {
                work_item_id: None,
                offset: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(all_att.attachments.len(), 1);
    assert_eq!(all_att.attachments[0].id, "atc_test_1");

    let scoped_att = clients
        .board
        .list_attachments(req(
            ListAttachmentsRequest {
                work_item_id: Some(task_id.clone()),
                offset: 0,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(scoped_att.attachments.len(), 1);

    // Paired remote devices are refused for all new RPCs, including BoardService.ListAttachments.
    assert_eq!(
        clients
            .remote_runs
            .list_executions(req(
                ListExecutionsRequest {
                    work_item_id: task_id.clone(),
                    offset: 0,
                    reconciliation_offset: 0,
                },
                Some(&token)
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .remote_board
            .list_attachments(req(
                ListAttachmentsRequest {
                    work_item_id: None,
                    offset: 0,
                },
                Some(&token),
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );

    // Turning off client_operator_api returns FAILED_PRECONDITION with x-boss-disabled-flag.
    fx.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    let disabled_runs = clients
        .runs
        .list_executions(req(
            ListExecutionsRequest {
                work_item_id: task_id.clone(),
                offset: 0,
                reconciliation_offset: 0,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(disabled_runs.code(), Code::FailedPrecondition);
    assert_eq!(
        disabled_runs
            .metadata()
            .get(DISABLED_FLAG_TRAILER)
            .and_then(|v| v.to_str().ok()),
        Some(CLIENT_OPERATOR_API_FLAG)
    );
    let disabled_board = clients
        .board
        .list_attachments(req(
            ListAttachmentsRequest {
                work_item_id: None,
                offset: 0,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(disabled_board.code(), Code::FailedPrecondition);
    assert_eq!(
        disabled_board
            .metadata()
            .get(DISABLED_FLAG_TRAILER)
            .and_then(|v| v.to_str().ok()),
        Some(CLIENT_OPERATOR_API_FLAG)
    );

    fx.server.shutdown().await;
}

#[tokio::test]
async fn workers_are_refused_and_coordinators_are_allowed_for_list_attachments_and_runs() {
    let (worker, mut worker_clients) = Fixture::start(LocalPeerClass::Worker).await;
    let (task_id, _, _, _, _) = worker.seed();
    assert_eq!(
        worker_clients
            .runs
            .list_executions(req(
                ListExecutionsRequest {
                    work_item_id: task_id.clone(),
                    offset: 0,
                    reconciliation_offset: 0,
                },
                None
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        worker_clients
            .board
            .list_attachments(req(
                ListAttachmentsRequest {
                    work_item_id: None,
                    offset: 0,
                },
                None,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    worker.server.shutdown().await;

    let (coord, mut coord_clients) = Fixture::start(LocalPeerClass::Coordinator).await;
    let (task_id, _, _, _, _) = coord.seed();
    assert_eq!(
        coord_clients
            .runs
            .list_executions(req(
                ListExecutionsRequest {
                    work_item_id: task_id,
                    offset: 0,
                    reconciliation_offset: 0,
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner()
            .executions
            .len(),
        1
    );
    assert_eq!(
        coord_clients
            .board
            .list_attachments(req(
                ListAttachmentsRequest {
                    work_item_id: None,
                    offset: 0,
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner()
            .attachments
            .len(),
        1
    );
    coord.server.shutdown().await;
}
