//! The engine's own messages to one worker take turns.
//!
//! The defect these pin: a `[task-update]` notice was written to a busy
//! worker by interrupting whatever turn it was in — including the turn in
//! which it was answering an auto-nudge. The nudge was settled as orphaned,
//! the completion ladder counted an undelivered nudge, and three quick edits
//! to one description failed a healthy worker with "auto-nudge delivery
//! failed 3 times in a row … reply turn interrupted by probe".
//!
//! The incident's worker ran the codex driver. The route is the same for
//! every driver that buffers pane input mid-turn; these use the Claude
//! driver because its turn-start hook carries the submitted prompt, which
//! keeps the confirmation step in the fixture small.

use super::*;

use super::worker_pane_interaction::resume_into_long_tool_call;
use crate::app::probes::{ProbeOrigin, ProbeRequeueOutcome, ServerStateProbeQueuer, TaskUpdateQueued};
use crate::app::task_update_notice::{TaskEdit, TaskSpec};
use boss_engine_completion::nudge_breaker::NudgeBreaker;
use boss_engine_completion::tests::{StubPrDetector, TestHarness};
use boss_engine_completion::{NudgeDelivery, ProbeQueuer, StopOutcome};
use boss_protocol::WorkerEvent;

const SLOT: u8 = 6;
const NAME: &str = "Tidy the importer";

type Runner = Arc<super::tmux_stub::RecordingPaneRunner>;

fn hook(event: WorkerEvent, run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::for_test(event, Some(run_id.to_owned()), None)
}

fn stop(run_id: &str) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    hook(
        WorkerEvent::Stop {
            session_id: "test-sess".into(),
            stop_hook_active: false,
            stop_reason: boss_protocol::StopReason::Completed,
        },
        run_id,
    )
}

/// A description edit: the name is left alone.
fn described(from: &str, to: &str) -> TaskEdit {
    TaskEdit {
        from: TaskSpec::new(NAME, from),
        to: TaskSpec::new(NAME, to),
    }
}

/// What the `UpdateWorkItem` handler does for one edit of an active task:
/// queue the notice in edit order, then give it a delivery opportunity.
async fn edit_task(server: &Arc<ServerState>, run_id: &str, edit: TaskEdit) -> Option<String> {
    let probe_id = server.queue_task_update_notice(run_id, edit)?;
    server.deliver_task_update_notice(run_id, &probe_id).await;
    Some(probe_id)
}

/// Every piece of prompt text written into the pane, in order, by either
/// route tmux delivery uses: a pasted buffer for multi-line text, literal
/// `send-keys -l` chunks for a single line.
fn writes(runner: &Runner) -> Vec<String> {
    let mut pasted = runner.stdin().into_iter();
    let mut written = Vec::new();
    let mut typing: Option<String> = None;
    for call in runner.calls() {
        let has = |arg: &str| call.iter().any(|candidate| candidate == arg);
        if has("load-buffer") {
            written.extend(typing.take());
            let bytes = pasted.next().expect("every load-buffer call records its stdin");
            written.push(String::from_utf8_lossy(&bytes).into_owned());
        } else if has("send-keys") && has("-l") {
            let chunk = call
                .iter()
                .position(|arg| arg == "--")
                .and_then(|separator| call.get(separator + 1))
                .expect("a literal send-keys carries its text after `--`");
            typing.get_or_insert_with(String::new).push_str(chunk);
        } else if has("send-keys") {
            // Return, Escape: whatever was being typed is complete.
            written.extend(typing.take());
        }
    }
    written.extend(typing);
    written
}

fn task_update_writes(runner: &Runner) -> Vec<String> {
    writes(runner)
        .into_iter()
        .filter(|text| text.contains("[task-update]"))
        .collect()
}

/// The worker's CLI takes the most recent pane write as its next prompt and
/// starts a turn on it.
async fn worker_starts_a_turn_on_the_last_write(server: &Arc<ServerState>, runner: &Runner, run_id: &str) {
    let prompt = writes(runner).pop().expect("something must have been written");
    dispatch_live_worker_state(
        server,
        &hook(
            WorkerEvent::UserPromptSubmit {
                session_id: "test-sess".into(),
                prompt,
            },
            run_id,
        ),
    )
    .await;
    assert_eq!(
        server.live_worker_states.get(SLOT).unwrap().activity,
        boss_protocol::WorkerActivity::Working,
        "the worker is now mid-turn, answering what it was just handed",
    );
}

