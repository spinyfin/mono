//! Regression tests for probe interrupts, `[task-update]` brief edits,
//! displaced auto-nudges, and workspace preservation on delivery failure.
//!
//! Pins all four interacting mechanisms from the 2026-12-03 incident in which
//! editing an active task's brief repeatedly interrupted a healthy Codex worker
//! with ~10 uncommitted files in its workspace, counted self-inflicted probe
//! displacements as auto-nudge delivery failures, and failed the execution:
//!
//! 1. An engine-initiated `Escape` interrupt's `Stop` boundary must neither
//!    steal the interrupting probe's in-flight claim nor run completion's
//!    `"worker idle without an active PR"` auto-nudge decision.
//! 2. `[task-update]` brief edits (`UpdateWorkItem`) must notify a live worker
//!    without sending `Escape` to abort in-flight `bazel build` / tool calls.
//! 3. Interrupting probes that cut short a nudge-carrying reply turn settle as
//!    `NudgeDelivery::Displaced` (zero `consecutive_delivery_failures`), and
//!    the displaced nudge is re-delivered once the probe turn completes.
//! 4. When auto-nudge delivery genuinely fails 3 times in a row against a
//!    parked, non-progressing worker, teardown preserves uncommitted modified
//!    and newly added files into `preserved/<execution>` before resetting and
//!    releasing the workspace, and restarting the item restages all of those
//!    files into the successor execution's workspace rather than starting from
//!    scratch.

use super::*;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::Result;
use boss_engine_completion::{NUDGE_BREAKER_ATTENTION_KIND, PROBE_NO_PR, StopOutcome};
use boss_engine_recovery::execution_bookmark::LocalJj;
use boss_engine_test_git::jj::JjRepo;
use boss_execution_contracts::{CubeRepoHandle, CubeWorkspaceLease};
use boss_observation_contracts::CompletionRequests;
use boss_protocol::{
    ExecutionStatus, FrontendEvent, FrontendRequest, ProbeDeliveryState, RequestExecutionInput, StopReason, WorkItem,
    WorkItemBinding, WorkItemPatch, WorkerActivity, WorkerEvent,
};

use crate::app::{executions, work_items};

const SLOT: u8 = 4;

fn dispatch_for(state: &Arc<ServerState>, sink: &Arc<SessionSink>) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-probe-nudge")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    sink.next().await.expect("handler must send a response").payload
}

/// A detector for a worker that has not opened a PR. The sandbox denies `gh`,
/// which the engine reads as "GitHub unreachable" rather than "no PR", so the
/// no-PR nudge decision needs a deterministic answer.
fn no_pr_detector() -> Arc<dyn boss_engine_completion::PrDetector> {
    Arc::new(FixedPrDetector(boss_engine_completion::PrStatus::None))
}

/// Register `run_id` on `slot` as a worker mid-tool-call, bound to the work
/// item it is running: a brief edit finds its live worker through that binding.
fn register_building_worker(server_state: &ServerState, run_id: &str, slot: u8, work_item_id: &str, name: &str) {
    server_state.worker_registry.register_run_slot(run_id, slot);
    server_state.live_worker_states.register_spawn(
        slot,
        run_id.to_owned(),
        "gpt-5-codex",
        0,
        Some(WorkItemBinding {
            work_item_id: work_item_id.to_owned(),
            work_item_name: name.to_owned(),
            execution_id: run_id.to_owned(),
        }),
    );
    server_state.live_worker_states.apply_event(
        slot,
        &WorkerEvent::PreToolUse {
            session_id: "codex-sess".into(),
            tool_name: "Bash".into(),
            tool_input: serde_json::json!({ "command": "bazel build //tools/boss/app-macos:Boss" }),
        },
    );
    assert_eq!(
        server_state.live_worker_states.get(slot).unwrap().activity,
        WorkerActivity::Working,
    );
}

fn hook(event: WorkerEvent, run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::for_test(event, Some(run_id.to_owned()), None)
}

fn completed_stop(run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::Stop {
            session_id: "codex-sess".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        },
        run_id,
    )
}

fn interrupted_stop(run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::Stop {
            session_id: "codex-sess".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Interrupted,
        },
        run_id,
    )
}

fn prompt_submit(run_id: &str, prompt: String) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::UserPromptSubmit {
            session_id: "codex-sess".into(),
            prompt,
        },
        run_id,
    )
}

