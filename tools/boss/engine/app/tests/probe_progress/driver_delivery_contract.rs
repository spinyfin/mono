//! What every driver whose worker runs in a tmux pane owes a message sent
//! while a turn is running.
//!
//! * A probe interrupts the turn, sees it end, and only then is written.
//! * An edit to the task's description reaches the worker inside its current
//!   turn, and nothing it is running is stopped for it.
//! * "Interrupted" is said only when the turn was observed to end. The
//!   drivers whose cancelled turns report nothing (Grok) are the ones that
//!   can get this wrong, so those cases run the real recovery observer over
//!   a real session record.

use super::tmux_stub::RecordingPaneRunner;
use super::*;
use app::task_update_notice::{TaskEdit, TaskSpec};
use boss_engine_app_test_support::probe_helpers::{
    confirm_write_when_it_lands, park_once_interrupted, park_slot, probe_request, sole_response, tmux_hosted,
};
use boss_engine_app_test_support::worker_fixture::WorkerFixture;
use boss_engine_driver::registry::DriverRegistry;
use boss_engine_driver::{AgentDriver, GrokDriver};
use boss_protocol::WorkerActivity;

const SLOT: u8 = 3;
const SESSION: &str = "boss-delivery-contract";

/// Every registered driver the engine interrupts with a keystroke and types
/// into, so a new one is held to the contract without being listed here.
/// Kiro is reached through its control channel and takes no input mid-turn;
/// the `kiro_probe_delivery` suite covers its interrupting probe.
fn pane_drivers() -> Vec<&'static str> {
    let registry = DriverRegistry::shared();
    let drivers: Vec<_> = registry
        .slugs()
        .filter(|slug| {
            registry
                .get(slug)
                .filter(|driver| driver.boundary_control("contract").is_none())
                .and_then(|driver| driver.interrupt_plan())
                .is_some_and(|plan| plan.gesture.is_some())
        })
        .collect();
    assert!(drivers.contains(&"grok"), "{drivers:?}");
    drivers
}

fn host(server: &Arc<ServerState>, run: &str, runner: RecordingPaneRunner) -> Arc<RecordingPaneRunner> {
    let runner = Arc::new(runner);
    server.worker_registry.register_tmux_run_slot(run, SLOT, SESSION);
    register_tmux_identity_for_test(server, run, SESSION, tmux_stub::TEST_SPAWN_TOKEN);
    server.set_delivery_tmux(tmux_stub::tmux_with_runner(runner.clone()));
    runner
}

fn activity(server: &ServerState) -> WorkerActivity {
    server.live_worker_states.get(SLOT).unwrap().activity
}

struct Reported {
    state: ProbeDeliveryState,
    interrupt: ProbeInterruptOutcome,
}

async fn probe(server: &Arc<ServerState>, run: &str) -> Reported {
    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(server, &sink),
        probe_request(run, "stop, you are building the wrong target"),
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered { state, interrupt, .. } => Reported { state, interrupt },
        other => panic!("expected ProbeDelivered, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_mid_turn_probe_ends_the_turn_before_it_is_written() {
    for driver in pane_drivers() {
        let (server, _dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, SLOT, Some(driver));
        let runner = tmux_hosted(&server, &run, SLOT);
        // The only turn end this worker ever reports is the one the interrupt
        // key causes, so a probe that waited for a natural one would hang.
        let parker = park_once_interrupted(&server, &runner, SLOT);
        let confirmer = confirm_write_when_it_lands(&server, &runner, &run);

        let reported = probe(&server, &run).await;
        parker.await.unwrap();
        confirmer.await.unwrap();

        assert_eq!(reported.state, ProbeDeliveryState::Consumed, "{driver}");
        assert_eq!(reported.interrupt, ProbeInterruptOutcome::Interrupted, "{driver}");
        let calls = runner.calls();
        let key = calls
            .iter()
            .position(|call| call.last().is_some_and(|key| key == "Escape" || key == "C-c"))
            .unwrap();
        let text = calls
            .iter()
            .position(|call| call.iter().any(|arg| arg == "load-buffer"))
            .unwrap();
        assert!(key < text, "{driver}: {calls:?}");
        assert_eq!(runner.text_writes().len(), 1, "{driver}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_description_edit_reaches_the_running_turn_without_interrupting_it() {
    for driver in pane_drivers() {
        let (server, _dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, SLOT, Some(driver));
        resume_into_long_tool_call(&server, SLOT);
        let runner = tmux_hosted(&server, &run, SLOT);

        let notice = server
            .queue_task_update_notice(
                &run,
                TaskEdit {
                    from: TaskSpec::new("Tidy the importer", "old scope"),
                    to: TaskSpec::new("Tidy the importer", "new scope"),
                },
            )
            .expect("the edit is queued");
        server.deliver_task_update_notice(&run, &notice).await;

        let written = runner.text_writes();
        assert_eq!(written.len(), 1, "{driver}: {written:?}");
        assert!(written[0].contains("[task-update]"), "{driver}: {written:?}");
        assert_eq!(runner.return_presses(), 1, "{driver}: the notice must be submitted");
        assert_eq!(runner.escape_presses(), 0, "{driver}: the tool call must survive");
        assert_eq!(activity(&server), WorkerActivity::Working, "{driver}");
    }
}

/// A Grok worker with a session record on disk, as provisioning leaves it.
struct GrokSession {
    events: std::path::PathBuf,
    _homes: boss_engine_driver::test_support::GrokHomesOverride,
}

impl GrokSession {
    fn new(root: &std::path::Path, run: &str) -> Self {
        let homes = boss_engine_driver::test_support::grok_homes_override(root);
        let home = boss_engine_driver::grok::grok_home_for_run(run).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("boss-session-id"), "contract-session").unwrap();
        std::fs::write(
            home.join("boss-workspace-path"),
            root.join("workspace").to_str().unwrap(),
        )
        .unwrap();
        let events = GrokDriver::default()
            .prepare_interrupt_recovery(run, None)
            .expect("a provisioned run arms the observer")
            .events_path;
        std::fs::create_dir_all(events.parent().unwrap()).unwrap();
        std::fs::write(&events, "{\"type\":\"turn_started\"}\n").unwrap();
        Self { events, _homes: homes }
    }

    fn record_cancellation_when_interrupted(&self, runner: &Arc<RecordingPaneRunner>) -> tokio::task::JoinHandle<()> {
        let (events, runner) = (self.events.clone(), runner.clone());
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            std::fs::write(
                &events,
                "{\"type\":\"turn_started\"}\n{\"type\":\"turn_ended\",\"outcome\":\"cancelled\"}\n",
            )
            .unwrap();
        })
    }
}