/// The worker reaches a turn boundary: its live state parks, and the probe it
/// was answering (if any) is settled from that boundary. What the event
/// fan-out does ahead of any delivery or completion decision.
async fn worker_stops(server: &Arc<ServerState>, run_id: &str) {
    dispatch_live_worker_state(server, &stop(run_id)).await;
    dispatch_probe_reply_on_stop(server, &stop(run_id)).await;
}

/// The probe was shown to the worker, its reply turn ran to a boundary, and
/// that boundary released the run's delivery slot. (These fixtures attach no
/// transcript, so no reply text is extracted and the record stays `Consumed`
/// rather than moving on to `Replied`; what matters here is that it was not
/// settled `Orphaned` by an interruption.)
fn assert_answered_undisturbed(server: &ServerState, run_id: &str, probe_id: &str) {
    assert_eq!(
        server.probe_lifecycle_state(probe_id),
        Some(ProbeDeliveryState::Consumed),
        "the probe was answered, not orphaned",
    );
    assert_ne!(
        server.in_flight_probe_id(run_id).as_deref(),
        Some(probe_id),
        "the boundary that ended the reply turn released the slot",
    );
}

/// The incident, replayed against the real probe machinery under the real
/// completion ladder: every time the worker is answering an auto-nudge, its
/// description is edited four times in a row. The worker is never
/// interrupted, no nudge is counted as undelivered, and each burst reaches it
/// as one re-read prompt at the boundary that ends the nudge's reply turn.
#[tokio::test(start_paused = true)]
async fn a_burst_of_task_edits_while_a_nudge_is_being_answered_fails_nothing() {
    let (server, _dir) = test_server_state();
    let run_id = register_idle_worker_with_driver(&server, SLOT, Some("claude"));
    let runner = install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");
    let queuer = Arc::new(ServerStateProbeQueuer::default());
    queuer.set_server_state(Arc::downgrade(&server));
    let TestHarness { handler, .. } =
        TestHarness::with_probe_queuer(server.work_db.clone(), StubPrDetector::ok(None), queuer.clone());
    let breaker = Arc::new(NudgeBreaker::new());
    let handler = handler.with_nudge_breaker(breaker.clone());

    // Three rounds: before the fix each one cost a "delivery failure", and
    // the third failed the execution.
    for round in 0..3usize {
        // The worker stops without a PR. The ladder nudges it and the nudge
        // is written on that boundary.
        worker_stops(&server, &run_id).await;
        let outcome = handler.on_stop(&run_id).await;
        assert!(
            matches!(outcome, StopOutcome::AwaitingInput),
            "round {round}: a worker with no PR is nudged, got {outcome:?}",
        );
        assert_eq!(
            dispatch_probe_on_stop(&server, &stop(&run_id)).await,
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
        );
        let nudge = server.in_flight_probe_id(&run_id).expect("the nudge holds the slot");
        worker_starts_a_turn_on_the_last_write(&server, &runner, &run_id).await;
        assert_eq!(server.probe_lifecycle_state(&nudge), Some(ProbeDeliveryState::Consumed));
        let written_before_the_edits = writes(&runner).len();

        // The repo owner adds scope four times while the worker is answering.
        let mut notices = Vec::new();
        for step in 0..4usize {
            let edit = described(
                &format!("round {round} draft {step}"),
                &format!("round {round} draft {}", step + 1),
            );
            notices.push(edit_task(&server, &run_id, edit).await.expect("each edit is queued"));
        }
        notices.dedup();
        assert_eq!(notices.len(), 1, "the four edits share one queued notice");
        assert_eq!(
            runner.escape_presses(),
            0,
            "the nudge's reply turn is never interrupted"
        );
        assert_eq!(
            writes(&runner).len(),
            written_before_the_edits,
            "nothing is written on top of the reply turn",
        );
        assert_eq!(server.pending_probe_count(&run_id), 1);
        assert_eq!(
            server.probe_lifecycle_state(&notices[0]),
            Some(ProbeDeliveryState::Queued)
        );
        assert_eq!(
            server.in_flight_probe_id(&run_id).as_deref(),
            Some(nudge.as_str()),
            "the nudge keeps the slot until the worker finishes answering it",
        );

        // The worker finishes answering the nudge. That boundary settles the
        // nudge as answered and delivers the one notice, which defers the
        // ladder's decision for this boundary (the worker is about to be
        // handed something, so it has not stopped).
        worker_stops(&server, &run_id).await;
        assert_answered_undisturbed(&server, &run_id, &nudge);
        assert!(
            matches!(queuer.nudge_delivery(&run_id), NudgeDelivery::Settled),
            "round {round}: the ladder reads the nudge as delivered: {:?}",
            queuer.nudge_delivery(&run_id),
        );
        assert_eq!(
            dispatch_probe_on_stop(&server, &stop(&run_id)).await,
            ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
        );
        let seen = task_update_writes(&runner);
        assert_eq!(seen.len(), round + 1, "one re-read prompt per burst, got {seen:?}");
        let notice = seen.last().unwrap();
        assert!(
            notice.contains(&format!(
                "- description: \"round {round} draft 0\" → \"round {round} draft 4\""
            )),
            "the notice spans the whole burst, from what the worker last saw to how the task reads \
             now: {notice:?}",
        );
        assert!(!notice.contains("draft 2"), "intermediate drafts are not replayed");
        worker_starts_a_turn_on_the_last_write(&server, &runner, &run_id).await;
        assert_eq!(
            server.probe_lifecycle_state(&notices[0]),
            Some(ProbeDeliveryState::Consumed)
        );

        assert_eq!(breaker.delivery_failures(&run_id), 0, "round {round}");
        assert!(
            !matches!(queuer.nudge_delivery(&run_id), NudgeDelivery::Failed { .. }),
            "round {round}: an answered nudge is not an undelivered one",
        );
        assert!(server.work_db.get_execution(&run_id).unwrap().status.is_live());
    }

    assert_eq!(
        writes(&runner).len(),
        6,
        "three nudges and three notices: {:?}",
        writes(&runner)
    );
    assert_eq!(runner.escape_presses(), 0);
}

