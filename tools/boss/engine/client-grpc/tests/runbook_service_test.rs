use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_client_auth::{ClientApiConfig, ClientAuthStore, RedeemInviteInput, RedeemInviteResult};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, ClientServer, ClientServerStart, DISABLED_FLAG_TRAILER, EngineHealth, EngineStatus,
    NavigatorProductSnapshot, RunbookCaller, RunbookChange, RunbookRuntime, RunbookSnapshotState, RunningServer,
    StepActionExecutor, build_runbook_snapshot_from_markdown,
};
use boss_engine_storage_values::runbook::{
    LocalSigningFacts as StorageLocalSigningFacts, RunbookRun, RunbookStepState as StorageStepState, StepState,
};
use boss_feature_flags::{CLIENT_NETWORK_API_FLAG, FeatureFlagsStore};
use boss_protocol_client::negotiate::{
    RUNBOOK_STEP_AGENT_CAPABILITY, RUNBOOKS_CAPABILITY, WIRE_EPOCH, WIRE_EPOCH_METADATA,
};
use boss_protocol_client::v1::board_service_client::BoardServiceClient;
use boss_protocol_client::v1::runbook_service_client::RunbookServiceClient;
use boss_protocol_client::v1::session_service_client::SessionServiceClient;
use boss_protocol_client::v1::*;
use boss_work_db::flags::RUNBOOK_SURFACE;
use futures::StreamExt;
use hyper_util::rt::TokioIo;
use tokio::sync::{broadcast, watch};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Request, Status};

const SAMPLE_RUNBOOK_MD: &str = r#"---
kind: runbook
title: Sample Setup Runbook
order: sequential
classes:
  ci-mac:
    os: macos
hosts:
  horza:
    class: ci-mac
---

# Sample Setup Runbook