/// Seed 5 tracked files on `main@origin`, position `repo.worker` on a fresh
/// change over `main@origin`, then write 5 uncommitted modifications to tracked
/// files plus 5 uncommitted newly added files (10 dirty files total).
fn seed_ten_uncommitted_workspace_files(repo: &JjRepo) -> Vec<(String, String)> {
    // A new commit over the baseline, not an edit of it: rewriting the commit
    // the `worker` and `replacement` workspaces sit on would leave both stale.
    JjRepo::run(&repo.repo, &["new", "main", "-m", "Tracked sources"]);
    for i in 1..=5 {
        let rel = format!("tracked_{i}.rs");
        std::fs::write(repo.repo.join(&rel), format!("pub fn v{i}() -> u32 {{ 0 }}\n")).unwrap();
    }
    JjRepo::run(&repo.repo, &["bookmark", "set", "main", "-r", "@"]);
    JjRepo::run(&repo.repo, &["git", "export"]);
    JjRepo::run(
        &repo.repo,
        &[
            "git",
            "remote",
            "add",
            "origin",
            repo.repo.join(".jj/repo/store/git").to_str().unwrap(),
        ],
    );
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    JjRepo::run(
        &repo.worker,
        &["new", "main@origin", "-m", "chore_implementation: macOS app change"],
    );

    let mut expected = Vec::new();
    for i in 1..=5 {
        let rel = format!("tracked_{i}.rs");
        let content = format!("pub fn v{i}() -> u32 {{ {i}00 }}\n");
        std::fs::write(repo.worker.join(&rel), &content).unwrap();
        expected.push((rel, content));
    }
    for i in 1..=5 {
        let rel = format!("new_module_{i}.rs");
        let content = format!("pub const ADDED_{i}: &str = \"uncommitted-{i}\";\n");
        std::fs::write(repo.worker.join(&rel), &content).unwrap();
        expected.push((rel, content));
    }
    expected
}

fn assert_workspace_files_intact(workspace: &Path, expected: &[(String, String)]) {
    for (rel, content) in expected {
        let actual = std::fs::read_to_string(workspace.join(rel))
            .unwrap_or_else(|err| panic!("expected workspace file {rel} to exist: {err}"));
        assert_eq!(&actual, content, "workspace file {rel} content mismatch");
    }
}

