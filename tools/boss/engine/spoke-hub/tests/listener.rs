use std::net::SocketAddr;
use std::sync::Arc;

use boss_host_enrollment::{HostCredentials, pem_encode};
use boss_protocol_spoke::v1::enrollment_client::EnrollmentClient;
use boss_protocol_spoke::v1::spoke_hub_client::SpokeHubClient;
use boss_protocol_spoke::v1::{self, CommandResult, EnrollRequest, ResultCode, record, spoke_frame};
use boss_spoke_hub::HubStream;
use boss_spoke_hub::projection::{
    Applied, Decision, EventObservation, ObservationApplier, Origin, PROPOSAL_DECISION, PaneObservation,
    ProjectorConfig, Proposed,
};
use boss_spoke_stream::CommandOutcome;
use boss_spoke_stream::store::CommandAdmission;
use boss_work_db::WorkDb;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint, Identity};

use crate::support::*;

struct Spoke {
    key: KeyPair,
}

impl Spoke {
    fn new() -> Self {
        Self {
            key: KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("key"),
        }
    }

    fn csr(&self) -> Vec<u8> {
        CertificateParams::default()
            .serialize_request(&self.key)
            .expect("csr")
            .der()
            .to_vec()
    }
}

struct Running {
    addr: SocketAddr,
    pki: ServerPki,
    task: tokio::task::JoinHandle<()>,
    stream: HubStream,
}

impl Running {
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn start(db: WorkDb, credentials: Arc<HostCredentials>) -> Running {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let pki = ServerPki::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let identity = pki.identity();
    let stream = hub_stream(db, credentials);
    let serving = stream.clone();
    let task = tokio::spawn(async move {
        let _ = serving.serve(listener, identity).await;
    });
    Running {
        addr,
        pki,
        task,
        stream,
    }
}

async fn dial(hub: &Running, identity: Option<Identity>) -> Result<Channel, tonic::transport::Error> {
    let mut tls = ClientTlsConfig::new()
        .ca_certificate(hub.pki.trusted())
        .domain_name("localhost");
    if let Some(identity) = identity {
        tls = tls.identity(identity);
    }
    Endpoint::from_shared(format!("https://127.0.0.1:{}", hub.addr.port()))?
        .tls_config(tls)?
        .connect()
        .await
}

fn identity_of(spoke: &Spoke, cert: &v1::Certificate) -> Identity {
    Identity::from_pem(pem_encode("CERTIFICATE", &cert.leaf_der), spoke.key.serialize_pem())
}

struct Peer {
    tx: mpsc::Sender<v1::SpokeFrame>,
    rx: Streaming<v1::HubFrame>,
}

impl Peer {
    async fn next(&mut self) -> Option<v1::hub_frame::Body> {
        loop {
            let message = tokio::time::timeout(STEP, self.rx.message())
                .await
                .expect("bounded stream read");
            let Ok(Some(message)) = message else {
                return None;
            };
            if let Some(v1::hub_frame::Body::Pulse(pulse)) = message.body {
                let _ = self
                    .tx
                    .send(v1::SpokeFrame {
                        body: Some(spoke_frame::Body::PulseReply(pulse)),
                    })
                    .await;
            } else {
                return message.body;
            }
        }
    }