- [ ] Configure host access {#host-setup who=person hosts=ci-mac after=none}

  Copy the key to `<host>`:

  ```sh
  ssh <host> 'echo ok'
  ```

  ```runbook-check
  kind: none
  reason: Manual host verification in unit test fixture
  ```

- [ ] Verify signing files {#signing-files who=person after=host-setup}

  ```runbook-check
  kind: apple_signing_files
  team_id: "6ZYE3S7J62"
  ```

- [ ] Trigger release {#enable-and-build who=agent approval=required after=signing-files}

  ```runbook-check
  kind: buildkite_api
  endpoint: /v2/organizations/flunge/pipelines/mono-boss-ios-release
  ```

  ```runbook-act
  kind: buildkite.set_env_and_create_build
  ```
"#;

struct MockRunbookState {
    run: RunbookRun,
    markdown: String,
    last_check_reason: Option<RunbookCheckReason>,
    last_signing_facts: Option<StorageLocalSigningFacts>,
    last_mark_done: Option<(String, bool)>,
}

struct MockRunbookRuntime {
    state: Mutex<HashMap<String, MockRunbookState>>,
    tx: broadcast::Sender<RunbookChange>,
}

impl MockRunbookRuntime {
    fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(64);
        Arc::new(Self {
            state: Mutex::new(HashMap::new()),
            tx,
        })
    }

    fn seed(&self, work_item_id: &str) {
        let steps = vec![
            step_state("host-setup", "none", StepState::Ready),
            step_state("signing-files", "apple_signing_files", StepState::Blocked),
            step_state("enable-and-build", "buildkite_api", StepState::Blocked),
        ];
        let run = RunbookRun::builder()
            .id("rbr_1")
            .work_item_id(work_item_id)
            .source_kind("inline_description")
            .definition_sha256("def-v1")
            .created_at("2027-01-01T00:00:00Z")
            .updated_at("2027-01-01T00:00:00Z")
            .steps(steps)
            .build();
        self.state.lock().unwrap().insert(
            work_item_id.to_owned(),
            MockRunbookState {
                run,
                markdown: SAMPLE_RUNBOOK_MD.to_owned(),
                last_check_reason: None,
                last_signing_facts: None,
                last_mark_done: None,
            },
        );
    }

    fn set_step_state(&self, work_item_id: &str, step_id: &str, new_state: StepState) {
        {
            let mut map = self.state.lock().unwrap();
            let entry = map.get_mut(work_item_id).unwrap();
            let step = entry.run.steps.iter_mut().find(|s| s.step_id == step_id).unwrap();
            step.state = new_state;
        }
        let _ = self.tx.send(RunbookChange {
            work_item_id: work_item_id.to_owned(),
        });
    }

    fn bump_definition(&self, work_item_id: &str, new_sha: &str) {
        {
            let mut map = self.state.lock().unwrap();
            let entry = map.get_mut(work_item_id).unwrap();
            entry.run.definition_sha256 = new_sha.to_owned();
        }
        let _ = self.tx.send(RunbookChange {
            work_item_id: work_item_id.to_owned(),
        });
    }
}

fn step_state(id: &str, kind: &str, state: StepState) -> StorageStepState {
    StorageStepState::builder()
        .step_id(id)
        .state(state)
        .check_kind(kind)
        .check_fingerprint_sha256(format!("fp-{id}"))
        .check_stale(false)
        .active(true)
        .build()
}

#[async_trait::async_trait]
impl RunbookRuntime for MockRunbookRuntime {
    async fn load_runbook_snapshot(&self, work_item_id: &str) -> Result<RunbookSnapshotState, Box<Status>> {
        let map = self.state.lock().unwrap();
        let entry = map
            .get(work_item_id)
            .ok_or_else(|| Box::new(Status::not_found("runbook not found")))?;
        let snapshot = build_runbook_snapshot_from_markdown(&entry.run, &entry.markdown, "Sample Task", false)?;
        Ok(RunbookSnapshotState { snapshot })
    }

    async fn run_check(
        &self,
        _caller: RunbookCaller,
        request: RunCheckRequest,
    ) -> Result<RunCheckResponse, Box<Status>> {
        let mut map = self.state.lock().unwrap();
        let entry = map
            .get_mut(&request.work_item_id)
            .ok_or_else(|| Box::new(Status::not_found("runbook not found")))?;
        entry.last_check_reason = Some(RunbookCheckReason::try_from(request.reason).unwrap());
        Ok(RunCheckResponse {
            run_id: entry.run.id.clone(),
            results: vec![RunCheckStepResult {
                step_id: request.step_id,
                skipped_fresh: false,
                skipped_uncheckable: false,
                unavailable: false,
                state: RunbookStepState::Ready as i32,
                summary: Some("checked".into()),
            }],
        })
    }

    async fn record_local_signing_check(
        &self,
        _caller: RunbookCaller,
        work_item_id: &str,
        step_id: &str,
        facts: StorageLocalSigningFacts,
    ) -> Result<RecordLocalSigningCheckResponse, Box<Status>> {
        let mut map = self.state.lock().unwrap();
        let entry = map
            .get_mut(work_item_id)
            .ok_or_else(|| Box::new(Status::not_found("runbook not found")))?;
        entry.last_signing_facts = Some(facts);
        Ok(RecordLocalSigningCheckResponse {
            run_id: entry.run.id.clone(),
            step_id: step_id.to_owned(),
            state: RunbookStepState::Checked as i32,
            summary: Some("cert & profile match".into()),
        })
    }

    async fn mark_unverifiable_step_done(
        &self,
        _caller: RunbookCaller,
        request: MarkUnverifiableStepDoneRequest,
    ) -> Result<MarkUnverifiableStepDoneResponse, Box<Status>> {
        let mut map = self.state.lock().unwrap();
        let entry = map
            .get_mut(&request.work_item_id)
            .ok_or_else(|| Box::new(Status::not_found("runbook not found")))?;
        entry.last_mark_done = Some((request.step_id.clone(), request.done));
        let next = if request.done {
            StepState::UnverifiableDone
        } else {
            StepState::Ready
        };
        if let Some(step) = entry.run.steps.iter_mut().find(|s| s.step_id == request.step_id) {
            step.state = next;
        }
        let _ = self.tx.send(RunbookChange {
            work_item_id: request.work_item_id.clone(),
        });
        Ok(MarkUnverifiableStepDoneResponse {
            run_id: entry.run.id.clone(),
            step_id: request.step_id,
            state: if request.done {
                RunbookStepState::UnverifiableDone as i32
            } else {
                RunbookStepState::Ready as i32
            },
        })
    }

    fn subscribe_runbook_changes(&self) -> broadcast::Receiver<RunbookChange> {
        self.tx.subscribe()
    }
}

struct MockStepActionExecutor {
    started: Mutex<Vec<String>>,
}

impl MockStepActionExecutor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl StepActionExecutor for MockStepActionExecutor {
    fn is_available(&self) -> bool {
        true
    }

    async fn start_step_agent(
        &self,
        _caller: RunbookCaller,
        request: StartStepAgentRequest,
    ) -> Result<StartStepAgentResponse, Box<Status>> {
        self.started.lock().unwrap().push(request.step_id.clone());
        Ok(StartStepAgentResponse {
            run_id: "rbr_1".into(),
            step_id: request.step_id,
            state: RunbookStepState::AwaitingApproval as i32,
            pending_proposal_json: Some("{\"op\":\"patch\"}".into()),
            pending_proposal_sha256: Some("abc".into()),
        })
    }

    async fn approve_step_action(
        &self,
        _caller: RunbookCaller,
        request: ApproveStepActionRequest,
    ) -> Result<ApproveStepActionResponse, Box<Status>> {
        Ok(ApproveStepActionResponse {
            run_id: "rbr_1".into(),
            step_id: request.step_id,
            state: RunbookStepState::AgentRunning as i32,
        })
    }

    async fn cancel_step_action(
        &self,
        _caller: RunbookCaller,
        request: CancelStepActionRequest,
    ) -> Result<CancelStepActionResponse, Box<Status>> {
        Ok(CancelStepActionResponse {
            run_id: "rbr_1".into(),
            step_id: request.step_id,
            state: RunbookStepState::Ready as i32,
        })
    }
}

struct MockBoardRuntime {
    tx: broadcast::Sender<BoardChange>,
}

impl MockBoardRuntime {
    fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(8);
        Arc::new(Self { tx })
    }
}

#[async_trait::async_trait]
impl BoardRuntime for MockBoardRuntime {
    async fn load_navigator_snapshot(&self, product_id: &str) -> Result<NavigatorProductSnapshot, Box<Status>> {
        Ok(NavigatorProductSnapshot {
            revision: 1,
            cards: vec![NavigatorCard {
                root_id: "task_1".into(),
                product_id: product_id.to_owned(),
                title: "Setup".into(),
                section: NavigatorSection::NeedsAttention as i32,
                sort_key: "2|0".into(),
                reason_label: "Human work".into(),
                human_driven: true,
                runbook: Some(RunbookSummary {
                    checked_steps: 1,
                    total_steps: 3,
                    ..Default::default()
                }),
                ..Default::default()
            }],
        })
    }

    async fn get_work_item(&self, work_item_id: &str) -> Result<WorkItem, Box<Status>> {
        let summary = RunbookSummary {
            checked_steps: 1,
            total_steps: 3,
            ..Default::default()
        };
        Ok(WorkItem {
            work_item_id: work_item_id.to_owned(),
            root_id: work_item_id.to_owned(),
            product_id: "prod_1".into(),
            title: "Setup".into(),
            card: Some(NavigatorCard {
                root_id: work_item_id.to_owned(),
                product_id: "prod_1".into(),
                runbook: Some(summary.clone()),
                ..Default::default()
            }),
            runbook: Some(summary),
            ..Default::default()
        })
    }

    fn subscribe_board_changes(&self) -> broadcast::Receiver<BoardChange> {
        self.tx.subscribe()
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _dir: tempfile::TempDir,
    flags: Arc<FeatureFlagsStore>,
    runtime: Arc<MockRunbookRuntime>,
    server: RunningServer,
    local_channel: Channel,
    remote_channel: Channel,
    bearer: String,
}

impl Fixture {
    async fn start(peer_class: LocalPeerClass, executor: Option<Arc<dyn StepActionExecutor>>) -> Self {
        let (dir, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db).unwrap();
        let mut flag_specs = boss_feature_flags::REGISTRY.clone();
        for entry in boss_work_db::flags::FLAG_DECLARATION.entries {
            flag_specs.push(entry.spec.clone());
            flag_specs.extend(entry.companion.clone());
        }
        let flags = Arc::new(FeatureFlagsStore::with_registries(
            dir.path().join("flags.toml"),
            flag_specs,
            boss_feature_flags::EXPERIMENT_REGISTRY.clone(),
        ));
        flags.set(CLIENT_NETWORK_API_FLAG, true).unwrap();
        let (_, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            health_message: "ok".into(),
            dispatch_paused: false,
            products: vec![],
            engine_version: "test".into(),
        });
        let tls_dir = dir.path().join("tls");
        let config = ClientApiConfig::builder()
            .listen("127.0.0.1:0")
            .tls_dir(tls_dir.clone())
            .build();
        let runtime = MockRunbookRuntime::new();
        runtime.seed("task_1");
        let sock = dir.path().join("engine.grpc.sock");
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(sock.clone())
                .config(config)
                .fixture(true)
                .auth(store.clone())
                .flags(flags.clone())
                .classify(Arc::new(move |_| peer_class))
                .status(status_rx)
                .board(MockBoardRuntime::new())
                .runbook(runtime.clone())
                .maybe_step_action_executor(executor)
                .build(),
        )
        .await
        .unwrap();

        let local_channel = Endpoint::try_from("http://127.0.0.1:50051")
            .unwrap()
            .connect_with_connector(tower::service_fn(move |_| {
                let path = sock.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(path).await?;
                    Ok::<_, std::io::Error>(TokioIo::new(stream))
                }
            }))
            .await
            .unwrap();

        let invite = store.create_invite("Phone", 1_000).unwrap();
        let RedeemInviteResult::Redeemed { bearer_token, .. } = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret)
                    .device_name("Phone")
                    .platform("ios")
                    .client_version("1.0.0 (42)")
                    .build(),
                1_001,
            )
            .unwrap()
        else {
            panic!("expected redeemed invite");
        };
        let ca_pem = std::fs::read(tls_dir.join("ca.pem")).unwrap();
        let addr = server.remote_address.unwrap();
        let tls = ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca_pem));
        let remote_channel = Endpoint::from_shared(format!("https://{addr}"))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .connect()
            .await
            .unwrap();

        Self {
            _dir: dir,
            flags,
            runtime,
            server,
            local_channel,
            remote_channel,
            bearer: bearer_token.as_str().to_owned(),
        }
    }

    fn req<T>(&self, msg: T, remote: bool) -> Request<T> {
        let mut req = Request::new(msg);
        req.metadata_mut()
            .insert(WIRE_EPOCH_METADATA, WIRE_EPOCH.to_string().parse().unwrap());
        if remote {
            req.metadata_mut()
                .insert("authorization", format!("Bearer {}", self.bearer).parse().unwrap());
        }
        req
    }

    async fn capabilities(&self) -> Vec<String> {
        let mut session = SessionServiceClient::new(self.local_channel.clone());
        let resp = session
            .handshake(Request::new(HandshakeRequest {
                min_wire_epoch: 1,
                max_wire_epoch: 1,
                client_platform: "macos".into(),
                client_version: "1.0.0".into(),
                client_capabilities: vec![],
            }))
            .await
            .unwrap()
            .into_inner();
        let Some(handshake_response::Outcome::Accepted(accepted)) = resp.outcome else {
            panic!("expected accepted handshake");
        };
        accepted.server_capabilities
    }
}