/// Completion hands a nudge it queued to a delivery task, so the pane write
/// lands shortly after the fan-out that caused it rather than inside it.
async fn wait_for_pane_writes(runner: &tmux_stub::RecordingPaneRunner, expected: usize, what: &str) {
    for _ in 0..2000 {
        if runner.text_writes().len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(runner.text_writes().len(), expected, "{what}");
}

fn assert_execution_live(server_state: &ServerState, run_id: &str, what: &str) {
    let status = server_state.work_db.get_execution(run_id).unwrap().status;
    assert!(status.is_live(), "{what}: execution is {status:?}");
}

/// A nudge still buffered in the CLI's input queue when an interrupting probe
/// displaces it settles `Unconfirmed`. The ladder must read that as a
/// displacement, however often it happens, not as a failed delivery.
#[tokio::test(start_paused = true)]
async fn displaced_buffered_nudges_are_not_charged_as_delivery_failures() {
    let (server_state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
        pr_detector: Some(no_pr_detector()),
        ..Default::default()
    });
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &server_state.work_db,
        "displaced-buffered-nudge-product",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(
        &server_state.work_db,
        product.id.clone(),
        "Implement feature while being redirected",
    );
    let run_id = server_state
        .work_db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .explicit_start(true)
                .build(),
        )
        .unwrap()
        .id;
    let workspace = tempfile::tempdir().unwrap();
    server_state
        .work_db
        .start_execution_run(
            &run_id,
            "worker-5",
            "mono",
            "lease-1",
            "ws-1",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    register_idle_worker(&server_state, &run_id, 5);
    let runner = install_live_tmux_delivery(&server_state, &run_id, 5, "boss-5");
    server_state.set_tmux_override_for_test(tmux_stub::tmux_with_runner(runner));

    let first_stop = server_state.completion_handler.on_stop(&run_id).await;
    assert!(matches!(first_stop, StopOutcome::AwaitingInput), "{first_stop:?}");
    dispatch_probe_on_stop(&server_state, &completed_stop(&run_id)).await;

    // One round more than the delivery-failure limit.
    for round in 1..=4 {
        for _ in 0..200 {
            if server_state.in_flight_probe_id(&run_id).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let nudge = server_state.in_flight_probe_id(&run_id).expect("nudge written");
        server_state.set_probe_lifecycle(&nudge, ProbeDeliveryState::Buffered);

        let urgent = server_state.queue_probe_resolving_worker_signal(run_id.clone(), "redirect".into(), false, true);
        server_state
            .try_reserve_specific_probe_for_delivery(&run_id, &urgent, None, 0)
            .expect("an interrupting probe displaces a buffered nudge");
        assert_eq!(
            server_state.settle_interrupted_probe_reply(&run_id, &urgent),
            std::slice::from_ref(&nudge)
        );
        assert_eq!(
            server_state.probe_lifecycle_state(&nudge),
            Some(ProbeDeliveryState::Unconfirmed),
        );
        // The redirecting probe's own turn completes.
        server_state.set_probe_lifecycle(&urgent, ProbeDeliveryState::Replied);
        server_state.take_in_flight_probe(&run_id);

        let outcome = server_state.completion_handler.recheck_background_nudge(&run_id).await;
        assert!(
            matches!(outcome, Some(StopOutcome::AwaitingInput)),
            "round {round}: expected the nudge to be re-delivered, got {outcome:?}",
        );
        assert_execution_live(&server_state, &run_id, &format!("round {round}"));
    }
}

/// When the interrupted turn's own `Stop` reaches the engine, relative to the
/// interrupting probe being written into the pane.
#[derive(Clone, Copy, Debug)]
enum InterruptedStop {
    /// Before the write: the `Stop` is what tells the engine the turn ended.
    BeforeProbeWrite,
    /// After it: the engine already knew the turn had ended, so the probe was
    /// in the pane, still unconfirmed, when the interrupted turn's `Stop`
    /// arrived. This is the order the incident ran in, and the one in which
    /// that `Stop` can be mistaken for the end of the probe's own turn.
    AfterProbeWrite,
    /// No interrupt Stop; submission arrives after the handler responds.
    NoBoundaryLatePrompt,
}

/// Spawn a task that plays the worker's side of one interrupting probe through
/// the real `dispatch_worker_event_fanout` path: waits for the `Escape`
/// keystroke, ends the interrupted turn, and emits `UserPromptSubmit` for the
/// probe text once it is written. `stop` picks which side of that write the
/// interrupted turn's `Stop(Interrupted)` fans out on.
fn drive_interrupt_and_prompt_through_fanout(
    server_state: &Arc<ServerState>,
    runner: &Arc<tmux_stub::RecordingPaneRunner>,
    run_id: &str,
    expected_escapes: usize,
    expected_writes: usize,
    stop: InterruptedStop,
    late_prompt_release: Option<tokio::sync::oneshot::Receiver<()>>,
) -> tokio::task::JoinHandle<()> {
    let server_state = server_state.clone();
    let runner = runner.clone();
    let run_id = run_id.to_owned();
    tokio::spawn(async move {
        for _ in 0..4000 {
            if runner.escape_presses() >= expected_escapes {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            runner.escape_presses() >= expected_escapes,
            "expected at least {expected_escapes} Escape presses, got {}",
            runner.escape_presses()
        );
        let stop_event = interrupted_stop(&run_id);
        match stop {
            InterruptedStop::BeforeProbeWrite => {
                dispatch_worker_event_fanout(&server_state, &stop_event).await;
            }
            // Only the live state learns the turn ended, which is all the
            // interrupting delivery waits for before it writes.
            InterruptedStop::AfterProbeWrite | InterruptedStop::NoBoundaryLatePrompt => {
                server_state.live_worker_states.apply_event(SLOT, &stop_event.event);
            }
        }

        for _ in 0..4000 {
            if runner.text_writes().len() >= expected_writes {
                if matches!(stop, InterruptedStop::AfterProbeWrite) {
                    dispatch_worker_event_fanout(&server_state, &stop_event).await;
                }
                if matches!(stop, InterruptedStop::NoBoundaryLatePrompt) {
                    late_prompt_release
                        .expect("NoBoundaryLatePrompt requires a release signal")
                        .await
                        .expect("handler must release late prompt after responding");
                }
                let prompt = runner.text_writes()[expected_writes - 1].clone();
                dispatch_worker_event_fanout(&server_state, &prompt_submit(&run_id, prompt)).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "expected {expected_writes} pane writes after interrupt, got {}",
            runner.text_writes().len()
        );
    })
}

/// End-to-end reproduction of the 2026-12-03 Codex sequence:
/// 1. Live Codex worker actively building (`PreToolUse` `bazel build`) with 10
///    uncommitted modified/added files in its workspace receives multiple
///    `UpdateWorkItem` description edits — buffered without pressing `Escape`.
/// 2. Worker stops without a PR yet, receives an auto-nudge, and then 4
///    successive interrupting probes cut short the nudge-carrying reply turns
///    with interrupted Stops routed through `dispatch_worker_event_fanout`,
///    including a driver that emits no interrupt Stop and confirms its write late.
/// 3. Asserts zero spurious auto-nudges on engine interrupt `Stop`s, zero
///    delivery-failure strikes, no execution failure, all 10 uncommitted files
///    preserved in place, and the displaced auto-nudge re-delivered after the
///    final probe turn completes.
#[tokio::test(start_paused = true)]
async fn task_update_edits_and_interrupting_probes_reproduce_incident_without_failing_or_losing_work() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = JjRepo::new(repo_dir.path());
    let expected_files = seed_ten_uncommitted_workspace_files(&repo);

    let (server_state, _dir) = test_server_state_with_fakes_and_pr_detector(no_pr_detector(), None);
    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &server_state.work_db,
        "codex-probe-product",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(
        &server_state.work_db,
        product.id.clone(),
        "Build macOS view",
    );
    server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', driver = 'codex', description = 'initial brief' WHERE id = ?1",
            rusqlite::params![chore.id],
        )
        .unwrap();
    let execution = server_state
        .work_db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    let run_id = execution.id.clone();
    server_state
        .work_db
        .start_execution_run(
            &run_id,
            "worker-4",
            "mono",
            "lease-825",
            "mono-agent-825",
            repo.worker.to_str().unwrap(),
        )
        .unwrap();
    server_state
        .work_db
        .record_execution_launch_config(&run_id, "codex", "gpt-5-codex", None)
        .unwrap();
    let (_transcript_dir, transcript) = super::probe_delivery::attach_transcript(&server_state, &run_id, "");
    register_building_worker(&server_state, &run_id, SLOT, &chore.id, "Build macOS view");
    let runner = install_live_tmux_delivery(&server_state, &run_id, SLOT, "boss-4");
    server_state.set_tmux_override_for_test(tmux_stub::tmux_with_runner(runner.clone()));

    // Phase 1: Description edits via `handle_update_work_item` while the worker
    // is mid-`bazel build` must buffer/queue without sending `Escape`.
    for edit in 1..=2 {
        let sink = make_session_sink();
        work_items::handle_update_work_item(
            dispatch_for(&server_state, &sink),
            FrontendRequest::UpdateWorkItem {
                id: chore.id.clone(),
                patch: Box::new(WorkItemPatch {
                    description: Some(format!("updated brief revision {edit}")),
                    ..Default::default()
                }),
            },
        )
        .await;
        let _ = sole_response(&sink).await;
    }
    // Let the spawned fire-and-forget `deliver_task_update_notice` tasks settle.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(
        runner.escape_presses(),
        0,
        "editing a live task's description must never send Escape to abort an in-flight build",
    );
    assert_eq!(
        server_state.live_worker_states.get(SLOT).unwrap().activity,
        WorkerActivity::Working,
        "worker remains mid-turn while buffered task-update notice waits for the tool boundary",
    );
    assert_eq!(
        runner.text_writes().len(),
        1,
        "consecutive edits fold into one task-update notice buffered into the composer",
    );
    assert!(
        runner.text_writes()[0].contains("updated brief revision 2"),
        "folded notice must carry the latest revision: {:?}",
        runner.text_writes()[0],
    );
    assert_eq!(server_state.pending_probe_count(&run_id), 0);

    // The CLI submits the buffered task update before its reply boundary.
    dispatch_worker_event_fanout(&server_state, &prompt_submit(&run_id, runner.text_writes()[0].clone())).await;

    // Boundary consumes the buffered task-update turn, then completion queues
    // auto-nudge #1 (`PROBE_NO_PR`) and injects it into the parked pane.
    dispatch_worker_event_fanout(&server_state, &completed_stop(&run_id)).await;
    wait_for_pane_writes(&runner, 2, "auto-nudge #1 written into parked pane").await;
    let first_nudge_paste = runner.text_writes()[1].clone();
    assert!(
        first_nudge_paste.contains(PROBE_NO_PR.lines().next().unwrap()),
        "expected auto-nudge text, got: {first_nudge_paste}",
    );
    let mut active_nudge_probe_id = server_state
        .in_flight_probe_id(&run_id)
        .expect("auto-nudge #1 must hold in_flight_probes");
    dispatch_worker_event_fanout(&server_state, &prompt_submit(&run_id, first_nudge_paste)).await;
    assert_eq!(
        server_state.probe_lifecycle_state(&active_nudge_probe_id),
        Some(ProbeDeliveryState::Consumed),
        "auto-nudge #1 turn is now actively running",
    );

    // Phase 2: Four consecutive interrupting probes (`interrupt: true`, past
    // `DEFAULT_MAX_UNPRODUCTIVE_NUDGES = 3`) cut short the active nudge-carrying
    // turns, with every `Stop(Interrupted)` routed through `dispatch_worker_event_fanout`
    // on one side or the other of the probe's own write.
    for round in 1..=4usize {
        // A real partial answer exists before Escape; the interrupted Stop
        // must not commit it as a completed nudge reply.
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            writeln!(file, "{}", serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Still building the change."}]}})).unwrap();
        }
        let writes_before = runner.text_writes().len();
        let escapes_before = runner.escape_presses();
        // Exercise both Stop orderings, then no Stop and late submission.
        let stop = if round == 4 {
            InterruptedStop::NoBoundaryLatePrompt
        } else if round % 2 == 1 {
            InterruptedStop::AfterProbeWrite
        } else {
            InterruptedStop::BeforeProbeWrite
        };
        let (late_prompt_tx, late_prompt_rx) = if matches!(stop, InterruptedStop::NoBoundaryLatePrompt) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let driver_task = drive_interrupt_and_prompt_through_fanout(
            &server_state,
            &runner,
            &run_id,
            escapes_before + 1,
            writes_before + 1,
            stop,
            late_prompt_rx,
        );

        let sink = make_session_sink();
        executions::handle_probe_run(
            dispatch_for(&server_state, &sink),
            FrontendRequest::ProbeRun {
                run_id: run_id.clone(),
                text: format!("[task-update] interrupting probe round {round}"),
                urgent: false,
                interrupt: true,
            },
        )
        .await;
        let response = sole_response(&sink).await;
        if let Some(tx) = late_prompt_tx {
            let _ = tx.send(());
        }
        driver_task.await.unwrap();

        let probe_id = match response {
            FrontendEvent::ProbeDelivered { probe_id, state, .. } => {
                let expected = if matches!(stop, InterruptedStop::NoBoundaryLatePrompt) {
                    ProbeDeliveryState::Injected
                } else {
                    ProbeDeliveryState::Consumed
                };
                assert_eq!(state, expected, "round {round}: probe state");
                assert_eq!(
                    server_state.probe_lifecycle_state(&probe_id),
                    Some(ProbeDeliveryState::Consumed),
                    "round {round}: probe confirmed after driver prompt",
                );
                probe_id
            }
            other => panic!("round {round}: expected ProbeDelivered, got {other:?}"),
        };

        // (1) The engine's own `Stop(Interrupted)` must NOT have stolen `probe_id`
        // or queued a spurious `"produce a PR"` auto-nudge!
        assert_eq!(
            server_state.in_flight_probe_id(&run_id).as_deref(),
            Some(probe_id.as_str()),
            "round {round} ({stop:?}): interrupting probe must still own in_flight_probes after Stop(Interrupted)",
        );
        assert_eq!(
            server_state.pending_probe_count(&run_id),
            0,
            "round {round} ({stop:?}): Stop(Interrupted) must defer finalization rather than queueing a spurious nudge",
        );
        assert_eq!(
            runner.text_writes().len(),
            writes_before + 1,
            "round {round}: only the interrupting probe itself was written, no concurrent spurious nudge",
        );

        // (2) The displaced nudge must record `displaced_by_probe`, and the
        // execution must stay live with all 10 uncommitted files intact.
        let displaced_record = server_state.probe_record(&active_nudge_probe_id).unwrap();
        assert_eq!(displaced_record.state, ProbeDeliveryState::Orphaned);
        assert_eq!(
            displaced_record.displaced_by_probe.as_deref(),
            Some(probe_id.as_str()),
            "round {round}: displaced nudge must record displacing probe id",
        );
        assert_execution_live(
            &server_state,
            &run_id,
            &format!("round {round}: engine-initiated probe displacement must never fail the execution"),
        );
        assert_workspace_files_intact(&repo.worker, &expected_files);

        // (3) The probe's turn runs for a while and then completes. That
        // boundary settles the displaced nudge with no delivery failure and
        // re-delivers it into the parked pane.
        tokio::time::sleep(Duration::from_secs(15)).await;
        let writes_before_stop = runner.text_writes().len();
        dispatch_worker_event_fanout(&server_state, &completed_stop(&run_id)).await;
        assert_execution_live(
            &server_state,
            &run_id,
            &format!("round {round}: the probe turn completing must not fail the execution"),
        );
        wait_for_pane_writes(
            &runner,
            writes_before_stop + 1,
            &format!("round {round}: displaced auto-nudge must be re-delivered after the probe turn completes"),
        )
        .await;
        let redelivered_paste = runner.text_writes().last().unwrap().clone();
        assert!(
            redelivered_paste.contains(PROBE_NO_PR.lines().next().unwrap()),
            "round {round}: re-delivered text must be the auto-nudge, got: {redelivered_paste}",
        );
        let next_nudge_id = server_state
            .in_flight_probe_id(&run_id)
            .expect("re-delivered nudge must hold in_flight_probes");
        assert_ne!(next_nudge_id, active_nudge_probe_id);
        active_nudge_probe_id = next_nudge_id;
        dispatch_worker_event_fanout(&server_state, &prompt_submit(&run_id, redelivered_paste)).await;
        assert_eq!(
            server_state.probe_lifecycle_state(&active_nudge_probe_id),
            Some(ProbeDeliveryState::Consumed),
            "round {round}: re-delivered auto-nudge turn started",
        );
    }

    // Final verification: after 4 full displacement cycles, the execution is
    // still live, no nudge-breaker failure attention exists, the final
    // re-delivered nudge was consumed by the worker, and every uncommitted file
    // in `repo.worker` is intact.
    assert_execution_live(&server_state, &run_id, "after four displacement cycles");
    let attentions = server_state.work_db.list_attention_items(&run_id).unwrap();
    assert!(
        !attentions.iter().any(|item| item.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "displaced nudges must never file a nudge-breaker failure attention: {attentions:?}",
    );
    assert_workspace_files_intact(&repo.worker, &expected_files);
}

struct ResettingCubeClient {
    worker_workspace: PathBuf,
    reset_releases: StdMutex<Vec<String>>,
}

boss_execution_contracts::stub_cube_client! { ResettingCubeClient {
    async fn ensure_repo(&self, _origin: &str) -> Result<CubeRepoHandle> {
        Ok(CubeRepoHandle { repo_id: "mono".to_owned() })
    }
    async fn goto_workspace(&self, _workspace_path: &Path, _pr: u64) -> Result<()> {
        Ok(())
    }
    async fn release_workspace(&self, lease_id: &str) -> Result<()> {
        self.reset_releases.lock().unwrap().push(format!("plain:{lease_id}"));
        Ok(())
    }
    async fn release_workspace_with_reset(&self, lease_id: &str) -> Result<()> {
        // Mirror `cube workspace release --force-reset`: reset the originating
        // working copy back onto `main@origin`, wiping uncommitted files there
        // so only `preserved/<execution>` in the shared jj store can restore them.
        JjRepo::run(&self.worker_workspace, &["new", "main@origin"]);
        self.reset_releases.lock().unwrap().push(format!("reset:{lease_id}"));
        Ok(())
    }
} }

/// When auto-nudge delivery genuinely fails 3 times in a row against a parked,
/// non-progressing worker, teardown preserves all uncommitted modified and
/// newly added workspace files into `preserved/<execution>` before resetting
/// and releasing the cube workspace lease, and restarting the work item
/// restages all of those files into the successor execution's workspace rather
/// than starting from scratch.
#[tokio::test]
async fn delivery_failure_preserves_uncommitted_workspace_work_and_resumes_on_restart() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = JjRepo::new(repo_dir.path());
    let expected_files = seed_ten_uncommitted_workspace_files(&repo);

    let cube = Arc::new(ResettingCubeClient {
        worker_workspace: repo.worker.clone(),
        reset_releases: StdMutex::new(Vec::new()),
    });
    let (server_state, _dir) = test_server_state_with_overrides(ServerStateOverrides {
        cube_client: Some(cube.clone()),
        execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
        pr_detector: Some(no_pr_detector()),
        ..Default::default()
    });

    let product = boss_engine_runtime::test_support::create_test_product_with_repo(
        &server_state.work_db,
        "preserve-delivery-failure-product",
        Some("git@github.com:spinyfin/mono.git"),
    );
    let chore = boss_engine_runtime::test_support::create_test_chore_manual(
        &server_state.work_db,
        product.id.clone(),
        "Implement feature before delivery failure",
    );
    let execution = server_state
        .work_db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    let run_id = execution.id.clone();
    server_state
        .work_db
        .start_execution_run(
            &run_id,
            "worker-5",
            "mono",
            "lease-fail-1",
            "ws-fail-1",
            repo.worker.to_str().unwrap(),
        )
        .unwrap();
    server_state
        .work_db
        .record_execution_launch_config(&run_id, "codex", "gpt-5-codex", None)
        .unwrap();
    let bookmark_record = boss_engine_recovery_fixtures::create(&LocalJj, &repo.worker, &run_id, "local")
        .await
        .unwrap();
    server_state
        .work_db
        .record_execution_bookmark(&bookmark_record)
        .unwrap();

    register_idle_worker(&server_state, &run_id, 5);
    let runner = install_live_tmux_delivery(&server_state, &run_id, 5, "boss-5");
    server_state.set_tmux_override_for_test(tmux_stub::tmux_with_runner(runner));

    // Worker stops parked without a PR: nudge 1 is queued and written into the pane.
    let first_stop = server_state.completion_handler.on_stop(&run_id).await;
    assert!(
        matches!(first_stop, StopOutcome::AwaitingInput),
        "a parked worker without a PR is nudged, got {first_stop:?}",
    );
    assert_eq!(
        dispatch_probe_on_stop(&server_state, &completed_stop(&run_id)).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
    );

    // Three consecutive genuine parked delivery failures (`Unconfirmed`).
    let mut final_outcome = None;
    for attempt in 1..=3 {
        let in_flight_id = server_state
            .in_flight_probe_id(&run_id)
            .unwrap_or_else(|| panic!("attempt {attempt}: expected parked nudge in flight"));
        assert!(server_state.settle_awaiting_probe(
            &run_id,
            &in_flight_id,
            false,
            "written into the parked pane and Return pressed again twice, but the driver never started a turn".into(),
        ));
        final_outcome = server_state.completion_handler.recheck_background_nudge(&run_id).await;
        if attempt < 3 {
            assert!(
                matches!(final_outcome, Some(StopOutcome::AwaitingInput)),
                "attempt {attempt}: expected replacement nudge, got {final_outcome:?}",
            );
            // Let `deliver_queued_probes_now` inject the replacement nudge into the parked pane.
            for _ in 0..200 {
                if server_state.in_flight_probe_id(&run_id).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                server_state.in_flight_probe_id(&run_id).is_some(),
                "attempt {attempt}: replacement nudge must be written",
            );
        }
    }

    let Some(StopOutcome::NudgeBreakerParked { reason }) = final_outcome else {
        panic!("expected NudgeBreakerParked after 3 genuine delivery failures, got {final_outcome:?}");
    };
    assert!(
        reason.contains("auto-nudge delivery failed 3 times in a row"),
        "{reason}"
    );
    assert_eq!(
        server_state.work_db.get_execution(&run_id).unwrap().status,
        ExecutionStatus::Failed,
    );
    assert_eq!(
        cube.reset_releases.lock().unwrap().as_slice(),
        ["reset:lease-fail-1"],
        "successful teardown preservation must release with reset",
    );
    // Originating workspace was reset onto `main@origin`, so uncommitted new files are gone there.
    assert!(
        !repo.worker.join("new_module_1.rs").exists(),
        "originating workspace must have been reset on lease release",
    );
    let preserved_tip = server_state
        .work_db
        .preserved_tip(&run_id)
        .unwrap()
        .expect("teardown must record preserved_tip for uncommitted workspace edits");
    assert!(preserved_tip.count >= 1);

    // Coordinator restarts the failed item ("creating a fresh ready execution"):
    // dispatch recovery must restage all 10 uncommitted files into `repo.replacement`
    // rather than starting from scratch.
    let next_execution = server_state
        .work_db
        .request_execution(RequestExecutionInput::builder().work_item_id(chore.id.clone()).build())
        .unwrap();
    assert_ne!(next_execution.id, run_id);
    assert_eq!(next_execution.status, ExecutionStatus::Ready);

    let replacement_lease = CubeWorkspaceLease {
        workspace_id: "ws-replacement".into(),
        workspace_path: repo.replacement.clone(),
        lease_id: "lease-replacement".into(),
        dirty_verified: None,
    };
    let recovered = server_state
        .execution_coordinator
        .recover_execution_bookmark_for_test(
            &next_execution,
            &replacement_lease,
            &server_state.execution_coordinator.host_adapter(),
            "mono",
            None,
            None,
        )
        .await
        .unwrap()
        .expect("successor execution must recover preserved work from failed delivery attempt");
    assert_eq!(recovered.predecessor, run_id);
    assert!(recovered.has_work, "restaged work must report non-empty commits");
    assert_workspace_files_intact(&repo.replacement, &expected_files);

    let report = server_state
        .work_db
        .execution_restore_report(&next_execution.id)
        .unwrap()
        .expect("restore report must be persisted for the resumed worker prompt");
    let prompt_instructions = boss_execution_runner::execution_bookmark_recovery::recovery_instructions(
        Some(&(recovered.predecessor, recovered.has_work)),
        Some(&report),
    );
    assert!(
        prompt_instructions.contains(&format!("preserved/{run_id}")),
        "resumed worker prompt must cite the restaged preserved pointer: {prompt_instructions}",
    );

    // Confirm the work item itself remained intact and restartable.
    let item = server_state.work_db.get_work_item(&chore.id).unwrap();
    assert!(matches!(item, WorkItem::Chore(_) | WorkItem::Task(_)));
}