/// The reverse: an auto-nudge that finds the worker busy answering a
/// `[task-update]` notice waits for that reply turn instead of cutting it
/// short, and is delivered on the boundary that ends it.
#[tokio::test(start_paused = true)]
async fn an_auto_nudge_waits_for_a_task_update_reply_turn() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, None);
    let runner = install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    // The worker is busy with its own turn, so the notice interrupts it —
    // that is the worker's turn, not a reply to another engine message.
    let parker = super::probe_interrupt::park_once_interrupted(&server, &runner, SLOT);
    let confirmer = super::probe_interrupt::confirm_write_when_it_lands(&server, &runner, &run_id);
    let notice = edit_task(&server, &run_id, described("old scope", "new scope"))
        .await
        .unwrap();
    parker.await.unwrap();
    confirmer.await.unwrap();
    assert_eq!(runner.escape_presses(), 1);
    assert_eq!(task_update_writes(&runner).len(), 1);
    assert_eq!(
        server.probe_lifecycle_state(&notice),
        Some(ProbeDeliveryState::Consumed)
    );

    // Answering the notice sends the worker into a long tool call.
    resume_into_long_tool_call(&server, SLOT);
    let queuer = ServerStateProbeQueuer::default();
    queuer.set_server_state(Arc::downgrade(&server));
    queuer.queue_probe(&run_id, "push your branch");
    queuer.deliver_queued_probes_now(&run_id);
    tokio::time::sleep(Duration::from_secs(30)).await;

    assert_eq!(runner.escape_presses(), 1, "the nudge sends no Escape of its own");
    assert_eq!(writes(&runner).len(), 1, "and writes nothing into the reply turn");
    assert_eq!(
        server.probe_lifecycle_state(&notice),
        Some(ProbeDeliveryState::Consumed),
        "the notice's reply turn is intact",
    );
    assert!(
        matches!(queuer.nudge_delivery(&run_id), NudgeDelivery::Pending { .. }),
        "a nudge waiting its turn is neither delivered nor failed: {:?}",
        queuer.nudge_delivery(&run_id),
    );
    assert_eq!(server.pending_probe_count(&run_id), 1);

    // The reply turn ends; the nudge is next.
    worker_stops(&server, &run_id).await;
    assert_answered_undisturbed(&server, &run_id, &notice);
    assert_eq!(
        dispatch_probe_on_stop(&server, &stop(&run_id)).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
    );
    let written = writes(&runner);
    assert_eq!(written.len(), 2);
    assert!(written[1].contains("push your branch"));
    assert_eq!(runner.escape_presses(), 1);
}