/// From the report: the timer still running, the text in Grok's own queue.
const STILL_RUNNING: &str = "  ⠹ Build release files… 7.6s   4m1s ⇣139k [stop]\n  ▾ Queued 1\n    #1 [interrupt] …\n  │ ❯ │\n  Enter:send now │ Ctrl+c:cancel\n";
const AT_PROMPT: &str = "  Turn cancelled by user in 6.9s.\n  │ ❯ │\n  Shift+Tab:mode\n";

#[tokio::test(start_paused = true)]
async fn an_interrupt_the_worker_ignored_is_reported_as_failed() {
    // The pane shows the turn still running; or it cannot be read at all, and
    // only the missing cancellation record says the interrupt did nothing.
    for (screen, still_busy) in [(STILL_RUNNING, true), ("", false)] {
        let (server, dir) = test_server_state();
        let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
        let _session = GrokSession::new(dir.path(), &run);
        let runner = host(&server, &run, RecordingPaneRunner::new(SESSION).capture_text(screen));

        let reported = probe(&server, &run).await;

        assert_eq!(reported.interrupt, ProbeInterruptOutcome::Failed, "{screen:?}");
        assert_eq!(reported.state, ProbeDeliveryState::InterruptFailed, "{screen:?}");
        assert!(!runner.wrote_text(), "{screen:?}: nothing is typed into a running turn");
        // Let the last observer settle: a slot nobody can vouch for is still
        // freed, and a turn that is visibly running is still a busy worker.
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(activity(&server) == WorkerActivity::Working, still_busy, "{screen:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_the_worker_recorded_is_reported_as_confirmed() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let session = GrokSession::new(dir.path(), &run);
    let runner = host(
        &server,
        &run,
        RecordingPaneRunner::new(SESSION).capture_by_interrupt_count(&[STILL_RUNNING, AT_PROMPT]),
    );
    let recorder = session.record_cancellation_when_interrupted(&runner);
    let confirmer = confirm_write_when_it_lands(&server, &runner, &run);

    let reported = probe(&server, &run).await;
    recorder.await.unwrap();
    confirmer.await.unwrap();

    assert_eq!(reported.interrupt, ProbeInterruptOutcome::Interrupted);
    assert_eq!(reported.state, ProbeDeliveryState::Consumed);
    assert_eq!(runner.escape_presses(), 1);
}

/// The first key only cleared a draft, as Grok's Ctrl+C does; the second
/// ended the turn. The claim follows the screen, not the number of tries.
#[tokio::test(start_paused = true)]
async fn an_interrupt_that_takes_on_the_second_try_is_confirmed_from_the_screen() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let _session = GrokSession::new(dir.path(), &run);
    let runner = host(
        &server,
        &run,
        RecordingPaneRunner::new(SESSION).capture_by_interrupt_count(&[STILL_RUNNING, STILL_RUNNING, AT_PROMPT]),
    );
    // The first try is given its whole confirm window, which outlasts the
    // confirmer's own patience, so the confirmer starts at the second key.
    let confirmer = {
        let (server, runner, run) = (server.clone(), runner.clone(), run.clone());
        tokio::spawn(async move {
            while runner.escape_presses() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            confirm_write_when_it_lands(&server, &runner, &run).await.unwrap();
        })
    };

    let reported = probe(&server, &run).await;
    confirmer.await.unwrap();

    assert_eq!(reported.interrupt, ProbeInterruptOutcome::Interrupted);
    assert_eq!(runner.escape_presses(), 2);
}

/// A notice queued in Grok before an interrupting probe starts a replacement
/// turn when the probe cancels the original one. The probe must not be left
/// behind that replacement turn: the engine cancels the replacement and the
/// already-queued probe becomes the next prompt, without writing it twice.
#[tokio::test(start_paused = true)]
async fn a_probe_queued_behind_an_edit_notice_is_admitted_before_the_replacement_finishes() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let _session = GrokSession::new(dir.path(), &run);
    let runner = host(
        &server,
        &run,
        RecordingPaneRunner::new(SESSION).capture_with(|text_writes, interrupts| {
            if interrupts == 0 || text_writes < 2 {
                // Before the probe write, the interrupted turn is over.
                return AT_PROMPT.to_owned();
            }
            // The notice's replacement turn is running and the probe is
            // behind it in Grok's own queue.
            STILL_RUNNING.to_owned()
        }),
    );

    let notice = server
        .queue_task_update_notice(
            &run,
            TaskEdit {
                from: TaskSpec::new("Tidy the importer", "old scope"),
                to: TaskSpec::new("Tidy the importer", "new scope"),
            },
        )
        .expect("the edit is queued");
    server.deliver_task_update_notice(&run, &notice).await;
    let notice_text = runner.last_paste();
    assert_eq!(runner.text_writes().len(), 1);

    let natural_finish = {
        let runner = runner.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            // Stand-in for the replacement turn ending on its own. The probe
            // must already have been admitted when this fires.
            runner.calls();
        })
    };

    // The first Ctrl+C ends the original turn; the queued notice then starts
    // its replacement. The second Ctrl+C ends that replacement, letting the
    // already-queued probe become the next prompt.
    let replacement = {
        let (server, runner, run) = (server.clone(), runner.clone(), run.clone());
        tokio::spawn(async move {
            while runner.escape_presses() < 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            park_slot(server.as_ref(), SLOT);
            dispatch_live_worker_state(
                &server,
                &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                    WorkerEvent::UserPromptSubmit {
                        session_id: "test-sess".into(),
                        prompt: notice_text,
                    },
                    Some(run),
                    None,
                ),
            )
            .await;
        })
    };
    let admitted = {
        let (server, runner, run) = (server.clone(), runner.clone(), run.clone());
        tokio::spawn(async move {
            while runner.escape_presses() < 2 || runner.text_writes().len() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            dispatch_live_worker_state(
                &server,
                &boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
                    WorkerEvent::UserPromptSubmit {
                        session_id: "test-sess".into(),
                        prompt: runner.last_paste(),
                    },
                    Some(run),
                    None,
                ),
            )
            .await;
        })
    };

    let reported = probe(&server, &run).await;
    replacement.await.unwrap();
    admitted.await.unwrap();

    assert_eq!(reported.interrupt, ProbeInterruptOutcome::Interrupted);
    assert_eq!(reported.state, ProbeDeliveryState::Consumed);
    assert!(reported.state.is_delivered());
    assert!(
        !natural_finish.is_finished(),
        "the probe waited for the replacement turn to finish"
    );
    let writes = runner.text_writes();
    assert_eq!(
        writes.len(),
        2,
        "the probe text must be written exactly once: {writes:?}"
    );
    assert!(
        writes[1].contains("stop, you are building the wrong target"),
        "{writes:?}"
    );
}

