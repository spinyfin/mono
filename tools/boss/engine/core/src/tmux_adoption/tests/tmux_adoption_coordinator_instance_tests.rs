//! Per-device coordinator sessions must be recognised from the engine's
//! coordinator instance records, not from `work_runs`, so the husk-pane sweep
//! never destroys a live paired-device session.

use std::sync::Mutex as StdMutex;

use boss_work_db::{CoordinatorDriver, CoordinatorSpawnTarget};

use crate::coordinator_tmux::CoordinatorInstanceId;
use crate::husk_pane_sweep::{HuskPaneSweepSource, run_one_pass};

use super::*;

const DEVICE_ID: &str = "dev_48c198bc6b";

fn pair_device(db: &WorkDb, device_id: &str) {
    let secret = [7u8; 32];
    db.create_paired_client_invite(
        &boss_work_db::CreatePairedClientInviteInput::builder()
            .invite_id(format!("inv-{device_id}"))
            .label("test phone")
            .secret_sha256(secret)
            .created_at(1)
            .expires_at(i64::MAX)
            .build(),
    )
    .unwrap();
    match db
        .redeem_paired_client_invite(
            &boss_work_db::RedeemPairedClientInviteInput::builder()
                .secret_sha256(secret)
                .device_id(device_id)
                .device_name("phone")
                .platform("ios")
                .token_sha256([8u8; 32])
                .now_epoch_s(2)
                .max_failed_attempts(5)
                .build(),
        )
        .unwrap()
    {
        boss_work_db::RedeemPairedClientInviteOutcome::Redeemed(_) => {}
        other => panic!("expected redeemed paired client, got {other:?}"),
    }
}

fn record_device_instance(db: &WorkDb, device_id: &str) -> String {
    let session_name = CoordinatorInstanceId::device(device_id).unwrap().session_name();
    db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
        CoordinatorSpawnTarget {
            instance_id: &format!("device:{device_id}"),
            session_name: &session_name,
            spawn_token: "tok-device",
        },
        ("sonnet", None),
        (CoordinatorDriver::Claude, None),
        boss_protocol::CoordinatorBackend::Chat,
        (Some("gen-device"), None, Some("first_creation")),
    )
    .unwrap();
    session_name
}

/// Drives the real adoption inventory into the husk sweep, recording kills.
#[derive(bon::Builder)]
struct AdoptionBackedSource<'a> {
    db: &'a Arc<WorkDb>,
    tmux: &'a Tmux,
    coordinator: &'a ExecutionCoordinator,
    spawner: &'a RecordingSpawner,
    convergence: &'a RecordingConvergence,
    sink: &'a RecordingDispatchEventSink,
    #[builder(default)]
    retired: StdMutex<Vec<String>>,
}

#[async_trait::async_trait]
impl HuskPaneSweepSource for AdoptionBackedSource<'_> {
    async fn list_husk_candidates(&self) -> Option<Vec<UntrackedTmuxSession>> {
        Some(
            run_adoption_pass(
                self.db,
                self.tmux,
                self.coordinator,
                self.spawner,
                self.convergence,
                self.sink,
            )
            .await
            .untracked_sessions,
        )
    }

    async fn retire_husk(&self, session: &UntrackedTmuxSession) {
        self.retired.lock().unwrap().push(session.session_name.clone());
    }
}

async fn sweep_passes(db: &Arc<WorkDb>, server: FakeTmuxServer, passes: usize) -> Vec<String> {
    let (tmux, _server) = fake_tmux(server);
    let coordinator = coordinator_with_one_slot(db.clone());
    let spawner = RecordingSpawner::default();
    let convergence = RecordingConvergence::default();
    let sink = RecordingDispatchEventSink::new();
    let source = AdoptionBackedSource::builder()
        .db(db)
        .tmux(&tmux)
        .coordinator(&coordinator)
        .spawner(&spawner)
        .convergence(&convergence)
        .sink(&sink)
        .build();
    let mut seen = HashSet::new();
    for _ in 0..passes {
        run_one_pass(&source, db, &sink, &mut seen).await;
    }
    source.retired.lock().unwrap().clone()
}

#[tokio::test]
async fn live_device_coordinator_session_survives_repeated_sweep_passes() {
    let (_dir, db) = open_db_arc();
    pair_device(&db, DEVICE_ID);
    let session = record_device_instance(&db, DEVICE_ID);
    let server = FakeTmuxServer {
        sessions: vec![session.clone()],
        tokens: HashMap::from([(session.clone(), "tok-device".to_owned())]),
        ..Default::default()
    };

    assert!(sweep_passes(&db, server, 5).await.is_empty());
}

#[tokio::test]
async fn leaked_worker_pane_is_destroyed_beside_a_live_device_session() {
    let (_dir, db) = open_db_arc();
    pair_device(&db, DEVICE_ID);
    let session = record_device_instance(&db, DEVICE_ID);
    let server = FakeTmuxServer {
        sessions: vec![session.clone(), "boss-worker-9".to_owned()],
        tokens: HashMap::from([
            (session, "tok-device".to_owned()),
            ("boss-worker-9".to_owned(), "tok-leaked".to_owned()),
        ]),
        ..Default::default()
    };

    assert_eq!(sweep_passes(&db, server, 2).await, vec!["boss-worker-9".to_owned()]);
}

#[tokio::test]
async fn unpaired_device_session_is_cleaned_up() {
    let (_dir, db) = open_db_arc();
    pair_device(&db, DEVICE_ID);
    let session = record_device_instance(&db, DEVICE_ID);
    // Revocation committed but teardown failed: the metadata is still there.
    db.revoke_paired_client(DEVICE_ID, 3).unwrap();
    let server = FakeTmuxServer {
        sessions: vec![session.clone()],
        tokens: HashMap::from([(session.clone(), "tok-device".to_owned())]),
        ..Default::default()
    };

    assert_eq!(sweep_passes(&db, server, 2).await, vec![session]);
}