/// The claim itself, below every caller: an engine-originated probe cannot
/// take the slot from a probe the worker is answering, while a probe somebody
/// asked for still can.
#[tokio::test(start_paused = true)]
async fn only_a_requested_probe_displaces_a_submitted_one() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, None);
    install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    // An auto-nudge, submitted and being answered.
    let nudge = server.queue_engine_probe(run_id.clone(), "push your branch".into(), ProbeOrigin::AutoNudge);
    server.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
    server.set_probe_lifecycle(&nudge, ProbeDeliveryState::Consumed);
    server.set_probe_submission(&nudge, true, Some(ProbeResumeEvidence::Confirmed));

    let Some(TaskUpdateQueued::Queued(notice)) =
        server.queue_task_update_probe(&run_id, described("old scope", "new scope"), true)
    else {
        panic!("the first edit queues a notice");
    };
    let another_nudge = server.queue_engine_probe(run_id.clone(), "again".into(), ProbeOrigin::AutoNudge);
    for engine_probe in [&notice, &another_nudge] {
        assert!(
            server
                .try_reserve_specific_probe_for_delivery(&run_id, engine_probe, None, 0)
                .is_none(),
            "an engine message must not take the slot from a reply turn",
        );
        assert_eq!(
            server.probe_lifecycle_state(engine_probe),
            Some(ProbeDeliveryState::Queued)
        );
    }
    assert_eq!(server.in_flight_probe_id(&run_id).as_deref(), Some(nudge.as_str()));

    // The interrupting path reports the wait rather than a failure, and
    // touches nothing.
    let delivery = crate::app::probe_interrupt::deliver_probe_interrupting(&server, &run_id, &notice).await;
    assert_eq!(delivery.state, ProbeDeliveryState::Queued);
    assert_eq!(delivery.interrupt, boss_protocol::ProbeInterruptOutcome::NotAttempted);
    assert_eq!(server.probe_lifecycle_state(&nudge), Some(ProbeDeliveryState::Consumed));

    // An explicitly requested interrupting probe is a deliberate preemption and may still
    // claim the slot from a submitted probe.
    let requested = server.queue_probe(run_id.clone(), "stop and look at this".into(), false);
    assert!(
        server
            .try_reserve_specific_probe_for_delivery(&run_id, &requested, None, 0)
            .is_some(),
    );
}

