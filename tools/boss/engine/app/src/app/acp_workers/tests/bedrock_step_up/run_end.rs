//! Active time has to stop when a run ends, however it ends. Each case drives
//! the production sweep past the end of a run, with the periodic adoption pass
//! still running, and checks that the stored window stops growing.

use boss_engine_driver::HARNESS_OPENCODE;
use boss_engine_driver::opencode::OpencodeRuntimeState;
use boss_engine_live_worker_state::LiveSpawnRouting;
use boss_protocol::DRIVER_SLUG_BEDROCK;
use boss_work_db::{BedrockConcurrencyStatus, ExecutionLaunchRecord, WorkDb};

use super::*;

const START: i64 = at(12, 0);
/// Ten minutes of traffic at one response a minute.
const END: i64 = START + 600;
/// Long enough after the end to fill the 30-minute requirement by itself.
const IDLE_UNTIL: i64 = END + 40 * 60;
/// Counted progress is stored at least this often.
const PROBE_FLUSH_S: i64 = 30;
/// Time between adoption passes, as in production.
const ADOPTION_PASS_S: i64 = 60;
/// Leaves a single pass in the idle time: each one waits out the real connect
/// timeout when the host is gone.
const ADOPTION_PASS_WITHOUT_HOST_S: i64 = 30 * 60;

/// A run with a durable execution, as the adoption pass needs to find it.
struct DurableRun {
    execution_id: String,
    host: FakeAcpHost,
}

impl DurableRun {
    async fn start(replay: &Replay) -> Self {
        let server = &replay.server;
        let db = &server.work_db;
        let product = boss_engine_runtime::test_support::create_product(db);
        let chore = boss_engine_runtime::test_support::create_active_chore(db, &product, "traffic");
        let execution_id =
            boss_engine_runtime::test_support::create_spawned_execution(db, &chore, i64::from(current_pid()));
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution_id)
                .driver(DRIVER_SLUG_BEDROCK)
                .model("model")
                .build(),
        )
        .unwrap();

        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn").ignoring_cancel()]).await;
        let state = OpencodeRuntimeState::builder()
            .harness(HARNESS_OPENCODE)
            .opencode_home(host._dir.path().to_path_buf())
            .socket_path(host.socket_path.clone())
            .journal_path(host.journal_path.clone())
            .workspace_path(host._dir.path().to_path_buf())
            .usage_jsonl_path(host.usage_jsonl_path.clone())
            .build();
        db.set_driver_runtime_state(&execution_id, Some(&state.to_driver_runtime_state()))
            .unwrap();

        let slot = u8::try_from(server.live_worker_states.snapshot().len() + 1).unwrap();
        server.worker_registry.register_run_slot(&execution_id, slot);
        server.live_worker_states.register_spawn_with_capabilities(
            slot,
            &execution_id,
            "model",
            current_pid(),
            None,
            true,
            LiveSpawnRouting::new_with_hosting(Some("main".to_owned()), "chore_implementation", true),
        );
        server
            .start_acp_worker_session(&execution_id, host.launch(true), "brief".to_owned())
            .await
            .expect("ACP session should start");
        host.wait_for_prompt_count(1).await;
        Self { execution_id, host }
    }

    fn respond(&self, now: i64) {
        let path = self.host.launch(true).throttle_events_path().unwrap();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        let ts_ms = now * 1000;
        writeln!(
            file,
            r#"{{"ts_ms":{ts_ms},"call_id":"c","status":200,"streak":0,"backoff_ms":0}}"#
        )
        .unwrap();
    }
}

impl Replay {
    fn progress(&self) -> BedrockConcurrencyStatus {
        self.server.work_db.bedrock_concurrency_status().unwrap()
    }

    /// Ten minutes of a working run.
    async fn play_durable(&mut self) -> DurableRun {
        self.clock.set_to(START);
        let run = DurableRun::start(self).await;
        for now in (START..=END).step_by(SWEEP_STEP_S as usize) {
            if now % 60 == 0 {
                run.respond(now);
            }
            self.sweep(now).await;
        }
        run
    }