    async fn closed(&mut self) -> Option<tonic::Status> {
        loop {
            let message = tokio::time::timeout(STEP, self.rx.message())
                .await
                .expect("bounded stream read");
            match message {
                Ok(Some(frame)) => {
                    if let Some(v1::hub_frame::Body::Pulse(pulse)) = frame.body {
                        let _ = self
                            .tx
                            .send(v1::SpokeFrame {
                                body: Some(spoke_frame::Body::PulseReply(pulse)),
                            })
                            .await;
                    }
                }
                Ok(None) => return None,
                Err(status) => return Some(status),
            }
        }
    }
}

async fn connect(channel: Channel, hello: v1::Hello) -> Result<Peer, Box<Status>> {
    let (tx, rx) = mpsc::channel(8);
    tx.send(v1::SpokeFrame {
        body: Some(spoke_frame::Body::Hello(hello)),
    })
    .await
    .unwrap();
    let rx = tokio::time::timeout(STEP, SpokeHubClient::new(channel).connect(ReceiverStream::new(rx)))
        .await
        .unwrap()?
        .into_inner();
    Ok(Peer { tx, rx })
}

async fn enroll_edge(hub: &Running, credentials: &HostCredentials) -> (Spoke, v1::Certificate) {
    credentials.authorize_host("edge-1", "test").expect("authorize");
    let grant = credentials.issue_enrollment_token("edge-1", "job-1").expect("token");
    let spoke = Spoke::new();
    let mut anonymous = EnrollmentClient::new(dial(hub, None).await.expect("dial"));
    let cert = anonymous
        .enroll(EnrollRequest {
            host_id: "edge-1".into(),
            job_id: "job-1".into(),
            request_id: "req-1".into(),
            token: grant.token.as_bytes().to_vec(),
            csr_der: spoke.csr(),
        })
        .await
        .expect("enroll")
        .into_inner();
    (spoke, cert)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spoke_enrolls_then_connects_and_commits_a_record() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    let hub = start(db.clone(), fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;
    assert_eq!(cert.host_id, "edge-1");

    let unauthenticated = connect(dial(&hub, None).await.expect("anonymous"), hello("edge-1")).await;
    assert_eq!(
        match unauthenticated {
            Err(status) => status.code(),
            Ok(_) => panic!("anonymous connect must fail"),
        },
        Code::Unauthenticated
    );

    let channel = dial(&hub, Some(identity_of(&spoke, &cert)))
        .await
        .expect("authenticated dial");
    let mut peer = connect(channel, hello("edge-1")).await.expect("connect");
    let welcome = match peer.next().await {
        Some(v1::hub_frame::Body::Welcome(welcome)) => welcome,
        other => panic!("expected welcome, got {other:?}"),
    };
    assert_eq!(welcome.hub_id, "hub");
    assert_eq!(welcome.connection_generation, 1);
    assert_eq!(welcome.received_records.unwrap().through, 0);

    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(capacity(1))),
        })
        .await
        .unwrap();
    match peer.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, 1),
        other => panic!("expected receipt, got {other:?}"),
    }
    assert_eq!(db.spoke_journal("edge-1").unwrap().unwrap().received, 1);

    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_replays_receipt_and_fences_the_old_generation() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    let hub = start(db, fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;
    let identity = identity_of(&spoke, &cert);

    let mut first = connect(dial(&hub, Some(identity.clone())).await.expect("dial"), hello("edge-1"))
        .await
        .expect("connect");
    first.next().await;
    first
        .tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(capacity(1))),
        })
        .await
        .unwrap();
    match first.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, 1),
        other => panic!("expected receipt, got {other:?}"),
    }

    let mut reconnect = hello("edge-1");
    reconnect.last_record = 1;
    let mut second = connect(dial(&hub, Some(identity)).await.expect("dial"), reconnect)
        .await
        .expect("reconnect");
    let welcome = match second.next().await {
        Some(v1::hub_frame::Body::Welcome(welcome)) => welcome,
        other => panic!("expected welcome, got {other:?}"),
    };
    assert!(welcome.connection_generation > 1);
    assert_eq!(welcome.received_records.unwrap().through, 1);

    first
        .tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(capacity(2))),
        })
        .await
        .ok();
    assert_eq!(
        first.closed().await.expect("fenced stream ends with an error").code(),
        Code::Aborted
    );

    second
        .tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(capacity(1))),
        })
        .await
        .unwrap();
    match second.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, 1),
        other => panic!("expected duplicate receipt, got {other:?}"),
    }

    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_contact_with_a_populated_journal_replays_from_the_start() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    let hub = start(db.clone(), fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;

    // The spoke produced records before it ever reached this hub.
    let mut populated = hello("edge-1");
    populated.last_record = 3;
    populated.first_retained = 1;
    let mut peer = connect(
        dial(&hub, Some(identity_of(&spoke, &cert))).await.expect("dial"),
        populated,
    )
    .await
    .expect("connect");
    let welcome = match peer.next().await {
        Some(v1::hub_frame::Body::Welcome(welcome)) => welcome,
        other => panic!("expected welcome, got {other:?}"),
    };
    assert_eq!(welcome.received_records.unwrap().through, 0);
    for sequence in 1..=3 {
        peer.tx
            .send(v1::SpokeFrame {
                body: Some(spoke_frame::Body::Record(capacity(sequence))),
            })
            .await
            .unwrap();
        match peer.next().await {
            Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, sequence),
            other => panic!("expected receipt, got {other:?}"),
        }
    }
    assert_eq!(db.spoke_journal("edge-1").unwrap().unwrap().received, 3);

    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_at_a_pruned_sequence_does_not_resolve_the_waiter_or_fabricate_a_receipt() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-1");
    let owned = db.reserve_spoke_assignment("exec_1", "edge-1").unwrap();
    let run = proto_run(&run_key(&owned));
    let hub = start(db.clone(), fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;
    let mut peer = connect(
        dial(&hub, Some(identity_of(&spoke, &cert))).await.expect("dial"),
        hello("edge-1"),
    )
    .await
    .expect("connect");
    match peer.next().await {
        Some(v1::hub_frame::Body::Welcome(_)) => {}
        other => panic!("expected welcome, got {other:?}"),
    }

    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(capacity(1))),
        })
        .await
        .unwrap();
    match peer.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, 1),
        other => panic!("expected receipt, got {other:?}"),
    }
    assert_eq!(db.prune_spoke_ingress("edge-1", 1).unwrap(), 1);
    assert!(db.spoke_ingress_frame("edge-1", 1).unwrap().is_none());

    let manager = hub.stream.manager().clone();
    let waiting = tokio::spawn({
        let command = stop_command("c1", run.clone());
        async move { manager.command("edge-1", CommandAdmission::Start, command, STEP).await }
    });
    match peer.next().await {
        Some(v1::hub_frame::Body::Command(command)) => assert_eq!(command.command_id, "c1"),
        other => panic!("expected command, got {other:?}"),
    }

    let result = CommandResult {
        command_id: "c1".into(),
        code: ResultCode::Ok.into(),
        ..Default::default()
    };
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(v1::Record {
                sequence: 1,
                observed: Some(stamp()),
                run: Some(run),
                body: Some(record::Body::Result(result)),
            })),
        })
        .await
        .unwrap();
    match peer.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(_)) => {
            panic!("pruned fabricated result must not mint a receipt")
        }
        Some(other) => panic!("unexpected hub frame after pruned result, got {other:?}"),
        None => {}
    }
    let outcome = waiting.await.expect("command task");
    assert_eq!(
        outcome,
        Err(CommandOutcome::OutcomeUncertain),
        "waiter must not resolve with success"
    );
    assert!(db.host_command_result("edge-1", "c1").unwrap().is_none());
    assert_eq!(db.spoke_journal("edge-1").unwrap().unwrap().received, 1);

    hub.stop().await;
}