/// Edits fold into the one waiting notice, in order, and an edit that puts
/// the task back as the worker last saw it withdraws the notice altogether.
#[tokio::test(start_paused = true)]
async fn waiting_task_update_notices_are_coalesced() {
    let (server, _dir) = test_server_state();
    // Mid-turn on a driver that takes no pane input until its boundary, so
    // the notice has nowhere to go yet.
    let run_id = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    let runner = install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let first = edit_task(&server, &run_id, described("a", "b")).await.unwrap();
    let second = edit_task(
        &server,
        &run_id,
        TaskEdit {
            from: TaskSpec::new(NAME, "b"),
            to: TaskSpec::new("Tidy the exporter", "c"),
        },
    )
    .await
    .unwrap();
    assert_eq!(first, second, "the second edit is folded into the waiting notice");
    assert_eq!(server.pending_probe_count(&run_id), 1);
    assert!(!runner.wrote_text());

    let queued = server.pop_pending_probe(&run_id).unwrap();
    assert!(queued.text.contains("- description: \"a\" → \"c\""), "{}", queued.text);
    assert!(
        queued
            .text
            .contains(&format!("- name: \"{NAME}\" → \"Tidy the exporter\"")),
        "{}",
        queued.text
    );
    assert_eq!(queued.text.matches("[task-update]").count(), 1);

    // An older edit put back behind a newer one keeps the order: it supplies
    // where the worker started, the waiting notice where the task ended up.
    let newer = edit_task(&server, &run_id, described("m", "n")).await.unwrap();
    assert_eq!(
        server.queue_task_update_probe(&run_id, described("k", "m"), false),
        Some(TaskUpdateQueued::Folded(newer.clone())),
    );
    let queued = server.pop_pending_probe(&run_id).unwrap();
    assert!(queued.text.contains("- description: \"k\" → \"n\""), "{}", queued.text);

    // Reverting before the worker heard about it leaves nothing to say.
    let waiting = edit_task(&server, &run_id, described("x", "y")).await.unwrap();
    assert_eq!(edit_task(&server, &run_id, described("y", "x")).await, None);
    assert_eq!(server.pending_probe_count(&run_id), 0);
    assert_eq!(
        server.probe_lifecycle_state(&waiting),
        Some(ProbeDeliveryState::Dropped)
    );

    // An edit that changes nothing queues nothing, and neither does one for
    // a run with no pane.
    assert_eq!(edit_task(&server, &run_id, described("same", "same")).await, None);
    assert_eq!(edit_task(&server, "no-such-run", described("a", "b")).await, None);
    assert_eq!(server.pending_probe_count("no-such-run"), 0);
}

/// A claimed notice that goes back on the queue after a declined write is
/// merged with the edit queued while it was claimed, so a later edit still
/// leaves one notice ending at the latest description.
#[tokio::test(start_paused = true)]
async fn a_returned_notice_merges_with_the_one_queued_meanwhile() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let Some(TaskUpdateQueued::Queued(first)) = server.queue_task_update_probe(&run_id, described("a", "b"), true)
    else {
        panic!("the first edit queues a notice");
    };
    let claimed = server.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
    assert_eq!(claimed.probe_id, first);
    // An edit arrives while the notice is claimed, then the write is declined.
    let Some(TaskUpdateQueued::Queued(second)) = server.queue_task_update_probe(&run_id, described("b", "c"), true)
    else {
        panic!("nothing is waiting, so the edit queues a notice");
    };
    assert_eq!(
        server.release_probe_reservation(&run_id, claimed).outcome,
        ProbeRequeueOutcome::Requeued
    );
    assert_eq!(server.pending_probe_count(&run_id), 1);
    assert_eq!(server.probe_lifecycle_state(&second), Some(ProbeDeliveryState::Dropped));

    // A third edit folds into the one notice.
    assert!(
        server
            .queue_task_update_probe(&run_id, described("c", "d"), true)
            .is_some()
    );
    assert_eq!(server.pending_probe_count(&run_id), 1);
    let queued = server.pop_pending_probe(&run_id).unwrap();
    assert_eq!(queued.probe_id, first);
    assert!(queued.text.contains("- description: \"a\" → \"d\""), "{}", queued.text);
    assert_eq!(queued.text.matches("[task-update]").count(), 1);
}

/// Queue A→B, claim it, queue B→A while claimed, release: the edits cancel
/// out, the queue is empty, and both records are Dropped — not "requeued".
#[test]
fn cancelling_edits_on_release_withdraws_both_notices() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let Some(TaskUpdateQueued::Queued(first)) = server.queue_task_update_probe(&run_id, described("a", "b"), true)
    else {
        panic!("the first edit queues a notice");
    };
    let claimed = server.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
    let Some(TaskUpdateQueued::Queued(second)) = server.queue_task_update_probe(&run_id, described("b", "a"), true)
    else {
        panic!("nothing is waiting, so the reverting edit queues a notice");
    };
    let released = server.release_probe_reservation(&run_id, claimed);
    assert_eq!(released.outcome, ProbeRequeueOutcome::Withdrawn);
    assert_eq!(server.pending_probe_count(&run_id), 0);
    assert_eq!(server.probe_lifecycle_state(&first), Some(ProbeDeliveryState::Dropped));
    assert_eq!(server.probe_lifecycle_state(&second), Some(ProbeDeliveryState::Dropped));
}