    /// Sweeps past the end of a run with the adoption pass still running, and
    /// checks that nothing more was earned.
    async fn assert_nothing_earned_after_the_end(&mut self, adoption_pass_s: i64) {
        for now in (END + SWEEP_STEP_S..=IDLE_UNTIL).step_by(SWEEP_STEP_S as usize) {
            self.clock.set_to(now);
            if now % adoption_pass_s == 0 {
                self.server
                    .reattach_after_adoption(&std::collections::HashSet::new())
                    .await;
            }
            self.sweep(now).await;
        }
        let progress = self.progress();
        let active = progress.probe_active_secs;
        assert!(
            (540..=600).contains(&active),
            "a ten-minute run earned {active} active seconds: {progress:?}"
        );
        assert_eq!(progress.probe_admitted_requests, 11);
    }
}

/// `end` records how the run ended and the worker is told to stop, but its
/// process cannot be confirmed gone. Its live state stays, so the adoption pass
/// still sees a worker without a session.
async fn ends_with_a_refused_reap(end: impl FnOnce(&WorkDb, &str)) {
    let mut replay = Replay::new();
    let run = replay.play_durable().await;
    end(&replay.server.work_db, &run.execution_id);
    let _ = replay.server.release_worker_pane(&run.execution_id).await;
    assert!(
        !replay.server.live_worker_states.snapshot().is_empty(),
        "the refused reap should leave the live state in place"
    );
    replay.assert_nothing_earned_after_the_end(ADOPTION_PASS_S).await;
    assert!(
        !replay.server.acp_workers.contains(&run.execution_id),
        "an ended run's session must not be taken over again"
    );
}