/// An unreadable-pane recovery fallback parks the slot without proof. A
/// late tool hook the reducer refuses, or a progress-only event, must not
/// turn that guess into confirmation that an interrupt worked.
/// The settle window can expire just before the worker writes its
/// cancellation record. The first read then vetoes the synthesized turn end,
/// so the observer must stay alive and dispatch the real one when it lands.
#[tokio::test(start_paused = true)]
async fn a_cancellation_after_the_first_veto_still_leaves_working() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let session = GrokSession::new(dir.path(), &run);
    let _runner = host(
        &server,
        &run,
        RecordingPaneRunner::new(SESSION).capture_text(STILL_RUNNING),
    );

    server.interrupt_worker_pane(&run).await.unwrap();
    // The settle window expires with the pane still showing a busy marker:
    // the first veto leaves the slot Working.
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert_eq!(activity(&server), WorkerActivity::Working);

    let mut events = std::fs::read(&session.events).unwrap();
    events.extend_from_slice(b"{\"type\":\"turn_ended\",\"outcome\":\"cancelled\"}\n");
    std::fs::write(&session.events, events).unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        while activity(&server) == WorkerActivity::Working {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the post-veto observer must dispatch the late cancellation");
    assert_ne!(activity(&server), WorkerActivity::Working);
}