/// A dispatcher that tries to claim during release cannot take the waiting
/// notice on its own: the claim is still held until the merge finishes. A
/// second declined write then cancels against the merged notice, not against
/// a stale older one queued behind it.
#[test]
fn releasing_a_claim_merges_before_a_dispatcher_can_claim_the_waiting_notice() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let Some(TaskUpdateQueued::Queued(first)) = server.queue_task_update_probe(&run_id, described("a", "b"), true)
    else {
        panic!("the first edit queues a notice");
    };
    let claimed = server.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
    let Some(TaskUpdateQueued::Queued(second)) = server.queue_task_update_probe(&run_id, described("b", "c"), true)
    else {
        panic!("nothing is waiting, so the later edit queues a notice");
    };

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let dispatcher = {
        let server = std::sync::Arc::clone(&server);
        let run_id = run_id.clone();
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            loop {
                if let Some(probe) = server.try_reserve_probe_for_delivery(&run_id, None, 0) {
                    return Some(probe);
                }
                if stop.load(Ordering::SeqCst) {
                    return None;
                }
                std::thread::yield_now();
            }
        })
    };

    let released = server.release_probe_reservation(&run_id, claimed);
    assert_eq!(released.outcome, ProbeRequeueOutcome::Requeued);
    stop.store(true, Ordering::SeqCst);
    let raced = dispatcher.join().expect("dispatcher thread");

    assert_eq!(
        server.probe_lifecycle_state(&second),
        Some(ProbeDeliveryState::Dropped),
        "the waiting notice must be folded, not claimed on its own",
    );

    let merged = match raced {
        Some(probe) => {
            assert_eq!(
                probe.probe_id, first,
                "a dispatcher that lands during release claims the merged notice"
            );
            probe
        }
        None => server
            .try_reserve_probe_for_delivery(&run_id, None, 0)
            .expect("the merged notice is still claimable"),
    };
    assert_eq!(merged.probe_id, first);
    assert!(merged.text.contains("- description: \"a\" → \"c\""), "{}", merged.text);

    let Some(TaskUpdateQueued::Queued(third)) = server.queue_task_update_probe(&run_id, described("c", "a"), true)
    else {
        panic!("nothing is waiting while the merged notice is claimed");
    };
    let second_release = server.release_probe_reservation(&run_id, merged);
    assert_eq!(second_release.outcome, ProbeRequeueOutcome::Withdrawn);
    assert_eq!(server.pending_probe_count(&run_id), 0);
    assert_eq!(server.probe_lifecycle_state(&first), Some(ProbeDeliveryState::Dropped));
    assert_eq!(server.probe_lifecycle_state(&third), Some(ProbeDeliveryState::Dropped));
}

/// The interrupting declined-write path reports Dropped when the returning
/// notice cancels out, not Queued/"re-queued".
#[tokio::test(start_paused = true)]
async fn a_declined_write_that_cancels_out_reports_dropped() {
    use crate::app::probe_interrupt::requeue_after_write_declined;
    use boss_protocol::ProbeInterruptOutcome;

    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, Some("grok"));
    install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let Some(TaskUpdateQueued::Queued(_)) = server.queue_task_update_probe(&run_id, described("a", "b"), true) else {
        panic!("the first edit queues a notice");
    };
    let claimed = server.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
    assert!(
        server
            .queue_task_update_probe(&run_id, described("b", "a"), true)
            .is_some()
    );
    let outcome = requeue_after_write_declined(
        &server,
        &run_id,
        claimed,
        ProbeInterruptOutcome::Interrupted,
        1,
        "write declined",
    )
    .await;
    assert_eq!(outcome.state, ProbeDeliveryState::Dropped);
    assert_eq!(server.pending_probe_count(&run_id), 0);
}