#[tokio::test]
async fn a_run_that_declared_itself_done_earns_no_more_time() {
    ends_with_a_refused_reap(|db, id| {
        db.complete_pane_parked_execution(id, "completed", None)
            .unwrap()
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_failed_run_earns_no_more_time() {
    ends_with_a_refused_reap(|db, id| {
        db.fail_pane_parked_execution(id, "failed").unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_stopped_run_earns_no_more_time() {
    ends_with_a_refused_reap(|db, id| {
        db.cancel_execution(id).unwrap();
    })
    .await;
}

/// The kill switch brings the takeover back, but not the active time.
#[tokio::test]
async fn an_ended_run_taken_over_again_earns_no_more_time() {
    let mut replay = Replay::new();
    replay
        .server
        .feature_flags
        .set(boss_feature_flags::ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG, false)
        .unwrap();
    let run = replay.play_durable().await;
    replay
        .server
        .work_db
        .complete_pane_parked_execution(&run.execution_id, "completed", None)
        .unwrap()
        .unwrap();
    let _ = replay.server.release_worker_pane(&run.execution_id).await;
    assert!(!replay.server.acp_workers.contains(&run.execution_id));
    replay.assert_nothing_earned_after_the_end(ADOPTION_PASS_S).await;
    assert!(replay.server.acp_workers.contains(&run.execution_id));
}

/// Teardown has not happened yet, or never will: the finished run still has its
/// session, with the last prompt unanswered.
#[tokio::test]
async fn a_finished_run_that_keeps_its_session_earns_no_more_time() {
    let mut replay = Replay::new();
    let run = replay.play_durable().await;
    replay
        .server
        .work_db
        .complete_pane_parked_execution(&run.execution_id, "completed", None)
        .unwrap()
        .unwrap();
    replay.assert_nothing_earned_after_the_end(ADOPTION_PASS_S).await;
    assert!(replay.server.acp_workers.contains(&run.execution_id));
}

/// A long local command keeps its time, but only once the worker calls Bedrock
/// again: a worker that never does must not fill the window.
#[tokio::test]
async fn a_silent_turn_earns_its_time_with_the_next_request() {
    let mut replay = Replay::new();
    let run = replay.play_durable().await;
    replay.assert_nothing_earned_after_the_end(ADOPTION_PASS_S).await;

    let now = IDLE_UNTIL + SWEEP_STEP_S;
    run.respond(now);
    replay.sweep(now).await;
    replay.sweep(now + PROBE_FLUSH_S).await;
    let progress = replay.progress();
    assert_eq!(progress.probe_admitted_requests, 12);
    assert_eq!(progress.probe_active_secs, u64::try_from(now - START).unwrap());
}

/// The host goes away in the middle of a turn and never answers the prompt.
#[tokio::test]
async fn a_run_whose_worker_died_mid_turn_earns_no_more_time() {
    let mut replay = Replay::new();
    let run = replay.play_durable().await;
    let DurableRun { execution_id, host } = run;
    host.state.lock().unwrap().active_client = None;
    drop(host);
    replay
        .assert_nothing_earned_after_the_end(ADOPTION_PASS_WITHOUT_HOST_S)
        .await;
    assert!(!replay.server.acp_workers.contains(&execution_id));
}

/// With a second worker answering requests, confirmation alone cannot hide a
/// zombie occupying the ended or disconnected worker's slot.
async fn two_workers_with_one_stopping(disconnect: bool) {
    let mut replay = Replay::new();
    replay
        .server
        .work_db
        .set_metadata("bedrock_concurrency", r#"{"limit":2}"#)
        .unwrap();
    replay.clock.set_to(START);
    let stopped = DurableRun::start(&replay).await;
    let live = DurableRun::start(&replay).await;
    assert_eq!(replay.limit(), 2);
    for now in (START..=END).step_by(SWEEP_STEP_S as usize) {
        if now % 60 == 0 {
            stopped.respond(now);
            live.respond(now);
        }
        replay.sweep(now).await;
    }
    let before = replay.progress();
    assert!(before.probe_active_secs >= 540, "{before:?}");
    let DurableRun { execution_id, host } = stopped;
    let mut retained_host = Some(host);
    if disconnect {
        // Retain the real entry across disconnect cleanup, then restore it after
        // the event pump exits. This isolates the connected filter from removal.
        let mut entry = replay
            .server
            .acp_workers
            .entries
            .lock()
            .unwrap()
            .remove(&execution_id)
            .unwrap();
        let controller = entry.controller.clone();
        retained_host.as_ref().unwrap().state.lock().unwrap().active_client = None;
        drop(retained_host.take());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while controller.status().connected {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("host disconnection must reach the controller");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            entry.pump_shutdown.as_mut().unwrap().closed(),
        )
        .await
        .expect("disconnect cleanup must finish before restoring the entry");
        entry.pump_shutdown = None;
        assert!(controller.status().busy, "the unanswered prompt must remain busy");
        replay
            .server
            .acp_workers
            .entries
            .lock()
            .unwrap()
            .insert(execution_id.clone(), entry);
    } else {
        replay
            .server
            .work_db
            .complete_pane_parked_execution(&execution_id, "completed", None)
            .unwrap()
            .unwrap();
        assert!(
            replay
                .server
                .acp_workers
                .controller(&execution_id)
                .unwrap()
                .status()
                .busy
        );
    }
    for now in (END + SWEEP_STEP_S..=IDLE_UNTIL).step_by(SWEEP_STEP_S as usize) {
        if now % 60 == 0 {
            live.respond(now);
        }
        replay.sweep(now).await;
    }
    let after = replay.progress();
    assert_eq!(after.probe_active_secs, before.probe_active_secs, "{after:?}");
    assert!(replay.server.acp_workers.contains(&execution_id));
}

#[tokio::test]
async fn an_ended_worker_cannot_fill_a_slot_while_another_worker_responds() {
    two_workers_with_one_stopping(false).await;
}

#[tokio::test]
async fn a_disconnected_worker_cannot_fill_a_slot_while_another_worker_responds() {
    two_workers_with_one_stopping(true).await;
}