/// A turn boundary the live-state reducer refused as out of order is the
/// interrupted turn's late `Stop` only for a run that holds an interrupting
/// claim, and only when the worker emitted it before accepting the probe's
/// prompt. Anything else must stay an ordinary boundary: treating it as
/// pre-probe withholds the completion decision and any probe reply it carries.
#[tokio::test]
async fn out_of_order_boundary_is_pre_probe_only_for_an_interrupting_claim() {
    let (state, _dir) = test_server_state();

    // No claim at all.
    let unclaimed = "run-out-of-order-unclaimed";
    assert!(!state.consume_pre_probe_interrupt_boundary(unclaimed, state.next_fanout_seq(), true, Some(3)));

    // A probe delivered at a boundary, awaiting its reply: not interrupting.
    let boundary_run = "run-out-of-order-boundary".to_owned();
    let boundary_probe = state.queue_probe(boundary_run.clone(), "status?".into(), false);
    state.try_reserve_probe_for_delivery(&boundary_run, None, 0).unwrap();
    state.set_probe_lifecycle(&boundary_probe, ProbeDeliveryState::Consumed);
    assert!(!state.consume_pre_probe_interrupt_boundary(&boundary_run, state.next_fanout_seq(), true, Some(3)));

    // An interrupting probe whose prompt the worker accepted (ingress 10)
    // before the engine applied the interrupted turn's `Stop` (ingress 9).
    let run = "run-out-of-order-interrupting".to_owned();
    let probe = state.queue_probe(run.clone(), "re-read the task".into(), false);
    state
        .try_reserve_specific_probe_for_delivery(&run, &probe, None, 0)
        .unwrap();
    state.mark_in_flight_probe_interrupting(&run, &probe);
    state.begin_post_interrupt_probe_write(&run, &probe);
    state.clear_interrupt_boundary_on_prompt_submit(&run, Some(10));
    assert!(
        !state.consume_pre_probe_interrupt_boundary(&run, state.next_fanout_seq(), false, Some(12)),
        "the own-turn Stop must pass even while writing_after_interrupt is true"
    );
    state.finish_post_interrupt_probe_write(&run, &probe, false);
    assert!(
        state.consume_pre_probe_interrupt_boundary(&run, state.next_fanout_seq(), true, Some(9)),
        "the interrupted turn's late Stop predates the probe's turn",
    );
    assert!(
        state.consume_pre_probe_interrupt_boundary(&run, state.next_fanout_seq(), true, None),
        "a refused boundary with no sequence cannot be shown to follow the probe's prompt",
    );
    assert!(
        !state.consume_pre_probe_interrupt_boundary(&run, state.next_fanout_seq(), true, Some(12)),
        "a boundary emitted after the probe's prompt ends the probe's own turn, even when applied late",
    );
    assert!(
        !state.consume_pre_probe_interrupt_boundary(&run, state.next_fanout_seq(), false, Some(12)),
        "the probe's own in-order boundary is its reply boundary",
    );
    assert_eq!(state.in_flight_probe_id(&run), Some(probe));
}