/// With nothing in flight, an engine message still takes its turn: a nudge
/// cannot be delivered ahead of a notice queued before it.
#[tokio::test(start_paused = true)]
async fn an_engine_message_does_not_overtake_an_earlier_one() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, None);
    install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let Some(TaskUpdateQueued::Queued(notice)) = server.queue_task_update_probe(&run_id, described("a", "b"), true)
    else {
        panic!("the edit queues a notice");
    };
    let nudge = server.queue_engine_probe(run_id.clone(), "push your branch".into(), ProbeOrigin::AutoNudge);
    assert!(
        server
            .try_reserve_specific_probe_for_delivery(&run_id, &nudge, None, 0)
            .is_none(),
        "the nudge must wait for the earlier notice",
    );
    assert_eq!(server.probe_lifecycle_state(&nudge), Some(ProbeDeliveryState::Queued));
    let claimed = server
        .try_reserve_specific_probe_for_delivery(&run_id, &notice, None, 0)
        .expect("the earliest engine message is eligible");
    assert_eq!(claimed.probe_id, notice);
}

/// A worker that cannot be interrupted (a long tool call that ignores
/// Escape) is still told about the edit: the failed attempt is recorded as
/// failed, and the notice goes back on the queue for the worker's boundary.
#[tokio::test(start_paused = true)]
async fn a_notice_that_could_not_interrupt_is_delivered_at_the_next_boundary() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, None);
    let runner = install_live_tmux_delivery(&server, &run_id, SLOT, "boss-6");

    let attempted = edit_task(&server, &run_id, described("old scope", "new scope"))
        .await
        .unwrap();

    assert_eq!(
        server.probe_lifecycle_state(&attempted),
        Some(ProbeDeliveryState::InterruptFailed),
        "the attempt is reported as what it was",
    );
    assert!(!runner.wrote_text());
    assert_eq!(server.pending_probe_count(&run_id), 1, "the notice is waiting again");

    // A later edit joins it rather than queueing a second prompt.
    edit_task(&server, &run_id, described("new scope", "newer scope"))
        .await
        .unwrap();
    assert_eq!(server.pending_probe_count(&run_id), 1);

    worker_stops(&server, &run_id).await;
    assert_eq!(
        dispatch_probe_on_stop(&server, &stop(&run_id)).await,
        ProbeDispatchOutcome::Dispatched(ProbeDeliveryState::Injected),
    );
    let seen = task_update_writes(&runner);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].contains("- description: \"old scope\" → \"newer scope\""),
        "{seen:?}"
    );
    worker_starts_a_turn_on_the_last_write(&server, &runner, &run_id).await;
    assert_eq!(server.pending_probe_count(&run_id), 0);
}

/// A notice the interrupting delivery did write — the pane showed the
/// interrupt taking effect, but the worker was still busy at the write, so
/// the text sits in its input unsubmitted — is not queued a second time: the
/// worker would be shown the same edit twice.
#[tokio::test(start_paused = true)]
async fn a_notice_that_was_written_is_not_queued_again() {
    let (server, _dir) = test_server_state();
    let run_id = register_working_worker_with_driver(&server, SLOT, None);
    server.worker_registry.register_tmux_run_slot(&run_id, SLOT, "boss-6");
    register_tmux_identity_for_test(&server, &run_id, "boss-6", super::tmux_stub::TEST_SPAWN_TOKEN);
    let runner: Runner = Arc::new(super::tmux_stub::RecordingPaneRunner::new("boss-6").capture_text("❯ \n"));
    *server.pane_delivery_tmux_override.write().unwrap() = Some(super::tmux_stub::tmux_with_runner(runner.clone()));

    let notice = edit_task(&server, &run_id, described("old scope", "new scope"))
        .await
        .unwrap();

    assert_eq!(
        server.probe_lifecycle_state(&notice),
        Some(ProbeDeliveryState::Buffered)
    );
    assert_eq!(task_update_writes(&runner).len(), 1);
    assert_eq!(
        server.pending_probe_count(&run_id),
        0,
        "nothing is waiting to be shown again"
    );
}

/// Only a delivery attempt that wrote nothing, for a run that is still there,
/// puts its notice back on the queue.
#[test]
fn only_a_failed_interrupt_puts_a_notice_back_on_the_queue() {
    use crate::app::task_update_notice::goes_back_on_the_queue_after;
    use ProbeDeliveryState as S;
    assert!(goes_back_on_the_queue_after(S::InterruptFailed));
    for state in [
        S::Queued,
        S::Unconfirmed,
        S::Orphaned,
        S::Buffered,
        S::Abandoned,
        S::Dropped,
    ] {
        assert!(!goes_back_on_the_queue_after(state), "{state:?}");
    }
}