/// Accepts every proposal and counts how many it was asked to apply.
#[derive(Default)]
struct Accepting(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl ObservationApplier for Accepting {
    async fn event(&self, _: &EventObservation) -> Applied {
        Applied::Done
    }

    async fn proposal(&self, _: &Origin, _: boss_protocol::ProposalKind, _: &serde_json::Value, _: &str) -> Proposed {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Proposed::Decided(Decision {
            accepted: true,
            reason: String::new(),
            result: serde_json::json!({"state": "applied"}),
        })
    }

    async fn pane(&self, _: &PaneObservation) -> Applied {
        Applied::Done
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_proposal_gets_its_decision_over_the_live_stream_and_is_settled_once() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-1");
    let owned = db.reserve_spoke_assignment("exec_1", "edge-1").unwrap();
    let run = proto_run(&run_key(&owned));
    let hub = start(db.clone(), fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;
    let mut peer = connect(
        dial(&hub, Some(identity_of(&spoke, &cert))).await.expect("dial"),
        hello("edge-1"),
    )
    .await
    .expect("connect");
    let welcome = match peer.next().await {
        Some(v1::hub_frame::Body::Welcome(welcome)) => welcome,
        other => panic!("expected welcome, got {other:?}"),
    };

    let applier = Arc::new(Accepting::default());
    let config = ProjectorConfig::builder()
        .sweep_interval(std::time::Duration::from_millis(50))
        .delivery_interval(std::time::Duration::from_millis(100))
        .build();
    let projecting = tokio::spawn(hub.stream.projector(db.clone(), applier.clone(), config).run());

    // The worker's `done`, queued on the spoke while the hub may have been away.
    let proposal = v1::Record {
        sequence: 1,
        observed: Some(stamp()),
        run: Some(run.clone()),
        body: Some(record::Body::Proposal(v1::Proposal {
            proposal_id: "key-1".into(),
            kind: v1::ProposalKind::RunDone.into(),
            payload_contract: "proposal-json/1".into(),
            canonical_json: serde_json::to_vec(&serde_json::json!({
                "kind": boss_protocol::ProposalKind::RunDone,
                "payload": {"outcome": "delivered", "summary": "queued"},
                "idempotency_key": "key-1",
            }))
            .unwrap(),
            ..Default::default()
        })),
    };
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(proposal)),
        })
        .await
        .unwrap();
    match peer.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, 1),
        other => panic!("expected receipt, got {other:?}"),
    }

    // The hub applies it and answers over the same stream, as a command.
    let command = match peer.next().await {
        Some(v1::hub_frame::Body::Command(command)) => command,
        other => panic!("expected the decision command, got {other:?}"),
    };
    assert_eq!(command.run.as_ref(), Some(&run));
    let Some(v1::command::Body::ProposalDecision(decision)) = &command.body else {
        panic!("expected a proposal decision, got {:?}", command.body)
    };
    assert_eq!(
        (decision.proposal_id.as_str(), decision.code),
        ("key-1", ResultCode::Ok as i32)
    );
    assert_eq!(
        db.spoke_effect("edge-1", PROPOSAL_DECISION, &format!("{}:key-1", run.run_id))
            .unwrap()
            .unwrap()
            .state,
        boss_work_db::SpokeEffectState::Pending,
        "owed until the spoke answers"
    );

    // The spoke acknowledges the command and reports it applied.
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::CommandReceipt(v1::Cursor {
                journal_id: welcome.command_journal_id.clone(),
                through: command.sequence,
            })),
        })
        .await
        .unwrap();
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(v1::Record {
                sequence: 2,
                observed: Some(stamp()),
                run: Some(run.clone()),
                body: Some(record::Body::Result(CommandResult {
                    command_id: command.command_id.clone(),
                    code: ResultCode::Ok.into(),
                    ..Default::default()
                })),
            })),
        })
        .await
        .unwrap();
    match peer.next().await {
        Some(v1::hub_frame::Body::RecordReceipt(cursor)) => assert_eq!(cursor.through, 2),
        other => panic!("expected the result's receipt, got {other:?}"),
    }
    for _ in 0..200 {
        let effect = db
            .spoke_effect("edge-1", PROPOSAL_DECISION, &format!("{}:key-1", run.run_id))
            .unwrap()
            .unwrap();
        if effect.state == boss_work_db::SpokeEffectState::Done {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let effect = db
        .spoke_effect("edge-1", PROPOSAL_DECISION, &format!("{}:key-1", run.run_id))
        .unwrap()
        .unwrap();
    assert_eq!(effect.state, boss_work_db::SpokeEffectState::Done);
    // Nothing is sent or applied a second time, even after several sweeps.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(applier.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    match tokio::time::timeout(std::time::Duration::from_millis(300), peer.next()).await {
        Err(_) | Ok(None) => {}
        Ok(Some(other)) => panic!("a settled decision was sent again: {other:?}"),
    }
    projecting.abort();
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn network_probe_submission_classifies_unavailable_unsupported_and_invalid_results() {
    use boss_spoke_hub::NetworkProbeOutcome;
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-1");
    let hub = start(db, fx.credentials.clone()).await;
    let endpoint = || vec!["host://localhost".to_owned()];
    assert_eq!(
        hub.stream.network_probe("absent", endpoint()).await,
        NetworkProbeOutcome::Unavailable
    );
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;
    let mut greeting = hello("edge-1");
    greeting.features.retain(|f| f.name != "network-probe");
    let mut peer = connect(dial(&hub, Some(identity_of(&spoke, &cert))).await.unwrap(), greeting)
        .await
        .unwrap();
    assert!(matches!(peer.next().await, Some(v1::hub_frame::Body::Welcome(_))));
    assert!(matches!(
        hub.stream.network_probe("edge-1", endpoint()).await,
        NetworkProbeOutcome::Invalid(_)
    ));
    drop(peer);
    let mut greeting = hello("edge-1");
    greeting.features.retain(|f| f.name != "network-probe");
    greeting.features.push(v1::Feature {
        name: "network-probe".into(),
        revision: 1,
    });
    let mut peer = connect(dial(&hub, Some(identity_of(&spoke, &cert))).await.unwrap(), greeting)
        .await
        .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome)) = peer.next().await else {
        panic!("missing welcome")
    };
    let command_journal_id = welcome.command_journal_id;
    let cases = [
        (ResultCode::Rejected, None),
        (
            ResultCode::Ok,
            Some(v1::command_result::Value::Workspace(Default::default())),
        ),
        (
            ResultCode::Ok,
            Some(v1::command_result::Value::NetworkProbe(v1::NetworkProbeResult {
                evidence_json: vec!["not JSON".into()],
            })),
        ),
        (ResultCode::Ok, None),
    ];
    for (index, (code, value)) in cases.into_iter().enumerate() {
        let stream = hub.stream.clone();
        let waiting =
            tokio::spawn(async move { stream.network_probe("edge-1", vec!["host://localhost".into()]).await });
        let Some(v1::hub_frame::Body::Command(command)) = peer.next().await else {
            panic!("missing probe command")
        };
        assert!(command.run.is_none());
        peer.tx
            .send(v1::SpokeFrame {
                body: Some(spoke_frame::Body::CommandReceipt(v1::Cursor {
                    journal_id: command_journal_id.clone(),
                    through: command.sequence,
                })),
            })
            .await
            .unwrap();
        peer.tx
            .send(v1::SpokeFrame {
                body: Some(spoke_frame::Body::Record(v1::Record {
                    sequence: index as u64 + 1,
                    observed: Some(stamp()),
                    body: Some(record::Body::Result(CommandResult {
                        command_id: command.command_id,
                        code: code.into(),
                        value,
                        reason: "fixture result".into(),
                    })),
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
        assert!(matches!(peer.next().await, Some(v1::hub_frame::Body::RecordReceipt(_))));
        assert!(matches!(waiting.await.unwrap(), NetworkProbeOutcome::Invalid(_)));
    }
    let stream = hub.stream.clone();
    let waiting = tokio::spawn(async move { stream.network_probe("edge-1", vec!["host://localhost".into()]).await });
    assert!(matches!(peer.next().await, Some(v1::hub_frame::Body::Command(_))));
    drop(peer); // Disconnect before returning any result.
    assert_eq!(
        tokio::time::timeout(STEP, waiting).await.unwrap().unwrap(),
        NetworkProbeOutcome::Unavailable
    );
    hub.stop().await;
}

async fn enroll_host(hub: &Running, credentials: &HostCredentials, host_id: &str) -> (Spoke, v1::Certificate) {
    credentials.authorize_host(host_id, "test").expect("authorize");
    let grant = credentials
        .issue_enrollment_token(host_id, &format!("job-{host_id}"))
        .expect("token");
    let spoke = Spoke::new();
    let mut anonymous = EnrollmentClient::new(dial(hub, None).await.expect("dial"));
    let cert = anonymous
        .enroll(EnrollRequest {
            host_id: host_id.into(),
            job_id: format!("job-{host_id}"),
            request_id: format!("req-{host_id}"),
            token: grant.token.as_bytes().to_vec(),
            csr_der: spoke.csr(),
        })
        .await
        .expect("enroll")
        .into_inner();
    (spoke, cert)
}

async fn ack_command_ok(peer: &mut Peer, command_journal_id: &str, command: &v1::Command, record_seq: u64) {
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::CommandReceipt(v1::Cursor {
                journal_id: command_journal_id.to_owned(),
                through: command.sequence,
            })),
        })
        .await
        .unwrap();
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(v1::Record {
                sequence: record_seq,
                observed: Some(stamp()),
                body: Some(record::Body::Result(CommandResult {
                    command_id: command.command_id.clone(),
                    code: ResultCode::Ok.into(),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    assert!(matches!(peer.next().await, Some(v1::hub_frame::Body::RecordReceipt(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn push_feature_flags_reaches_negotiated_spokes_and_skips_legacy_ones() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-new");
    spoke_ready(&db, "edge-old");
    let hub = start(db.clone(), fx.credentials.clone()).await;

    let (spoke_new, cert_new) = enroll_host(&hub, &fx.credentials, "edge-new").await;
    let (spoke_old, cert_old) = enroll_host(&hub, &fx.credentials, "edge-old").await;

    let mut greeting_new = hello("edge-new");
    greeting_new.features.retain(|f| f.name != "feature-flags");
    greeting_new.features.push(v1::Feature {
        name: "feature-flags".into(),
        revision: 1,
    });
    let mut peer_new = connect(
        dial(&hub, Some(identity_of(&spoke_new, &cert_new))).await.unwrap(),
        greeting_new,
    )
    .await
    .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome_new)) = peer_new.next().await else {
        panic!("missing welcome for edge-new");
    };

    let mut greeting_old = hello("edge-old");
    greeting_old.features.retain(|f| f.name != "feature-flags");
    let mut peer_old = connect(
        dial(&hub, Some(identity_of(&spoke_old, &cert_old))).await.unwrap(),
        greeting_old,
    )
    .await
    .unwrap();
    assert!(matches!(peer_old.next().await, Some(v1::hub_frame::Body::Welcome(_))));

    let mut connected = hub.stream.manager().connected_host_ids().await;
    connected.sort();
    assert_eq!(connected, vec!["edge-new".to_owned(), "edge-old".to_owned()]);

    let stream = hub.stream.clone();
    let push = tokio::spawn(async move {
        stream
            .push_feature_flags(|| Some((3, b"shell_noexec_and_literal_for = false\n".to_vec())))
            .await;
    });

    let Some(v1::hub_frame::Body::Command(command)) = peer_new.next().await else {
        panic!("edge-new must receive FeatureFlags command");
    };
    assert!(command.run.is_none());
    let Some(v1::command::Body::FeatureFlags(flags)) = &command.body else {
        panic!("expected FeatureFlags command, got {:?}", command.body);
    };
    assert_eq!(flags.generation, 3);
    assert_eq!(flags.toml, b"shell_noexec_and_literal_for = false\n");
    ack_command_ok(&mut peer_new, &welcome_new.command_journal_id, &command, 1).await;

    tokio::time::timeout(STEP, push).await.unwrap().unwrap();
    assert!(
        db.host_command_after("edge-old", 0).unwrap().is_none(),
        "nothing may be appended to the outbox for a spoke without feature-flags/1"
    );
    match tokio::time::timeout(std::time::Duration::from_millis(200), peer_old.next()).await {
        Err(_) | Ok(None) => {}
        Ok(Some(v1::hub_frame::Body::Pulse(_))) => {}
        Ok(Some(other)) => panic!("legacy spoke must not receive FeatureFlags, got {other:?}"),
    }
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_feature_flags_on_connect_refreshes_spoke_after_disconnect() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-1");
    let hub = start(db, fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;

    let state = std::sync::Arc::new(std::sync::Mutex::new((1u64, Vec::<u8>::new())));
    let sync_state = std::sync::Arc::clone(&state);
    let sync_stream = hub.stream.clone();
    let sync_task = tokio::spawn(async move {
        sync_stream
            .sync_feature_flags_on_connect(move || Some(sync_state.lock().unwrap().clone()))
            .await;
    });
    tokio::task::yield_now().await;

    // First session receives generation 1.
    let mut greeting = hello("edge-1");
    greeting.features.retain(|f| f.name != "feature-flags");
    greeting.features.push(v1::Feature {
        name: "feature-flags".into(),
        revision: 1,
    });
    let mut peer = connect(
        dial(&hub, Some(identity_of(&spoke, &cert))).await.unwrap(),
        greeting.clone(),
    )
    .await
    .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome)) = peer.next().await else {
        panic!("missing welcome");
    };
    let Some(v1::hub_frame::Body::Command(first)) = peer.next().await else {
        panic!("expected initial FeatureFlags push on connect");
    };
    let Some(v1::command::Body::FeatureFlags(flags)) = &first.body else {
        panic!("expected FeatureFlags, got {:?}", first.body);
    };
    assert_eq!(flags.generation, 1);
    assert!(flags.toml.is_empty());
    ack_command_ok(&mut peer, &welcome.command_journal_id, &first, 1).await;

    // Disconnect, toggle while disconnected, then reconnect.
    drop(peer);
    *state.lock().unwrap() = (2, b"shell_noexec_and_literal_for = false\n".to_vec());

    let mut reconnect_greeting = greeting;
    reconnect_greeting.last_record = 1;
    reconnect_greeting.received_commands = Some(v1::Cursor {
        journal_id: welcome.command_journal_id.clone(),
        through: first.sequence,
    });
    let mut peer2 = connect(
        dial(&hub, Some(identity_of(&spoke, &cert))).await.unwrap(),
        reconnect_greeting,
    )
    .await
    .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome2)) = peer2.next().await else {
        panic!("missing welcome on reconnect");
    };
    let Some(v1::hub_frame::Body::Command(second)) = peer2.next().await else {
        panic!("expected refreshed FeatureFlags push on reconnect");
    };
    let Some(v1::command::Body::FeatureFlags(flags2)) = &second.body else {
        panic!("expected FeatureFlags, got {:?}", second.body);
    };
    assert_eq!(flags2.generation, 2);
    assert_eq!(flags2.toml, b"shell_noexec_and_literal_for = false\n");
    ack_command_ok(&mut peer2, &welcome2.command_journal_id, &second, 2).await;

    sync_task.abort();
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn push_feature_flags_fans_out_so_stalled_host_does_not_delay_other_hosts() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-stalled");
    spoke_ready(&db, "edge-fast");
    let hub = start(db, fx.credentials.clone()).await;

    let (spoke_stalled, cert_stalled) = enroll_host(&hub, &fx.credentials, "edge-stalled").await;
    let (spoke_fast, cert_fast) = enroll_host(&hub, &fx.credentials, "edge-fast").await;

    let mut greeting_stalled = hello("edge-stalled");
    greeting_stalled.features.retain(|f| f.name != "feature-flags");
    greeting_stalled.features.push(v1::Feature {
        name: "feature-flags".into(),
        revision: 1,
    });
    let mut peer_stalled = connect(
        dial(&hub, Some(identity_of(&spoke_stalled, &cert_stalled)))
            .await
            .unwrap(),
        greeting_stalled,
    )
    .await
    .unwrap();
    assert!(matches!(
        peer_stalled.next().await,
        Some(v1::hub_frame::Body::Welcome(_))
    ));

    let mut greeting_fast = hello("edge-fast");
    greeting_fast.features.retain(|f| f.name != "feature-flags");
    greeting_fast.features.push(v1::Feature {
        name: "feature-flags".into(),
        revision: 1,
    });
    let mut peer_fast = connect(
        dial(&hub, Some(identity_of(&spoke_fast, &cert_fast))).await.unwrap(),
        greeting_fast,
    )
    .await
    .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome_fast)) = peer_fast.next().await else {
        panic!("missing welcome for edge-fast");
    };

    // Start pushing; edge-stalled never responds, yet edge-fast must receive
    // the kill switch promptly (well below the 15s per-host deadline).
    let stream = hub.stream.clone();
    let push = tokio::spawn(async move {
        stream
            .push_feature_flags(|| Some((4, b"shell_noexec_and_literal_for = false\n".to_vec())))
            .await;
    });
    let fast_cmd = tokio::time::timeout(std::time::Duration::from_secs(3), peer_fast.next())
        .await
        .expect("edge-fast must not wait on stalled host")
        .expect("edge-fast frame");
    let v1::hub_frame::Body::Command(command) = fast_cmd else {
        panic!("expected FeatureFlags command on edge-fast, got {fast_cmd:?}");
    };
    ack_command_ok(&mut peer_fast, &welcome_fast.command_journal_id, &command, 1).await;

    push.abort();
    drop(peer_stalled);
    hub.stop().await;
}

async fn start_with_stream(stream: HubStream) -> Running {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let pki = ServerPki::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let identity = pki.identity();
    let serving = stream.clone();
    let task = tokio::spawn(async move {
        let _ = serving.serve(listener, identity).await;
    });
    Running {
        addr,
        pki,
        task,
        stream,
    }
}

async fn ack_command_with(
    peer: &mut Peer,
    command_journal_id: &str,
    command: &v1::Command,
    record_seq: u64,
    code: ResultCode,
    reason: &str,
) {
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::CommandReceipt(v1::Cursor {
                journal_id: command_journal_id.to_owned(),
                through: command.sequence,
            })),
        })
        .await
        .unwrap();
    peer.tx
        .send(v1::SpokeFrame {
            body: Some(spoke_frame::Body::Record(v1::Record {
                sequence: record_seq,
                observed: Some(stamp()),
                body: Some(record::Body::Result(CommandResult {
                    command_id: command.command_id.clone(),
                    code: code.into(),
                    reason: reason.to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    assert!(matches!(peer.next().await, Some(v1::hub_frame::Body::RecordReceipt(_))));
}

struct WarnCapture {
    warnings: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl tracing::Subscriber for WarnCapture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        struct Formatter(String);
        impl tracing::field::Visit for Formatter {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        let mut fmt = Formatter(String::new());
        event.record(&mut fmt);
        self.warnings.lock().unwrap().push(fmt.0);
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn push_feature_flags_logs_warning_when_spoke_rejects() {
    use tracing::instrument::WithSubscriber;

    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-1");
    let hub = start(db, fx.credentials.clone()).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;

    let mut greeting = hello("edge-1");
    greeting.features.retain(|f| f.name != "feature-flags");
    greeting.features.push(v1::Feature {
        name: "feature-flags".into(),
        revision: 1,
    });
    let mut peer = connect(dial(&hub, Some(identity_of(&spoke, &cert))).await.unwrap(), greeting)
        .await
        .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome)) = peer.next().await else {
        panic!("missing welcome");
    };

    let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = WarnCapture {
        warnings: std::sync::Arc::clone(&warnings),
    };
    let stream = hub.stream.clone();
    let push = tokio::spawn(
        async move {
            stream
                .push_feature_flags_to_host("edge-1", &|| {
                    Some((7, b"shell_noexec_and_literal_for = false\n".to_vec()))
                })
                .await;
        }
        .with_subscriber(subscriber),
    );

    let Some(v1::hub_frame::Body::Command(command)) = peer.next().await else {
        panic!("expected FeatureFlags command");
    };
    ack_command_with(
        &mut peer,
        &welcome.command_journal_id,
        &command,
        1,
        ResultCode::Rejected,
        "read-only replica dir",
    )
    .await;

    tokio::time::timeout(STEP, push).await.unwrap().unwrap();
    {
        let recorded = warnings.lock().unwrap();
        assert!(
            recorded.iter().any(|line| line.contains("read-only replica dir")),
            "expected WARN log with spoke rejection reason, got: {recorded:?}"
        );
    }
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn push_feature_flags_retries_when_host_is_busy() {
    let fx = Credentials::new();
    let (_dir, db) = work_db();
    spoke_ready(&db, "edge-1");
    let stream = HubStream::new(
        boss_spoke_stream::Config::builder()
            .hub_id("hub")
            .authority_generation("1")
            .build_fingerprint("test")
            .max_pending(1)
            .build(),
        fx.credentials.clone(),
        db,
    );
    let hub = start_with_stream(stream).await;
    let (spoke, cert) = enroll_edge(&hub, &fx.credentials).await;

    let mut greeting = hello("edge-1");
    greeting.features.retain(|f| f.name != "feature-flags");
    greeting.features.push(v1::Feature {
        name: "feature-flags".into(),
        revision: 1,
    });
    let mut peer = connect(dial(&hub, Some(identity_of(&spoke, &cert))).await.unwrap(), greeting)
        .await
        .unwrap();
    let Some(v1::hub_frame::Body::Welcome(welcome)) = peer.next().await else {
        panic!("missing welcome");
    };

    // Occupy the single pending waiter slot (max_pending = 1) directly via
    // StreamManager::command (bypassing the per-host feature-flags lock) so
    // push_feature_flags_to_host initially hits CommandOutcome::Busy.
    let manager = hub.stream.manager().clone();
    let blocker = tokio::spawn(async move {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let cmd = v1::Command {
            sequence: 0,
            command_id: "busy-blocker-1".into(),
            run: None,
            not_after_unix_ms: (now.as_millis() as i64) + 15_000,
            body: Some(v1::command::Body::FeatureFlags(v1::FeatureFlags {
                toml: Vec::new(),
                generation: 1,
            })),
        };
        manager
            .command(
                "edge-1",
                boss_spoke_stream::store::CommandAdmission::Recovery,
                cmd,
                STEP,
            )
            .await
    });

    let Some(v1::hub_frame::Body::Command(first_cmd)) = peer.next().await else {
        panic!("expected blocker command");
    };

    // Start the feature-flags push while max_pending is full; it must retry
    // Busy instead of silently dropping the update.
    let push_stream = hub.stream.clone();
    let push = tokio::spawn(async move {
        push_stream
            .push_feature_flags_to_host("edge-1", &|| {
                Some((9, b"shell_noexec_and_literal_for = false\n".to_vec()))
            })
            .await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // Free the waiter slot by acknowledging the blocker.
    ack_command_ok(&mut peer, &welcome.command_journal_id, &first_cmd, 1).await;
    tokio::time::timeout(STEP, blocker)
        .await
        .unwrap()
        .unwrap()
        .expect("blocker acked");

    // The retried FeatureFlags command must now arrive.
    let Some(v1::hub_frame::Body::Command(second_cmd)) = peer.next().await else {
        panic!("expected retried FeatureFlags command after Busy cleared");
    };
    let Some(v1::command::Body::FeatureFlags(flags)) = &second_cmd.body else {
        panic!("expected FeatureFlags body, got {:?}", second_cmd.body);
    };
    assert_eq!(flags.generation, 9);
    assert_eq!(flags.toml, b"shell_noexec_and_literal_for = false\n");
    ack_command_ok(&mut peer, &welcome.command_journal_id, &second_cmd, 2).await;

    tokio::time::timeout(STEP, push).await.unwrap().unwrap();
    hub.stop().await;
}