#[tokio::test(start_paused = true)]
async fn transcript_confirmed_short_reply_finishes_during_interrupt_verification_timeout() {
    let (state, _dir) = test_server_state();
    let run = register_working_worker_with_driver(&state, SLOT, Some("codex"));
    let (_transcript_dir, transcript) = super::probe_delivery::attach_transcript(&state, &run, "");
    let runner = install_live_tmux_delivery(&state, &run, SLOT, "boss-4");
    let driver = {
        let state = state.clone();
        let run = run.clone();
        let runner = runner.clone();
        tokio::spawn(async move {
            while runner.escape_presses() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The driver ends the interrupt without emitting a Stop hook.
            state
                .live_worker_states
                .apply_event(SLOT, &interrupted_stop(&run).event);
            wait_for_pane_writes(&runner, 1, "short reply").await;
            let text = runner.text_writes()[0].clone();
            dispatch_worker_event_fanout(&state, &prompt_submit(&run, String::new())).await;
            std::fs::write(&transcript, format!("{}\n{}\n",
                serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":text}}),
                serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}}))).unwrap();
            dispatch_worker_event_fanout(&state, &completed_stop(&run)).await;
            assert!(
                state.has_in_flight_probe(&run),
                "write verification still owns the reply"
            );
        })
    };
    let sink = make_session_sink();
    executions::handle_probe_run(
        dispatch_for(&state, &sink),
        FrontendRequest::ProbeRun {
            run_id: run.clone(),
            text: "report status".into(),
            urgent: false,
            interrupt: true,
        },
    )
    .await;
    driver.await.unwrap();
    let probe = match sole_response(&sink).await {
        FrontendEvent::ProbeDelivered { probe_id, .. } => probe_id,
        other => panic!("expected probe delivery, got {other:?}"),
    };
    assert_eq!(state.probe_lifecycle_state(&probe), Some(ProbeDeliveryState::Replied));
    assert_ne!(state.in_flight_probe_id(&run).as_deref(), Some(probe.as_str()));
}