#[tokio::test(start_paused = true)]
async fn stale_and_progress_only_events_do_not_confirm_a_synthesized_turn_end() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let _session = GrokSession::new(dir.path(), &run);
    let runner = host(&server, &run, RecordingPaneRunner::new(SESSION));

    // No cancellation record and an unreadable pane: the recovery timeout
    // frees the slot but leaves the turn end unproven.
    let first = probe(&server, &run).await;
    assert_eq!(first.interrupt, ProbeInterruptOutcome::Failed);
    assert!(!runner.wrote_text());

    let mut progress = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::ToolPoll {
            session_id: "test-sess".into(),
            awaiting_model: true,
        },
        Some(run.clone()),
        None,
    );
    progress.connection.ingress_seq = Some(5);
    dispatch_live_worker_state(&server, &progress).await;

    let mut stale = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::PreToolUse {
            session_id: "test-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({}),
        },
        Some(run.clone()),
        None,
    );
    stale.connection.ingress_seq = Some(4);
    dispatch_live_worker_state(&server, &stale).await;

    let mut later_progress = boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        WorkerEvent::ModelProgress {
            session_id: "test-sess".into(),
        },
        Some(run.clone()),
        None,
    );
    later_progress.connection.ingress_seq = Some(6);
    dispatch_live_worker_state(&server, &later_progress).await;

    let second = probe(&server, &run).await;
    assert_eq!(second.interrupt, ProbeInterruptOutcome::Failed);
    assert_eq!(second.state, ProbeDeliveryState::InterruptFailed);
    assert!(
        !runner.wrote_text(),
        "an unproven turn end must still refuse an interrupting probe"
    );
}

/// A slot parked by the unreadable-pane recovery fallback looks idle, but
/// its turn end is unproven. An interrupting probe must take the interrupt
/// path rather than typing straight into a turn that may still be running.
#[tokio::test(start_paused = true)]
async fn a_parked_but_unproven_slot_still_takes_the_interrupt_path() {
    let (server, dir) = test_server_state();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let _session = GrokSession::new(dir.path(), &run);
    let runner = host(&server, &run, RecordingPaneRunner::new(SESSION));

    server.interrupt_worker_pane(&run).await.unwrap();
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert_ne!(activity(&server), WorkerActivity::Working);

    server.queue_probe_resolving_worker_signal(run.clone(), "urgent".into(), false, true);
    let outcome = dispatch_probe_now(&server, &run).await;
    assert!(matches!(
        outcome,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected)
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while runner.escape_presses() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the unproven parked slot must be interrupted, not written into");
    assert!(!runner.wrote_text(), "the probe must not be typed before the turn ends");
}

#[tokio::test(start_paused = true)]
async fn the_grok_kill_switch_restores_boundary_only_delivery() {
    let (server, _dir) = test_server_state();
    server.feature_flags.set("grok_mid_turn_delivery", false).unwrap();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let runner = tmux_hosted(&server, &run, SLOT);

    server.queue_probe(run.clone(), "no rush".into(), false);
    assert_eq!(
        dispatch_probe_now(&server, &run).await,
        ProbeDispatchOutcome::PostureRefused
    );
    assert!(!runner.wrote_text());

    probe(&server, &run).await;
    let keys: Vec<_> = runner
        .calls()
        .into_iter()
        .filter_map(|call| call.last().cloned())
        .collect();
    assert!(keys.iter().any(|key| key == "Escape"), "{keys:?}");
    assert!(!keys.iter().any(|key| key == "C-c"), "{keys:?}");
}

#[tokio::test(start_paused = true)]
async fn the_confirmation_kill_switch_restores_the_timeout_as_proof() {
    let (server, dir) = test_server_state();
    server
        .feature_flags
        .set("observed_turn_end_confirmation", false)
        .unwrap();
    let run = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let _session = GrokSession::new(dir.path(), &run);
    let runner = host(&server, &run, RecordingPaneRunner::new(SESSION));

    let reported = probe(&server, &run).await;
    assert_eq!(reported.interrupt, ProbeInterruptOutcome::Interrupted);
    assert!(runner.wrote_text());
}
