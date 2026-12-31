use super::*;
use crate::app::tests::test_server_state;
use boss_engine_coordinator_chat::{
    ChatService, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
};
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
use boss_work_db::{CoordinatorDriver, CoordinatorSpawnTarget};
use std::os::unix::fs::PermissionsExt;

const INSTANCE_ID: &str = "device:idle-adapter";
const SPAWN_TOKEN: &str = "idle-adapter-token";

/// A tmux that reports the recorded session as live until it is killed.
fn install_fake_tmux(state: &ServerState, dir: &std::path::Path, session_name: &str) {
    let script = dir.join("fake-tmux");
    let killed = dir.join("killed");
    let body = format!(
        "#!/bin/sh\n\
         case \"$*\" in\n\
         *kill-session*) : > \"{killed}\" ;;\n\
         *list-sessions*) [ -f \"{killed}\" ] || printf '{session_name}\\t{SPAWN_TOKEN}\\n' ;;\n\
         *show-environment*) echo BOSS_SPAWN_TOKEN={SPAWN_TOKEN} ;;\n\
         *display-message*) echo 0 ;;\n\
         esac\n",
        killed = killed.display(),
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    *state.tmux.preflight.write().unwrap() =
        boss_engine_runtime::tmux_preflight::TmuxPreflight::ReadyUnknown { program: script };
}

async fn install_secondary(state: &Arc<ServerState>, dir: &std::path::Path) -> (ChatService, MockHost) {
    let session_name = boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse(INSTANCE_ID)
        .unwrap()
        .session_name();
    install_fake_tmux(state, dir, &session_name);
    let generation = GenerationStore::new(dir.join("chat")).create().unwrap();
    let host = MockHost::start(
        generation.dir(),
        generation.wire_path(),
        session_established_records("sess-idle"),
        false,
    );
    let service = ChatService::start(ServiceConfig {
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        generation,
        redactor: CredentialRedactor::none(),
        tuning: ServiceTuning::default(),
    })
    .await
    .unwrap();
    wait_until_quiescent(&service).await;
    state
        .work_db
        .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            CoordinatorSpawnTarget {
                instance_id: INSTANCE_ID,
                session_name: &session_name,
                spawn_token: SPAWN_TOKEN,
            },
            ("claude-sonnet-4", None),
            (CoordinatorDriver::Claude, None),
            boss_protocol::CoordinatorBackend::Chat,
            (Some(service.generation_id()), None, None),
        )
        .unwrap();
    state.set_live_coordinator_chat_service_for_instance(INSTANCE_ID, Some(service.clone()));
    (service, host)
}

async fn wait_until_quiescent(service: &ChatService) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !service.activity_snapshot().await.unwrap().is_quiescent() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("chat service must become quiescent");
}

fn write_handoff(state: &ServerState, body: &str) {
    state
        .work_db
        .set_coordinator_idle_reap_handoff(
            body,
            SPAWN_TOKEN,
            INSTANCE_ID,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
    state.coordinator.handoff_written.notify_waiters();
}

#[tokio::test]
async fn operator_message_during_the_handoff_keeps_the_secondary_running() {
    let (state, dir) = test_server_state();
    let (service, host) = install_secondary(&state, dir.path()).await;
    let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
    let due_after = timeout + Duration::from_secs(1);
    let spawn_sweep = |at: Instant| {
        let state = state.clone();
        tokio::spawn(async move { state.sweep_secondary_coordinator_idle(at).await })
    };

    let start = Instant::now();
    assert_eq!(state.sweep_secondary_coordinator_idle(start).await, 0);
    let sweep = spawn_sweep(start + due_after);
    let handoff_turn = host.wait_for_prompt_count(1).await[0].0;
    {
        // Holding the instance lock keeps the sweep from rechecking until
        // the handoff turn and the operator's turn have both finished.
        let lock = state.coordinator_instance_lock(INSTANCE_ID);
        let _guard = lock.lock().await;
        service
            .send_operator_message("one more thing".into(), "client-1".into())
            .await
            .unwrap();
        write_handoff(&state, "before the operator message");
        host.finish_prompt(handoff_turn);
        let operator_turn = host.wait_for_prompt_count(2).await[1].0;
        host.finish_prompt(operator_turn);
        wait_until_quiescent(&service).await;
    }
    assert_eq!(sweep.await.unwrap(), 0);
    assert!(state.live_coordinator_chat_service_for_instance(INSTANCE_ID).is_some());

    // With no further messages the next full window reaps it.
    let sweep = spawn_sweep(start + due_after + due_after);
    let handoff_turn = host.wait_for_prompt_count(3).await[2].0;
    write_handoff(&state, "after the operator message");
    host.finish_prompt(handoff_turn);
    assert_eq!(sweep.await.unwrap(), 1);
    assert!(state.live_coordinator_chat_service_for_instance(INSTANCE_ID).is_none());
}