fn sample_signing_facts() -> LocalSigningFacts {
    LocalSigningFacts {
        cert_subject_cn: "Apple Distribution: Spinyfin".into(),
        cert_team_id: "6ZYE3S7J62".into(),
        cert_sha1_hex: "0123456789abcdef".into(),
        cert_not_after_ms: 1_900_000_000_000,
        profile_name: "Boss iOS App Store".into(),
        profile_uuid: "uuid-1".into(),
        profile_team_id: "6ZYE3S7J62".into(),
        profile_app_id: "6ZYE3S7J62.dev.spinyfin.bossios".into(),
        profile_get_task_allow: false,
        profile_device_count: 0,
        profile_cert_sha1s: vec!["0123456789abcdef".into()],
        profile_expires_at_ms: 1_900_000_000_000,
    }
}

#[tokio::test]
async fn watch_runbook_streams_commands_placeholders_hosts_deltas_and_cursor_resume() {
    let fixture = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut client = RunbookServiceClient::new(fixture.local_channel.clone());

    let mut stream = client
        .watch_runbook(fixture.req(
            WatchRunbookRequest {
                work_item_id: "task_1".into(),
                resume_cursor: None,
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();

    let first = stream.next().await.unwrap().unwrap();
    let cursor1 = first.cursor.clone().unwrap();
    let Some(runbook_frame::Body::Snapshot(snapshot)) = first.body else {
        panic!("expected snapshot frame");
    };
    assert_eq!(snapshot.title, "Sample Setup Runbook");
    assert_eq!(snapshot.steps.len(), 3);
    assert_eq!(snapshot.steps[0].hosts, vec!["horza"]);
    assert_eq!(snapshot.steps[0].placeholders, vec!["host"]);
    assert_eq!(snapshot.steps[0].commands.len(), 1);
    assert_eq!(snapshot.steps[0].commands[0].language, "sh");
    assert_eq!(snapshot.steps[0].commands[0].placeholders, vec!["host"]);
    assert_eq!(snapshot.summary.as_ref().unwrap().total_steps, 3);

    let caught_up = stream.next().await.unwrap().unwrap();
    assert!(matches!(caught_up.body, Some(runbook_frame::Body::CaughtUp(_))));

    // Mutate state and observe live delta.
    fixture
        .runtime
        .set_step_state("task_1", "host-setup", StepState::UnverifiableDone);
    let delta_frame = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let cursor2 = delta_frame.cursor.clone().unwrap();
    assert_eq!(cursor2.epoch_id, cursor1.epoch_id);
    assert!(cursor2.seq > cursor1.seq);
    let Some(runbook_frame::Body::Delta(delta)) = delta_frame.body else {
        panic!("expected delta frame");
    };
    assert_eq!(delta.base_seq, cursor1.seq);
    assert_eq!(delta.upserted_steps.len(), 1);
    assert_eq!(delta.upserted_steps[0].state, RunbookStepState::UnverifiableDone as i32);
    drop(stream);

    // Resume from cursor1 -> replays delta then caught_up.
    let mut resumed = client
        .watch_runbook(fixture.req(
            WatchRunbookRequest {
                work_item_id: "task_1".into(),
                resume_cursor: Some(cursor1),
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    let replayed = resumed.next().await.unwrap().unwrap();
    assert!(matches!(replayed.body, Some(runbook_frame::Body::Delta(_))));
    let replayed_cu = resumed.next().await.unwrap().unwrap();
    assert!(matches!(replayed_cu.body, Some(runbook_frame::Body::CaughtUp(_))));

    // Resume from cursor2 -> caught_up only.
    let mut up_to_date = client
        .watch_runbook(fixture.req(
            WatchRunbookRequest {
                work_item_id: "task_1".into(),
                resume_cursor: Some(cursor2),
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    let only_cu = up_to_date.next().await.unwrap().unwrap();
    assert!(matches!(only_cu.body, Some(runbook_frame::Body::CaughtUp(_))));

    // Definition SHA change triggers epoch reset snapshot.
    fixture.runtime.bump_definition("task_1", "def-v2");
    let reset = tokio::time::timeout(Duration::from_secs(5), up_to_date.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Some(runbook_frame::Body::Snapshot(reset_snap)) = reset.body else {
        panic!("expected reset snapshot");
    };
    assert_eq!(reset_snap.definition_sha256, "def-v2");
    assert_eq!(reset_snap.reset_reason, ResetReason::EpochChanged as i32);

    fixture.server.shutdown().await;
}

#[tokio::test]
async fn policy_enforces_operator_only_signing_and_worker_refusal() {
    let fixture = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut local = RunbookServiceClient::new(fixture.local_channel.clone());
    let mut remote = RunbookServiceClient::new(fixture.remote_channel.clone());

    // Paired device is refused RecordLocalSigningCheck.
    let err = remote
        .record_local_signing_check(fixture.req(
            RecordLocalSigningCheckRequest {
                work_item_id: "task_1".into(),
                step_id: "signing-files".into(),
                facts: Some(sample_signing_facts()),
            },
            true,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    // Local operator succeeds on RecordLocalSigningCheck.
    let resp = local
        .record_local_signing_check(fixture.req(
            RecordLocalSigningCheckRequest {
                work_item_id: "task_1".into(),
                step_id: "signing-files".into(),
                facts: Some(sample_signing_facts()),
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.state, RunbookStepState::Checked as i32);

    // Paired device can call RunCheck with all three reasons and MarkUnverifiableStepDone (true/false).
    for reason in [
        RunbookCheckReason::Explicit,
        RunbookCheckReason::Refocus,
        RunbookCheckReason::TerminalCommandFinished,
    ] {
        remote
            .run_check(fixture.req(
                RunCheckRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                    reason: reason as i32,
                },
                true,
            ))
            .await
            .unwrap();
        assert_eq!(
            fixture.runtime.state.lock().unwrap()["task_1"].last_check_reason,
            Some(reason)
        );
    }

    let marked = remote
        .mark_unverifiable_step_done(fixture.req(
            MarkUnverifiableStepDoneRequest {
                work_item_id: "task_1".into(),
                step_id: "host-setup".into(),
                done: true,
            },
            true,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(marked.state, RunbookStepState::UnverifiableDone as i32);

    let undone = remote
        .mark_unverifiable_step_done(fixture.req(
            MarkUnverifiableStepDoneRequest {
                work_item_id: "task_1".into(),
                step_id: "host-setup".into(),
                done: false,
            },
            true,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(undone.state, RunbookStepState::Ready as i32);

    // Default UnconfiguredStepActionExecutor omits runbook-step-agent/1 and returns FAILED_PRECONDITION.
    let caps = fixture.capabilities().await;
    assert!(caps.contains(&RUNBOOKS_CAPABILITY.to_owned()));
    assert!(!caps.contains(&RUNBOOK_STEP_AGENT_CAPABILITY.to_owned()));
    assert_eq!(
        remote
            .start_step_agent(fixture.req(
                StartStepAgentRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                },
                true,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert_eq!(
        remote
            .approve_step_action(fixture.req(
                ApproveStepActionRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                    proposal_sha256: "abc".into(),
                },
                true,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert_eq!(
        remote
            .cancel_step_action(fixture.req(
                CancelStepActionRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                },
                true,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    // Disable RUNBOOK_SURFACE -> RPC fails with disabled-flag trailer and BoardService strips summary.
    fixture.flags.set(RUNBOOK_SURFACE.name, false).unwrap();
    let disabled_err = local
        .run_check(fixture.req(
            RunCheckRequest {
                work_item_id: "task_1".into(),
                step_id: "enable-and-build".into(),
                reason: RunbookCheckReason::Explicit as i32,
            },
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(disabled_err.code(), Code::FailedPrecondition);
    assert_eq!(
        disabled_err
            .metadata()
            .get(DISABLED_FLAG_TRAILER)
            .and_then(|v| v.to_str().ok()),
        Some(RUNBOOK_SURFACE.name)
    );
    let mut board = BoardServiceClient::new(fixture.local_channel.clone());
    let item = board
        .get_work_item(fixture.req(
            GetWorkItemRequest {
                work_item_id: "task_1".into(),
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(item.runbook.is_none());
    assert!(item.card.unwrap().runbook.is_none());

    fixture.server.shutdown().await;

    // Workers are always refused every RunbookService method.
    let worker_fixture = Fixture::start(LocalPeerClass::Worker, None).await;
    let mut worker = RunbookServiceClient::new(worker_fixture.local_channel.clone());
    assert_eq!(
        worker
            .watch_runbook(worker_fixture.req(
                WatchRunbookRequest {
                    work_item_id: "task_1".into(),
                    resume_cursor: None,
                },
                false,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        worker
            .run_check(worker_fixture.req(
                RunCheckRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                    reason: RunbookCheckReason::Explicit as i32,
                },
                false,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    worker_fixture.server.shutdown().await;
}

#[tokio::test]
async fn step_action_executor_advertises_capability_and_enforces_start_states() {
    let executor = MockStepActionExecutor::new();
    let fixture = Fixture::start(LocalPeerClass::Operator, Some(executor.clone())).await;
    let caps = fixture.capabilities().await;
    assert!(caps.contains(&RUNBOOKS_CAPABILITY.to_owned()));
    assert!(caps.contains(&RUNBOOK_STEP_AGENT_CAPABILITY.to_owned()));

    let mut client = RunbookServiceClient::new(fixture.local_channel.clone());
    // Blocked is illegal.
    assert_eq!(
        client
            .start_step_agent(fixture.req(
                StartStepAgentRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                },
                false,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    // Ready, Failed, and Regressed are all legal.
    for state in [StepState::Ready, StepState::Failed, StepState::Regressed] {
        fixture.runtime.set_step_state("task_1", "enable-and-build", state);
        let resp = client
            .start_step_agent(fixture.req(
                StartStepAgentRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                },
                false,
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.state, RunbookStepState::AwaitingApproval as i32);
    }
    assert_eq!(executor.started.lock().unwrap().len(), 3);

    // Checked is illegal.
    fixture
        .runtime
        .set_step_state("task_1", "enable-and-build", StepState::Checked);
    assert_eq!(
        client
            .start_step_agent(fixture.req(
                StartStepAgentRequest {
                    work_item_id: "task_1".into(),
                    step_id: "enable-and-build".into(),
                },
                false,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );

    fixture.server.shutdown().await;
}

#[tokio::test]
async fn watch_runbook_closes_with_flag_trailer_when_disabled_mid_stream() {
    let fixture = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut client = RunbookServiceClient::new(fixture.local_channel.clone());
    let mut stream = client
        .watch_runbook(fixture.req(
            WatchRunbookRequest {
                work_item_id: "task_1".into(),
                resume_cursor: None,
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    let _snapshot = stream.next().await.unwrap().unwrap();
    let _caught_up = stream.next().await.unwrap().unwrap();

    fixture.flags.set(RUNBOOK_SURFACE.name, false).unwrap();
    let err = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.metadata().get(DISABLED_FLAG_TRAILER).and_then(|v| v.to_str().ok()),
        Some(RUNBOOK_SURFACE.name)
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn handlers_reject_invalid_input_and_unknown_step_ids() {
    let fixture = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut client = RunbookServiceClient::new(fixture.local_channel.clone());

    let watch_err = client
        .watch_runbook(fixture.req(
            WatchRunbookRequest {
                work_item_id: String::new(),
                resume_cursor: None,
            },
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(watch_err.code(), Code::InvalidArgument);

    let reason_err = client
        .run_check(fixture.req(
            RunCheckRequest {
                work_item_id: "task_1".into(),
                step_id: "enable-and-build".into(),
                reason: RunbookCheckReason::Unspecified as i32,
            },
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(reason_err.code(), Code::InvalidArgument);

    let empty_id_err = client
        .mark_unverifiable_step_done(fixture.req(
            MarkUnverifiableStepDoneRequest {
                work_item_id: String::new(),
                step_id: "host-setup".into(),
                done: true,
            },
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(empty_id_err.code(), Code::InvalidArgument);

    let unknown_step = client
        .start_step_agent(fixture.req(
            StartStepAgentRequest {
                work_item_id: "task_1".into(),
                step_id: "no-such-step".into(),
            },
            false,
        ))
        .await
        .unwrap_err();
    assert_eq!(unknown_step.code(), Code::NotFound);

    fixture.server.shutdown().await;
}
