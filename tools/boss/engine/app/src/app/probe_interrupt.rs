//! Interrupting probe delivery: cut the worker's turn short, prove it
//! stopped, *then* type.
//!
//! The boundary-only delivery paths in [`super::worker_events`] all wait for
//! something the worker chooses to do — finish a tool call (`PostToolUse`),
//! finish a turn (`Stop`), or sit at its prompt. For the case a probe
//! actually exists to serve, that is the wrong shape: a worker mid-way
//! through a long autonomous run reaches its *next* turn boundary and is torn
//! down in the same breath, so an instruction meant to redirect it is read by
//! nobody. This module makes the boundary happen instead of waiting for one.
//!
//! **The sequence is the point, and every step of it is load-bearing:**
//!
//! 1. **Claim first.** The probe and the run's single in-flight slot are
//!    reserved *before* any keystroke goes out. Interrupting produces a turn
//!    boundary, and a turn boundary is exactly what wakes the other
//!    dispatchers — without the claim, `dispatch_probe_on_stop` would race in
//!    on the interrupt's own `Stop` and deliver the same probe, so the worker
//!    could receive it twice or receive it without the interrupted-notice.
//! 2. **Skip the interrupt when there is nothing to interrupt.** A parked
//!    worker gets the text written straight in.
//!    ([`boss_protocol::ProbeInterruptOutcome::NotNeeded`].) Interrupting
//!    costs the worker whatever it was doing; spending that on an idle worker
//!    buys nothing.
//! 3. **Interrupt per the driver's own plan.**
//!    [`boss_engine_driver::AgentDriver::interrupt_plan`] says which key, how many
//!    presses, how long to wait and how many attempts. Nothing here knows
//!    which agent it is driving.
//! 4. **Confirm the turn actually ended before typing.** This is the step
//!    whose absence corrupts input: text written into a still-running turn is
//!    swallowed, re-wrapped, or read as an answer to a permission prompt.
//!    Confirmation is the engine's own turn-boundary signal (the slot's live
//!    [`boss_protocol::WorkerActivity`] leaving `Working`, fed by the same
//!    hook/rollout/recovery ingress every other boundary uses), with the
//!    driver's pane-monitor busy markers as a second, independent read of the
//!    same fact. Not a sleep.
//! 5. **Retry bounded, then fail loudly.** The driver's plan caps the
//!    attempts. When they are spent, the probe settles
//!    [`ProbeDeliveryState::InterruptFailed`] — terminal, visibly failed,
//!    surfaced as an attention item — and **nothing is typed**. A probe that
//!    could not be delivered must never look like one that was.
//!
//! **Failure here writes nothing.** That is what distinguishes
//! `InterruptFailed` from [`ProbeDeliveryState::Orphaned`]: no bytes reached
//! the pty, so no late reply can arrive to correct the record, and re-issuing
//! the instruction cannot duplicate one that quietly landed.
//!
//! The write itself is [`ServerState::inject_pane_text_verified`] — the same
//! verified path the chore-update notice and the mid-turn probe use, which
//! reaches `Tmux::send_keys` and therefore the bracketed-paste/chunking that
//! keeps long multi-line text from being truncated at the tty's canonical
//! line-length limit. This module deliberately owns no second way to write to
//! a pty.

use super::*;

use boss_protocol::{ProbeInterruptOutcome, WorkerActivity};

use crate::app::pane_delivery::{PaneInjectOutcome, PaneInjectRequest, PaneInputPosture};
use crate::app::probes::{PendingProbe, ProbeOrigin};
use boss_engine_driver::InterruptPlan;

/// How often the confirmation wait re-reads the slot's live activity.
///
/// Small relative to any driver's `confirm_window` so a turn that ends
/// promptly is acted on promptly — the whole point of interrupting is that
/// the text lands *now*, and idling out a fixed window after the turn already
/// stopped would give that back.
const ACTIVITY_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// How often the confirmation wait falls back to reading the pane's own text.
///
/// An order of magnitude slower than [`ACTIVITY_POLL_INTERVAL`] because each
/// read spawns a `tmux capture-pane`. This is a *secondary* signal: the
/// primary one (live activity) is driven by the driver's own turn-boundary
/// ingress, and this exists so a degraded ingress does not make every
/// interrupting probe fail on a worker that visibly stopped.
const PANE_TEXT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How long the post-interrupt write waits for prompt or transcript confirmation
/// before handing it to the parked-delivery watch, which confirms the turn,
/// presses Return again, or settles the write Unconfirmed.
const POST_INTERRUPT_VERIFY_TIMEOUT: Duration = Duration::from_secs(6);

/// How long the post-interrupt write may spend recovering a probe that Grok
/// queued behind an earlier mid-turn notice. Bounded inside the enclosing
/// post-interrupt write budget; a recovery that cannot make the probe the
/// next prompt settles it as a delivery failure instead of leaving it in the
/// worker's own queue.
const QUEUED_PROBE_RECOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Dedicated bounded budget for writing and verifying the prompt once Escape
/// has already cut the worker's turn short, so a tight acceptance deadline
/// cannot cancel delivery after interrupting and leave the worker with no
/// message while still bounding a genuinely stuck write.
pub(super) const POST_INTERRUPT_WRITE_BUDGET: Duration = Duration::from_secs(30);

/// How long to wait for another dispatcher that already claimed this probe
/// (or the run's single in-flight slot) to record an outcome, before
/// reporting whatever state it has so far. Sized just past the mid-turn
/// verification window so a `PostToolUse` path that won the race can finish
/// its own confirm rather than being reported as `queued` mid-write.
const OTHER_PATH_SETTLE_TIMEOUT: Duration = Duration::from_secs(8);

/// Prefix on text delivered after a turn was actually cut short.
///
/// An interrupt aborts whatever the worker was mid-way through — an edit that
/// wrote half a file, a `bazel` invocation killed between actions, a lock it
/// took and had not released. The worker's own model of "what I just did"
/// stops being true at that instant, and it has no other way to find out:
/// from inside the session an interrupted tool call and a completed one look
/// alike. Telling it explicitly is what lets it reconcile rather than build
/// on an action that never finished.
pub(super) const INTERRUPT_NOTICE: &str = "[interrupt] Your current turn was cut short \
     to deliver this message now. Whatever you were doing at that moment was aborted mid-flight — a \
     file edit may be half-applied, a command may have been killed, a build may have been abandoned. Verify \
     the state of your last action before continuing; do not assume it completed.";

/// Prefix used when no interrupt was needed (the worker was already parked)
/// or none was sent (it reached a boundary on its own first). Same marking
/// the other probe paths use, so the transcript reads consistently and the
/// worker is not told its work was discarded when it was not.
pub(super) const NUDGE_NOTICE: &str = "[nudge]";

/// Probe `detail` for an interrupting delivery whose prompt hook or transcript
/// entry confirmed the worker took the text. The same facts are recorded
/// structurally on the probe record (`submitted` / `resumed`); these strings
/// are only the human-readable rendering, shared so the stored lifecycle
/// record and the synchronous reply cannot drift apart.
const DETAIL_SUBMITTED_RESUMED_CONFIRMED: &str =
    "submitted=true; resumed=confirmed by matching prompt hook or transcript";
const DETAIL_SUBMITTED_PANE_ECHO_ONLY: &str = "submitted=true; resumed=unconfirmed (only the pane echo was observed)";
const DETAIL_SUBMITTED_UNCONFIRMED: &str =
    "submitted=true; resumed=unconfirmed (no matching prompt hook or transcript yet)";
const DETAIL_WRITTEN_BUT_MID_TURN_AGAIN: &str = "submitted=false; the worker was mid-turn again when the text was \
     written, so it sits in the agent's composer until the next turn boundary";

/// Everything the interrupting delivery path settled, for the caller to
/// report back over the wire.
///
/// Carries the interrupt outcome separately from the delivery state because
/// they answer different questions and the operator needs both: `state` says
/// whether the worker got the text, `interrupt` says what it cost to get it
/// there.
#[derive(Debug)]
pub struct InterruptingDelivery {
    pub state: ProbeDeliveryState,
    pub interrupt: ProbeInterruptOutcome,
    pub attempts: u8,
    pub detail: Option<String>,
}

impl InterruptingDelivery {
    fn failed(interrupt: ProbeInterruptOutcome, attempts: u8, detail: String) -> Self {
        Self {
            state: ProbeDeliveryState::InterruptFailed,
            interrupt,
            attempts,
            detail: Some(detail),
        }
    }
}

/// Why a confirmation wait stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnEndWait {
    /// The worker is parked: the turn ended and the pane will take a write.
    Ended,
    /// The confirm window elapsed with the worker still mid-turn.
    StillWorking,
    /// The run went away while we waited — its slot mapping was cleared, or
    /// its activity went terminal. There is nothing left to type into.
    WorkerGone,
}

/// Deliver `probe_id` (already queued for `run_id`) by interrupting the
/// worker's in-flight turn first.
///
/// Runs synchronously inside the `ProbeRun` RPC — the caller answers with the
/// settled state rather than an intention, which is the whole reason this
/// path exists. Bounded by the driver's plan
/// ([`InterruptPlan::worst_case_duration`]) plus one verification window, so
/// it cannot hang the request indefinitely.
pub(super) async fn deliver_probe_interrupting(
    server_state: &ServerState,
    run_id: &str,
    probe_id: &str,
) -> InterruptingDelivery {
    let Some(slot_id) = server_state.worker_registry.slot_for_run(run_id) else {
        return abandon_before_write(
            server_state,
            run_id,
            probe_id,
            "the run's pane was released between the probe being queued and delivery starting",
        )
        .await;
    };

    // Claim before interrupting — see the module docs. From here every exit
    // must either complete the write, requeue the claim, or settle the probe
    // terminally; a claim left behind would pin the run's single delivery
    // slot against a probe nothing is going to deliver.
    let (transcript_path, offset_bytes) = super::worker_events::transcript_offset_for_run(server_state, run_id).await;
    let Some(probe) =
        server_state.try_reserve_specific_probe_for_delivery(run_id, probe_id, transcript_path, offset_bytes)
    else {
        // Either another dispatch path holds the run's delivery slot, or this
        // exact probe id is not present in the queue at all (already claimed
        // by another dispatcher, or already settled). Wait for that path to
        // record an outcome when it is delivering *this* probe, rather than
        // reporting `queued` for a write that is already in flight.
        return raced_to_another_dispatcher(server_state, run_id, probe_id).await;
    };
    deliver_reserved_probe_interrupting(server_state, run_id, slot_id, probe).await
}

/// Box the detached delivery to break the dispatch/verification retry cycle.
pub(super) fn reserved_interrupt_task(
    server: Arc<ServerState>,
    run: String,
    slot_id: u8,
    probe: PendingProbe,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        deliver_reserved_probe_interrupting(&server, &run, slot_id, probe).await;
    })
}

/// The acceptance deadline applies until the first key is handed to the transport.
/// After that, confirmation has an independent bound and the claim stays owned.
pub(super) struct InterruptBudget<'a> {
    pub probe_id: &'a str,
    pub deadline: tokio::time::Instant,
    pub minimum_window: Duration,
    pub started: std::sync::atomic::AtomicBool,
    pub key_started: tokio::sync::Notify,
}

impl InterruptBudget<'_> {
    fn confirmation_window(&self) -> Duration {
        self.minimum_window + Duration::from_secs(5)
    }

    pub fn started(&self) -> bool {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn permit_key(&self, server: &ServerState) -> bool {
        if self.started() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if self.deadline.saturating_duration_since(now) < self.minimum_window {
            return false;
        }
        // Mark before handing the key to the asynchronous transport: cancellation
        // cannot tell whether an in-flight send has already reached the pane.
        self.started.store(true, std::sync::atomic::Ordering::SeqCst);
        server.extend_probe_deadline(
            self.probe_id,
            now + self.confirmation_window() + POST_INTERRUPT_WRITE_BUDGET,
        );
        self.key_started.notify_one();
        true
    }
}

/// Complete an interrupting delivery even when a boundary dispatcher won the claim.
pub(super) async fn deliver_reserved_probe_interrupting(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    probe: PendingProbe,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.clone();
    let deadline = probe.deadline;
    if tokio::time::Instant::now() >= deadline {
        return InterruptingDelivery {
            state: server_state.expire_probe_after_operation(run_id, &probe_id).await,
            interrupt: ProbeInterruptOutcome::DeadlineExceeded,
            attempts: 0,
            detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
        };
    }
    server_state.mark_in_flight_probe_interrupting(run_id, &probe_id);

    if server_state.acp_interrupt_declared(run_id) {
        return deliver_reserved_probe_acp_interrupting(server_state, run_id, probe).await;
    }

    let budget = InterruptBudget {
        probe_id: &probe_id,
        deadline,
        minimum_window: server_state
            .interrupt_plan_for_run(run_id)
            .map_or(Duration::from_secs(30), |plan| {
                plan.worst_case_duration() + Duration::from_secs(1)
            }),
        started: std::sync::atomic::AtomicBool::new(false),
        key_started: tokio::sync::Notify::new(),
    };
    let confirmation = interrupt_and_confirm(server_state, run_id, slot_id, &budget);
    tokio::pin!(confirmation);
    let result = tokio::select! {
        result = &mut confirmation => Some(result),
        () = budget.key_started.notified() => {
            tokio::time::timeout(budget.confirmation_window(), &mut confirmation).await.ok()
        }
        () = tokio::time::sleep_until(deadline) => {
            if budget.started() {
                tokio::time::timeout(budget.confirmation_window(), &mut confirmation).await.ok()
            } else {
                None
            }
        }
    };
    let (interrupt, attempts) = match result {
        Some(Ok(result)) => result,
        Some(Err(failure)) if !failure.deadline_exceeded => {
            return settle_interrupt_failure(server_state, run_id, probe, failure).await;
        }
        _ => {
            // A timed-out confirmation must not leave admission closed or
            // terminate the worker, regardless of whether Escape reached it.
            if let Some(control) = server_state.boundary_control_for_run(run_id)
                && let Err(error) = control.abort_interrupt()
            {
                tracing::warn!(run_id, %error, "could not reopen admission after interrupt timeout; worker retained");
            }
            return InterruptingDelivery {
                state: server_state.expire_probe_after_operation(run_id, &probe_id).await,
                interrupt: ProbeInterruptOutcome::DeadlineExceeded,
                attempts: u8::from(budget.started()),
                detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
            };
        }
    };

    if interrupt == ProbeInterruptOutcome::NotNeeded {
        server_state.clear_in_flight_probe_interrupt_boundary_pending(run_id, &probe_id);
    }

    if interrupt == ProbeInterruptOutcome::Interrupted {
        for displaced in server_state.settle_interrupted_probe_reply(run_id, &probe_id) {
            let reason = server_state
                .probe_record(&displaced)
                .and_then(|record| record.detail)
                .unwrap_or_else(|| format!("reply turn interrupted by probe {probe_id}"));
            server_state
                .topic_broker
                .publish(
                    &probe_topic(run_id),
                    FrontendEventEnvelope::push(FrontendEvent::ProbeDeliveryEscalated {
                        run_id: run_id.to_owned(),
                        probe_id: displaced,
                        reason,
                    }),
                )
                .await;
        }
    }

    // Once Escape has interrupted the worker's turn, give the write phase its
    // own bounded budget so a tight acceptance deadline cannot leave the worker
    // interrupted with no message, while still bounding a stuck write.
    let write_deadline = if interrupt == ProbeInterruptOutcome::Interrupted {
        let write_deadline = tokio::time::Instant::now() + POST_INTERRUPT_WRITE_BUDGET;
        server_state.extend_probe_deadline(&probe_id, write_deadline);
        write_deadline
    } else {
        deadline
    };

    match tokio::time::timeout_at(
        write_deadline,
        inject_after_interrupt(server_state, run_id, slot_id, probe, interrupt, attempts),
    )
    .await
    {
        Ok(delivery) => delivery,
        Err(_) => InterruptingDelivery {
            state: server_state.expire_probe_after_operation(run_id, &probe_id).await,
            interrupt,
            attempts,
            detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
        },
    }
}

/// How the interrupt phase failed, before any text was written.
struct InterruptFailure {
    outcome: ProbeInterruptOutcome,
    attempts: u8,
    /// Operator-facing explanation, recorded on the probe and surfaced as an
    /// attention item.
    detail: String,
    /// True when the failure is the run having gone away rather than the
    /// interrupt not taking — those settle at different states, because an
    /// abandoned run is nobody's fault and a wedged interrupt is a capability
    /// gap worth an operator's attention.
    worker_gone: bool,
    /// True when the remaining delivery budget was too small to start another
    /// interrupt attempt safely, so the probe should expire as `Undeliverable`
    /// without sending Escape.
    deadline_exceeded: bool,
}

/// Fail before any keystroke if the subsequent pane write cannot land.
fn refuse_if_write_transport_not_ready(server_state: &ServerState, run_id: &str) -> Result<(), InterruptFailure> {
    server_state.pane_write_transport_ready(run_id).map_err(|detail| {
        tracing::warn!(
            run_id,
            %detail,
            "refusing to interrupt: pane write transport is not ready",
        );
        InterruptFailure {
            outcome: ProbeInterruptOutcome::Failed,
            attempts: 0,
            detail: format!("the pane write cannot land ({detail}); the worker's turn was not interrupted"),
            worker_gone: false,
            deadline_exceeded: false,
        }
    })
}

/// Bring the worker to a parked posture, interrupting if it is mid-turn.
///
/// `Ok((outcome, attempts))` means the pane will now take a write.
async fn interrupt_and_confirm(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    budget: &InterruptBudget<'_>,
) -> Result<(ProbeInterruptOutcome, u8), InterruptFailure> {
    if let Some(control) = server_state.boundary_control_for_run(run_id) {
        refuse_if_write_transport_not_ready(server_state, run_id)?;
        let probe_delivery_fix = server_state.kiro_probe_delivery_enabled();
        if probe_delivery_fix && control.input_ready().unwrap_or(false) {
            return Ok((ProbeInterruptOutcome::NotNeeded, 0));
        }
        let min_window = server_state
            .pane_input_driver(run_id)
            .ok()
            .and_then(|d| d.interrupt_plan())
            .map_or(budget.minimum_window, |p| {
                p.worst_case_duration() + Duration::from_secs(1)
            });
        let settled = if probe_delivery_fix {
            control.input_ready().unwrap_or(false)
        } else {
            control.interrupt_settled().unwrap_or(false)
        };
        if !settled && budget.deadline.saturating_duration_since(tokio::time::Instant::now()) < min_window {
            return Err(InterruptFailure {
                outcome: ProbeInterruptOutcome::DeadlineExceeded,
                attempts: 0,
                detail: "delivery deadline too close to start an interrupt attempt safely".to_owned(),
                worker_gone: false,
                deadline_exceeded: true,
            });
        }
        return server_state
            .interrupt_at_native_boundary_for_probe(run_id, control.as_ref(), budget)
            .await
            .map(|(_, attempts)| {
                (
                    if attempts == 0 {
                        ProbeInterruptOutcome::NotNeeded
                    } else {
                        ProbeInterruptOutcome::Interrupted
                    },
                    attempts,
                )
            })
            .map_err(|(attempts, error)| {
                let worker_gone = matches!(error, super::pane_ops::InterruptPaneError::UnknownRun);
                InterruptFailure {
                    outcome: if worker_gone {
                        ProbeInterruptOutcome::WorkerGone
                    } else {
                        ProbeInterruptOutcome::Failed
                    },
                    attempts,
                    detail: error.to_string(),
                    worker_gone,
                    deadline_exceeded: matches!(error, super::pane_ops::InterruptPaneError::DeadlineExceeded),
                }
            });
    }
    match server_state.pane_typed_input_activity(slot_id) {
        // Already parked: nothing to interrupt, and interrupting anyway would
        // cost the worker a turn for no reason. On Claude Code it would cost
        // more than nothing — a second Escape at the prompt opens the rewind
        // picker, a modal that would swallow the text we are about to type.
        Some(_) if server_state.slot_turn_ended(run_id, slot_id).await => {
            refuse_if_write_transport_not_ready(server_state, run_id)?;
            return Ok((ProbeInterruptOutcome::NotNeeded, 0));
        }
        Some(WorkerActivity::Working) => {}
        // Parked by a timeout, not by evidence: the turn may well be running.
        Some(activity) if activity.accepts_typed_input() => {}
        // Pre-session or terminal. There is no turn to interrupt and no pane
        // that will take a write; the caller routes these away before we get
        // here, so reaching this is a race with teardown.
        other => {
            return Err(InterruptFailure {
                outcome: ProbeInterruptOutcome::WorkerGone,
                attempts: 0,
                detail: format!(
                    "the worker's activity is {} — there is no in-flight turn to interrupt and no \
                     prompt to write to",
                    other.map(WorkerActivity::as_str).unwrap_or("unknown"),
                ),
                worker_gone: true,
                deadline_exceeded: false,
            });
        }
    }

    let plan = match server_state.interrupt_plan_lookup(run_id) {
        super::pane_ops::InterruptPlanLookup::Plan(plan) => plan,
        // The probe goes back on the queue for the next turn boundary, and
        // the caller is told exactly that. It is a defect in the driver to
        // fix, never reported as an interrupt.
        super::pane_ops::InterruptPlanLookup::NotInterruptible => {
            return Err(InterruptFailure {
                outcome: ProbeInterruptOutcome::DriverCannotInterrupt,
                attempts: 0,
                detail: format!(
                    "the driver for run {run_id} declares no interrupt mechanism, so its in-flight turn \
                     cannot be cut short"
                ),
                worker_gone: false,
                deadline_exceeded: false,
            });
        }
        // Distinct from the above: no driver resolved at all (missing
        // execution row, unregistered slug, DB error) rather than a driver
        // that was resolved and genuinely declares itself uninterruptible.
        // Every registered driver declares a runnable plan, so this is the
        // case that actually occurs in practice, and it is a lookup failure
        // an operator can fix, not a permanent capability gap.
        super::pane_ops::InterruptPlanLookup::DriverUnresolved => {
            return Err(InterruptFailure {
                outcome: ProbeInterruptOutcome::DriverCannotInterrupt,
                attempts: 0,
                detail: format!(
                    "the engine could not resolve a driver for run {run_id}, so no interrupt gesture \
                     could be chosen"
                ),
                worker_gone: false,
                deadline_exceeded: false,
            });
        }
    };

    // Confirm the write can land BEFORE sending Escape. Interrupt uses the
    // in-memory session name and can succeed while the subsequent write
    // fails with `no durable tmux identity recorded for run`. That sequence
    // cuts a healthy worker's turn and delivers nothing.
    refuse_if_write_transport_not_ready(server_state, run_id)?;

    let mut attempts: u8 = 0;
    for attempt in 1..=plan.max_attempts.max(1) {
        // Re-read immediately before each gesture: the worker may have
        // reached a boundary on its own while we were preparing, or between
        // attempts. Sending Escape into a pane that is already at its prompt
        // is not harmless (see the rewind-picker note above), so this check
        // is a guard, not an optimisation.
        match server_state.pane_typed_input_activity(slot_id) {
            Some(_) if server_state.slot_turn_ended(run_id, slot_id).await => {
                let outcome = if attempts == 0 {
                    ProbeInterruptOutcome::EndedNaturally
                } else {
                    // We did send a gesture; whether this boundary is ours or
                    // the worker's own, the interrupt is what we account for.
                    ProbeInterruptOutcome::Interrupted
                };
                return Ok((outcome, attempts));
            }
            Some(WorkerActivity::Working) => {}
            Some(activity) if activity.accepts_typed_input() => {}
            other => {
                return Err(InterruptFailure {
                    outcome: ProbeInterruptOutcome::WorkerGone,
                    attempts,
                    detail: format!(
                        "the worker went {} while its turn was being interrupted",
                        other.map(WorkerActivity::as_str).unwrap_or("untracked"),
                    ),
                    worker_gone: true,
                    deadline_exceeded: false,
                });
            }
        }

        // Do not send Escape if there is not enough remaining budget to wait
        // out the full interrupt plan and transport margin: interrupting only to cancel
        // before writing leaves the worker cut short with no message.
        let remaining = budget.deadline.saturating_duration_since(tokio::time::Instant::now());
        if !budget.started() && remaining < budget.minimum_window {
            return Err(InterruptFailure {
                outcome: ProbeInterruptOutcome::DeadlineExceeded,
                attempts,
                detail: format!(
                    "only {:?} remained before the delivery deadline (need at least {:?} to confirm an \
                     interrupt); did not interrupt the worker's turn",
                    remaining, budget.minimum_window,
                ),
                worker_gone: false,
                deadline_exceeded: true,
            });
        }

        if let Err(err) = server_state
            .deliver_interrupt_gesture_with_budget(run_id, Some(&plan), Some(budget))
            .await
        {
            let worker_gone = matches!(err, super::pane_ops::InterruptPaneError::UnknownRun);
            return Err(InterruptFailure {
                outcome: if worker_gone {
                    ProbeInterruptOutcome::WorkerGone
                } else {
                    ProbeInterruptOutcome::Failed
                },
                attempts,
                detail: format!("the interrupt keystroke could not be delivered to the worker's pane: {err}"),
                worker_gone,
                deadline_exceeded: matches!(err, super::pane_ops::InterruptPaneError::DeadlineExceeded),
            });
        }
        attempts = attempt;
        tracing::info!(
            run_id,
            slot_id,
            attempt,
            max_attempts = plan.max_attempts,
            key = plan.gesture.map(|gesture| gesture.key).unwrap_or("<acp>"),
            presses = plan.gesture.map_or(0, |gesture| gesture.presses),
            // The bound this whole phase is held to, so an operator reading
            // the log knows how long the synchronous `ProbeRun` can take
            // before it answers rather than having to derive it.
            budget = ?plan.worst_case_duration(),
            "interrupt delivered for probe delivery; waiting for the turn to actually end",
        );

        match wait_for_turn_end(server_state, run_id, slot_id, &plan).await {
            TurnEndWait::Ended => return Ok((ProbeInterruptOutcome::Interrupted, attempts)),
            TurnEndWait::WorkerGone => {
                return Err(InterruptFailure {
                    outcome: ProbeInterruptOutcome::WorkerGone,
                    attempts,
                    detail: "the run's pane was released while its turn was being interrupted".to_owned(),
                    worker_gone: true,
                    deadline_exceeded: false,
                });
            }
            TurnEndWait::StillWorking => {
                // The next attempt re-arms this driver's recovery observer if
                // it has one, so two can be in flight at once. That is fine:
                // each either sees the same cancellation record or finds
                // none, and one that finds none cannot confirm anything
                // (see `turn_end_evidence`).
                tracing::warn!(
                    run_id,
                    slot_id,
                    attempt,
                    confirm_window = ?plan.confirm_window,
                    "interrupt did not take within the driver's confirm window",
                );
            }
        }
    }

    Err(InterruptFailure {
        outcome: ProbeInterruptOutcome::Failed,
        attempts,
        detail: format!(
            "the worker's turn did not end after {attempts} interrupt attempt(s) of {} x {:?} with a \
             {:?} confirm window each; nothing was written into the pane, because typing into a \
             still-running turn is how injected text gets swallowed or misread",
            plan.gesture.map_or(0, |gesture| gesture.presses),
            plan.gesture.map_or("<non-keystroke>", |gesture| gesture.key),
            plan.confirm_window,
        ),
        worker_gone: false,
        deadline_exceeded: false,
    })
}

/// Wait up to `plan.confirm_window` for evidence that the interrupted turn
/// ended.
///
/// Two independent reads of the same fact:
///
/// * the slot's live [`WorkerActivity`] when an observed event put it at its
///   prompt ([`ServerState::slot_turn_ended`]) — fed by Claude's `Stop` hook, Codex's rollout
///   `turn_aborted`, and (for a driver whose cancelled turn skips its
///   boundary channel entirely) the interrupt-recovery observer armed by
///   [`ServerState::deliver_interrupt_gesture`]; and
/// * the pane's own text, matched against the driver's
///   [`boss_protocol::PaneMonitorSpec`] busy markers — the same literals the
///   app's pane monitor screen-scrapes. Slower and secondary, so a degraded
///   event ingress does not make every interrupt look wedged on a worker that
///   visibly stopped.
///
/// Never a fixed sleep: an interrupt that takes 200 ms is acted on in 200 ms.
async fn wait_for_turn_end(server_state: &ServerState, run_id: &str, slot_id: u8, plan: &InterruptPlan) -> TurnEndWait {
    let deadline = tokio::time::Instant::now() + plan.confirm_window;
    let mut next_pane_read = tokio::time::Instant::now() + PANE_TEXT_POLL_INTERVAL;
    loop {
        match server_state.pane_typed_input_activity(slot_id) {
            // An idle slot is only proof when something observed the turn end.
            // Interrupt recovery also parks the slot when it saw nothing, and
            // accepting that would confirm an interrupt the worker ignored.
            Some(activity) if activity.accepts_typed_input() => {
                if server_state.slot_turn_ended(run_id, slot_id).await {
                    return TurnEndWait::Ended;
                }
            }
            Some(WorkerActivity::Working) => {}
            // No live state, or the worker went terminal: nothing to type
            // into. `Spawning` cannot follow `Working` for a live run, so it
            // lands here too rather than being treated as a turn end.
            _ => return TurnEndWait::WorkerGone,
        }
        if server_state.worker_registry.slot_for_run(run_id) != Some(slot_id) {
            return TurnEndWait::WorkerGone;
        }
        let now = tokio::time::Instant::now();
        if now >= next_pane_read {
            next_pane_read = now + PANE_TEXT_POLL_INTERVAL;
            if server_state.pane_text_shows_turn_ended(run_id).await {
                tracing::info!(
                    run_id,
                    slot_id,
                    "interrupt confirmed by the pane's own text (no busy marker) before the live \
                     activity signal caught up",
                );
                return TurnEndWait::Ended;
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return TurnEndWait::StillWorking;
        }
        tokio::time::sleep(ACTIVITY_POLL_INTERVAL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// ACP-native interrupting delivery: `session/cancel`, wait for the
/// cancelled turn to settle, then deliver the probe as a new
/// `session/prompt`. No pane keystroke or pane write participates.
async fn deliver_reserved_probe_acp_interrupting(
    server_state: &ServerState,
    run_id: &str,
    probe: PendingProbe,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.clone();
    let Some(controller) = server_state.acp_workers.controller(run_id) else {
        return settle_interrupt_failure(
            server_state,
            run_id,
            probe,
            InterruptFailure {
                outcome: ProbeInterruptOutcome::Failed,
                attempts: 0,
                detail: "the driver declares ACP interruption but no ACP worker controller is attached; \
                         nothing was delivered"
                    .to_owned(),
                worker_gone: false,
                deadline_exceeded: false,
            },
        )
        .await;
    };

    let plan = server_state.interrupt_plan_for_run(run_id);
    let mut attempts = 0;
    let mut interrupt = ProbeInterruptOutcome::NotNeeded;
    if controller.is_busy() {
        if tokio::time::Instant::now() >= probe.deadline {
            return InterruptingDelivery {
                state: server_state.expire_probe_after_operation(run_id, &probe_id).await,
                interrupt: ProbeInterruptOutcome::DeadlineExceeded,
                attempts: 0,
                detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
            };
        }
        let should_wait_for_settle = match controller.cancel_active_turn().await {
            Ok(true) => {
                attempts = 1;
                true
            }
            // `request_cancel()` returns `false` both when no turn is active
            // and when `cancel_requested` is already set on a still-busy turn.
            // Re-check `is_busy()` so an already-cancelling turn still runs the
            // confirm-window wait and carries `INTERRUPT_NOTICE`.
            Ok(false) => controller.is_busy(),
            Err(error) => {
                return settle_interrupt_failure(
                    server_state,
                    run_id,
                    probe,
                    InterruptFailure {
                        outcome: ProbeInterruptOutcome::Failed,
                        attempts,
                        detail: format!("ACP session/cancel failed: {error}"),
                        worker_gone: false,
                        deadline_exceeded: false,
                    },
                )
                .await;
            }
        };
        if should_wait_for_settle {
            interrupt = ProbeInterruptOutcome::Interrupted;
            let confirm_window = plan
                .map(|plan| plan.confirm_window)
                .unwrap_or_else(|| Duration::from_secs(10));
            let confirm_deadline = tokio::time::Instant::now() + confirm_window;
            while controller.is_busy() {
                if !controller.status().connected {
                    return settle_interrupt_failure(
                        server_state,
                        run_id,
                        probe,
                        InterruptFailure {
                            outcome: ProbeInterruptOutcome::WorkerGone,
                            attempts,
                            detail: "ACP worker disconnected while waiting for session/cancel to settle".to_owned(),
                            worker_gone: true,
                            deadline_exceeded: false,
                        },
                    )
                    .await;
                }
                let now = tokio::time::Instant::now();
                if now >= confirm_deadline {
                    return settle_interrupt_failure(
                        server_state,
                        run_id,
                        probe,
                        InterruptFailure {
                            outcome: ProbeInterruptOutcome::Failed,
                            attempts,
                            detail: format!(
                                "ACP session/cancel did not settle the active turn within \
                                 {confirm_window:?}; the probe was not delivered"
                            ),
                            worker_gone: false,
                            deadline_exceeded: false,
                        },
                    )
                    .await;
                }
                tokio::time::sleep(ACTIVITY_POLL_INTERVAL.min(confirm_deadline.saturating_duration_since(now))).await;
            }
        }
    }

    if interrupt == ProbeInterruptOutcome::NotNeeded {
        server_state.clear_in_flight_probe_interrupt_boundary_pending(run_id, &probe_id);
    } else {
        for displaced in server_state.settle_interrupted_probe_reply(run_id, &probe_id) {
            let reason = server_state
                .probe_record(&displaced)
                .and_then(|record| record.detail)
                .unwrap_or_else(|| format!("reply turn interrupted by probe {probe_id}"));
            server_state
                .topic_broker
                .publish(
                    &probe_topic(run_id),
                    FrontendEventEnvelope::push(FrontendEvent::ProbeDeliveryEscalated {
                        run_id: run_id.to_owned(),
                        probe_id: displaced,
                        reason,
                    }),
                )
                .await;
        }
    }

    let marker = if interrupt.discarded_in_flight_work() {
        INTERRUPT_NOTICE
    } else {
        NUDGE_NOTICE
    };
    let marked_text = format!("{marker}\n\n{}", probe.text);
    let (transcript_path, offset_bytes) = super::worker_events::transcript_offset_for_run(server_state, run_id).await;
    server_state.update_in_flight_probe_snapshot(run_id, &probe_id, transcript_path, offset_bytes);
    server_state.begin_post_interrupt_probe_write(run_id, &probe_id);
    server_state.mark_probe_written(&probe_id);
    let dispatch_result = match controller
        .enqueue_prompt(marked_text, boss_engine_acp_worker::PromptPriority::Normal)
        .await
    {
        Ok(mut handle) => {
            let acp_prompt_id = handle.prompt_id();
            match tokio::time::timeout(POST_INTERRUPT_WRITE_BUDGET, handle.wait_dispatched()).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(error)) => Err(format!("ACP session/prompt dispatch failed after interrupt: {error}")),
                Err(_) => match controller.withdraw_prompt(acp_prompt_id).await {
                    Ok(true) => Err(format!(
                        "ACP session/prompt was not journalled by boss-agent-host within \
                         {POST_INTERRUPT_WRITE_BUDGET:?} (withdrawn before dispatch)"
                    )),
                    // Already popped and dispatched onto the wire before
                    // withdrawal could remove it: treat as delivered so we
                    // never settle a live prompt as failed.
                    Ok(false) => Ok(()),
                    Err(error) => Err(format!(
                        "ACP session/prompt was not journalled by boss-agent-host within \
                         {POST_INTERRUPT_WRITE_BUDGET:?} and withdraw failed: {error}"
                    )),
                },
            }
        }
        Err(error) => Err(format!("ACP probe enqueue failed after interrupt: {error}")),
    };
    // Keep `interrupt_boundary_pending` set when a turn was actually cancelled
    // (`NotNeeded` already cleared it above): the cancelled turn's journal
    // `Stop` may arrive after socket delivery and must not consume this new
    // probe's claim or run completion while the probe turn is active.
    server_state.finish_post_interrupt_probe_write(run_id, &probe_id, false);
    match dispatch_result {
        Ok(()) => {
            let detail = format!(
                "delivered via ACP session/prompt after {} (session/cancel attempted={attempts})",
                interrupt.as_str()
            );
            server_state.set_probe_submission(&probe_id, true, Some(boss_protocol::ProbeResumeEvidence::Confirmed));
            server_state.set_probe_lifecycle_detail(&probe_id, ProbeDeliveryState::Consumed, Some(detail));
            tracing::info!(
                run_id,
                probe_id = %probe_id,
                interrupt = interrupt.as_str(),
                attempts,
                "probe delivered through ACP after interrupting the worker's turn",
            );
            InterruptingDelivery {
                state: ProbeDeliveryState::Consumed,
                interrupt,
                attempts,
                detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
            }
        }
        Err(detail) => {
            settle_interrupt_failure(
                server_state,
                run_id,
                probe,
                InterruptFailure {
                    outcome: ProbeInterruptOutcome::Failed,
                    attempts,
                    detail,
                    worker_gone: false,
                    deadline_exceeded: false,
                },
            )
            .await
        }
    }
}

/// Write the probe into the now-parked pane and record what became of it.
///
/// The claim is already held, so this is the ordinary verified-write path
/// with two differences: the text carries [`INTERRUPT_NOTICE`] when work was
/// actually discarded, and the in-flight entry's transcript offset is
/// re-snapshotted first so the interrupted turn's own trailing output is not
/// later mistaken for the worker's reply.
async fn inject_after_interrupt(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    probe: PendingProbe,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.clone();
    let marker = if interrupt.discarded_in_flight_work() {
        INTERRUPT_NOTICE
    } else {
        NUDGE_NOTICE
    };
    let marked_text = format!("{marker}\n\n{}", probe.text);

    // Re-snapshot after the turn ended: the reply we want is the worker's
    // answer to *this* text, not the tail of the turn we just cancelled.
    let (transcript_path, offset_bytes) = super::worker_events::transcript_offset_for_run(server_state, run_id).await;
    server_state.update_in_flight_probe_snapshot(run_id, &probe.probe_id, transcript_path.clone(), offset_bytes);

    let mut posture = server_state.pane_input_posture_for_run(run_id, slot_id);
    let activity_may_lag = match posture {
        PaneInputPosture::Parked => false,
        PaneInputPosture::Refused => true,
        // Only a driver whose cancelled turn skips its own turn-boundary
        // channel can sit at its prompt while the slot still says `Working`.
        PaneInputPosture::MidTurnBuffered => {
            boss_engine_completion::driver_transcript::driver_for_spawned_execution(&server_state.work_db, run_id)
                .and_then(|driver| driver.interrupt_plan())
                .is_some_and(|plan| plan.turn_end_evidence == boss_engine_driver::TurnEndEvidence::RecoveryObserver)
        }
    };
    if activity_may_lag && server_state.pane_text_shows_turn_ended(run_id).await {
        // The live activity signal has not caught up yet (still `Working`),
        // but the pane's own text positively shows the worker parked — a
        // prompt prefix present and no busy marker. Without this, a driver
        // that rejects mid-turn input would have the write guard refuse right
        // after the interrupt was confirmed, discarding the interrupted work
        // for nothing, and one that accepts it would have a prompt submitted
        // to an idle worker recorded as text waiting on a running turn.
        posture = PaneInputPosture::Parked;
    }
    if !posture.permits_write() {
        // The worker started another turn (or went away) between the
        // confirmation and this write. Give the claim back rather than
        // writing into a posture the guard refuses.
        return requeue_after_write_declined(
            server_state,
            run_id,
            probe,
            interrupt,
            attempts,
            "the worker left its prompt again between the interrupt being confirmed and the text \
             being written",
        )
        .await;
    }

    if server_state.execution_is_terminal(run_id)
        || matches!(
            server_state.teardown_registry.state(run_id, std::time::Instant::now()),
            boss_engine_completion::teardown_registry::TeardownState::InFlight { .. }
        )
    {
        let _ = server_state.take_in_flight_probe_if(run_id, &probe_id, |_| true);
        let detail = "the execution ended before the post-interrupt probe write could start".to_owned();
        server_state.set_probe_lifecycle_detail(&probe_id, ProbeDeliveryState::Abandoned, Some(detail.clone()));
        server_state
            .surface_undelivered_probe(run_id, &probe_id, ProbeDeliveryState::Abandoned, &detail)
            .await;
        return InterruptingDelivery {
            state: ProbeDeliveryState::Abandoned,
            interrupt,
            attempts,
            detail: Some(detail),
        };
    }

    server_state.begin_post_interrupt_probe_write(run_id, &probe_id);
    server_state.mark_in_flight_probe_awaiting_turn_start(run_id, &probe_id, &probe.text);
    let outcome = server_state
        .inject_pane_text_verified(
            PaneInjectRequest::builder()
                .run_id(run_id)
                .slot_id(slot_id)
                .text(marked_text)
                .maybe_transcript_path(transcript_path.as_deref())
                .offset_bytes(offset_bytes)
                .verify_timeout(POST_INTERRUPT_VERIFY_TIMEOUT)
                .posture(posture)
                .build(),
        )
        .await;
    let outcome = if server_state
        .probe_record(&probe_id)
        .is_some_and(|record| record.resumed == Some(ProbeResumeEvidence::Confirmed))
    {
        PaneInjectOutcome::Confirmed
    } else if matches!(outcome, PaneInjectOutcome::PaneEcho | PaneInjectOutcome::Unconfirmed)
        && server_state.pane_shows_queued_input(run_id).await
    {
        // The text is on screen, but in the TUI's own queue: some other turn
        // is running and the model has not been given this yet.
        PaneInjectOutcome::Buffered
    } else {
        outcome
    };
    let mut clear_boundary_pending = matches!(outcome, PaneInjectOutcome::Confirmed | PaneInjectOutcome::Buffered);
    let delivery = match outcome {
        PaneInjectOutcome::Confirmed => {
            server_state.settle_awaiting_probe(run_id, &probe_id, true, DETAIL_SUBMITTED_RESUMED_CONFIRMED.to_owned());
            tracing::info!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                interrupt = interrupt.as_str(),
                attempts,
                "probe delivered after interrupting the worker's turn (delivery confirmed)",
            );
            server_state.set_probe_lifecycle_detail(
                &probe_id,
                ProbeDeliveryState::Consumed,
                Some(DETAIL_SUBMITTED_RESUMED_CONFIRMED.to_owned()),
            );
            server_state.set_probe_submission(&probe_id, true, Some(ProbeResumeEvidence::Confirmed));
            InterruptingDelivery {
                state: ProbeDeliveryState::Consumed,
                interrupt,
                attempts,
                detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
            }
        }
        PaneInjectOutcome::PaneEcho => {
            settle_unconfirmed_write(
                server_state,
                run_id,
                slot_id,
                &probe,
                DETAIL_SUBMITTED_PANE_ECHO_ONLY,
                interrupt,
                attempts,
            )
            .await
        }
        // A parked worker submitting nothing is not the mid-turn `Buffered`
        // shape — it is the same "wrote it, could not prove it" the parked
        // path already records as `Unconfirmed`. Reaching this means the
        // posture flipped under us mid-write, or the driver's own queue is
        // holding the text; record it honestly rather than claiming
        // consumption.
        PaneInjectOutcome::Buffered => {
            tracing::info!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                "probe written after an interrupt but the worker was mid-turn again by then; \
                 recovering it from the worker's own queue",
            );
            server_state.set_probe_lifecycle_detail(
                &probe_id,
                ProbeDeliveryState::Buffered,
                Some(DETAIL_WRITTEN_BUT_MID_TURN_AGAIN.to_owned()),
            );
            server_state.set_probe_submission(&probe_id, false, None);
            if !server_state.pane_shows_queued_input(run_id).await {
                // Ordinary mid-turn buffering: the text is in the driver's
                // composer and will be handed over in this turn or at its
                // end. There is no replacement turn to cancel.
                finish_buffered_without_recovery(server_state, &probe_id, interrupt, attempts)
            } else {
                let recovered = recover_probe_queued_behind_replacement_turn(
                    server_state,
                    run_id,
                    slot_id,
                    &probe,
                    interrupt,
                    attempts,
                )
                .await;
                if recovered.state.is_delivered() {
                    clear_boundary_pending = true;
                }
                recovered
            }
        }
        PaneInjectOutcome::Unconfirmed => {
            // A parked write proves only that the keys reached the pane.
            // Keep its claim under verification until submission is proved
            // or the bounded watch settles delivery as unconfirmed.
            tracing::info!(
                run_id,
                slot_id,
                probe_id = %probe_id,
                timeout = ?POST_INTERRUPT_VERIFY_TIMEOUT,
                "probe written into a parked pane after interrupt; UserPromptSubmit/transcript did \
                 not confirm within the window — awaiting parked-write submission evidence",
            );
            settle_unconfirmed_write(
                server_state,
                run_id,
                slot_id,
                &probe,
                DETAIL_SUBMITTED_UNCONFIRMED,
                interrupt,
                attempts,
            )
            .await
        }
        PaneInjectOutcome::NotAcceptingInput { activity } => {
            requeue_after_write_declined(
                server_state,
                run_id,
                probe,
                interrupt,
                attempts,
                &format!(
                    "the pane guard refused the write after the interrupt was confirmed (activity={})",
                    activity.map(WorkerActivity::as_str).unwrap_or("unknown"),
                ),
            )
            .await
        }
        PaneInjectOutcome::SendFailed(super::pane_delivery::PaneSendFailure::Tmux(error))
            if error.is::<super::pane_provider_limit::ProviderLimitDialogOnScreen>() =>
        {
            let detail = error.to_string();
            if error
                .downcast_ref::<super::pane_provider_limit::ProviderLimitDialogOnScreen>()
                .is_some_and(super::pane_provider_limit::ProviderLimitDialogOnScreen::requeue_failed)
            {
                requeue_after_write_declined(server_state, run_id, probe, interrupt, attempts, &detail).await
            } else {
                let state = server_state
                    .settle_provider_limited_probe(run_id, &probe_id, detail.clone())
                    .await;
                InterruptingDelivery {
                    state,
                    interrupt,
                    attempts,
                    detail: Some(detail),
                }
            }
        }
        PaneInjectOutcome::SendFailed(super::pane_delivery::PaneSendFailure::Tmux(error))
            if error.is::<boss_tmux::BlockingDialogOnScreen>() =>
        {
            let detail = error.to_string();
            server_state
                .settle_blocked_probe(run_id, &probe_id, detail.clone())
                .await;
            InterruptingDelivery {
                state: ProbeDeliveryState::Abandoned,
                interrupt,
                attempts,
                detail: Some(detail),
            }
        }
        PaneInjectOutcome::SendFailed(failure) => {
            tracing::warn!(
                ?failure,
                run_id,
                slot_id,
                probe_id = %probe_id,
                "post-interrupt probe injection failed at the transport",
            );
            requeue_after_write_declined(
                server_state,
                run_id,
                probe,
                interrupt,
                attempts,
                "the pane write failed at the transport after the interrupt was confirmed",
            )
            .await
        }
    };
    let stop_seen = server_state.finish_post_interrupt_probe_write(run_id, &probe_id, clear_boundary_pending);
    if stop_seen && let Some(server) = server_state._self_weak.upgrade() {
        Box::pin(server.replay_confirmed_probe_boundary(run_id, &probe_id)).await;
    }
    delivery
}

fn finish_buffered_without_recovery(
    server_state: &ServerState,
    probe_id: &str,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
) -> InterruptingDelivery {
    tracing::info!(
        probe_id,
        "probe written after an interrupt but the worker was mid-turn again by then; recorded buffered",
    );
    InterruptingDelivery {
        state: ProbeDeliveryState::Buffered,
        interrupt,
        attempts,
        detail: server_state.probe_record(probe_id).and_then(|record| record.detail),
    }
}

/// Recover a probe that Grok queued behind an earlier mid-turn notice.
///
/// Cancelling the turn the probe interrupted lets the queued notice start a
/// replacement turn, and the probe typed next lands behind it in Grok's own
/// queue. Left alone it waits for that replacement turn to finish naturally,
/// which is not the "interrupt, confirm, then deliver" contract. Cancel the
/// replacement turn once, without re-writing the probe text, and wait for
/// Grok to admit the queued probe as its next prompt. The text is written
/// exactly once; only the turn in front of it is removed.
async fn recover_probe_queued_behind_replacement_turn(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    probe: &PendingProbe,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.clone();
    let deadline = tokio::time::Instant::now() + QUEUED_PROBE_RECOVERY_TIMEOUT;

    // Do not send Ctrl+C into a parked prompt: with no draft it only shows a
    // hint, and two quick presses at idle quit Grok. Wait for the replacement
    // turn to actually be running first.
    loop {
        if server_state
            .probe_lifecycle_state(&probe_id)
            .is_some_and(ProbeDeliveryState::is_delivered)
        {
            return interrupting_delivery_from_record(server_state, &probe_id, interrupt, attempts);
        }
        if server_state.pane_typed_input_activity(slot_id) == Some(WorkerActivity::Working) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return fail_queued_probe_recovery(server_state, run_id, &probe_id, interrupt, attempts).await;
        }
        tokio::time::sleep(ACTIVITY_POLL_INTERVAL).await;
    }

    let Some(plan) = server_state.interrupt_plan_for_run(run_id) else {
        return fail_queued_probe_recovery(server_state, run_id, &probe_id, interrupt, attempts).await;
    };
    if let Err(error) = server_state.deliver_interrupt_gesture(run_id, Some(&plan)).await {
        tracing::warn!(
            run_id,
            slot_id,
            probe_id = %probe_id,
            %error,
            "could not interrupt the replacement turn holding a queued probe",
        );
        return fail_queued_probe_recovery(server_state, run_id, &probe_id, interrupt, attempts).await;
    }

    // The probe text is already in Grok's queue; never write it again. Wait
    // for its own prompt submission to prove it became the next prompt.
    loop {
        if let Some(state) = server_state.probe_lifecycle_state(&probe_id) {
            if state.is_delivered() {
                return interrupting_delivery_from_record(server_state, &probe_id, interrupt, attempts);
            }
            if state.is_terminal() {
                return InterruptingDelivery {
                    state,
                    interrupt,
                    attempts,
                    detail: server_state.probe_record(&probe_id).and_then(|record| record.detail),
                };
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(ACTIVITY_POLL_INTERVAL).await;
    }
    fail_queued_probe_recovery(server_state, run_id, &probe_id, interrupt, attempts).await
}

fn interrupting_delivery_from_record(
    server_state: &ServerState,
    probe_id: &str,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
) -> InterruptingDelivery {
    let state = server_state
        .probe_lifecycle_state(probe_id)
        .unwrap_or(ProbeDeliveryState::Consumed);
    InterruptingDelivery {
        state,
        interrupt,
        attempts,
        detail: server_state.probe_record(probe_id).and_then(|record| record.detail),
    }
}

/// The probe text reached the worker's queue but could not be made its next
/// prompt. Its bytes may still arrive, so this is `Undeliverable`, not a
/// retryable pre-write failure.
async fn fail_queued_probe_recovery(
    server_state: &ServerState,
    run_id: &str,
    probe_id: &str,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
) -> InterruptingDelivery {
    let state = server_state.expire_probe_after_operation(run_id, probe_id).await;
    tracing::warn!(
        run_id,
        probe_id,
        state = state.as_str(),
        "probe left in the worker's own queue could not be recovered within the interrupting-delivery budget",
    );
    InterruptingDelivery {
        state,
        interrupt,
        attempts,
        detail: server_state.probe_record(probe_id).and_then(|record| record.detail),
    }
}

/// Record a post-interrupt write that reached the pane without prompt or
/// transcript confirmation yet. Keeps the probe in [`ProbeDeliveryState::Injected`]
/// (in-progress, non-delivered, and still eligible for the delivery deadline)
/// with `submitted=true` and `resumed=unconfirmed`, unless liveness downgrades
/// it to `Orphaned` or concurrent evidence already advanced it to `Consumed`.
///
/// The write is watched for the turn it should start ([`super::parked_delivery`]):
/// real receipt advances it to `Consumed`, a parked worker that never starts a
/// turn settles `Unconfirmed`, and a worker that stays busy past the deadline
/// expires to `Undeliverable` and releases the delivery slot.
pub(super) async fn settle_unconfirmed_write(
    server_state: &ServerState,
    run_id: &str,
    slot_id: u8,
    probe: &PendingProbe,
    success_message: &'static str,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.as_str();
    server_state.mark_in_flight_probe_awaiting_turn_start(run_id, probe_id, &probe.text);
    let state = super::probe_dispatch::record_pane_write_outcome(
        server_state,
        run_id,
        slot_id,
        probe_id,
        ProbeDeliveryState::Injected,
        success_message,
    )
    .await;
    server_state.set_probe_submission(probe_id, true, Some(ProbeResumeEvidence::Unconfirmed));
    if state == ProbeDeliveryState::Injected
        && let Some(server) = server_state._self_weak.upgrade()
    {
        super::parked_delivery::watch_parked_write(&server, run_id, slot_id, probe_id, probe.text.clone());
    }
    InterruptingDelivery {
        state,
        interrupt,
        attempts,
        detail: server_state.probe_record(probe_id).and_then(|record| record.detail),
    }
}

/// The interrupt worked but the write did not happen. Give the claim back so
/// a later boundary can retry with the same probe id, or settle `Abandoned`
/// when the run is already gone and no boundary is coming.
///
/// Deliberately **not** `InterruptFailed`: the interrupt did take. Reporting
/// otherwise would send an operator to fix the wrong thing.
///
/// Neither branch touches the nudge breaker. A re-queued nudge is still on
/// its way, which holds the ladder without counting, and an abandoned one is
/// handed back when the ladder next reads its fate
/// ([`boss_engine_completion::ProbeQueuer::nudge_delivery`]).
pub(super) async fn requeue_after_write_declined(
    server_state: &ServerState,
    run_id: &str,
    probe: PendingProbe,
    interrupt: ProbeInterruptOutcome,
    attempts: u8,
    reason: &str,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.clone();
    server_state.set_probe_lifecycle(&probe_id, ProbeDeliveryState::Queued);
    let released = server_state.release_probe_reservation(run_id, probe);
    if released.deferred_completion {
        server_state.completion_handler.on_stop(run_id).await;
    }
    match released.outcome {
        super::probes::ProbeRequeueOutcome::Requeued => {
            tracing::warn!(
                run_id,
                probe_id = %probe_id,
                reason,
                "interrupting probe delivery could not write; re-queued for a later boundary",
            );
            InterruptingDelivery {
                state: ProbeDeliveryState::Queued,
                interrupt,
                attempts,
                detail: Some(format!(
                    "{reason}; the probe was re-queued for the worker's next boundary"
                )),
            }
        }
        super::probes::ProbeRequeueOutcome::Withdrawn => {
            tracing::info!(
                run_id,
                probe_id = %probe_id,
                reason,
                "interrupting probe delivery could not write; the notice cancelled out with a later edit",
            );
            InterruptingDelivery {
                state: ProbeDeliveryState::Dropped,
                interrupt,
                attempts,
                detail: Some(format!(
                    "{reason}; a later edit put the task back as the worker last saw it, so there was nothing left to tell it"
                )),
            }
        }
        super::probes::ProbeRequeueOutcome::Abandoned => {
            let detail =
                format!("{reason}, and the run had already been released, so there was nothing to retry against");
            server_state
                .surface_undelivered_probe(run_id, &probe_id, ProbeDeliveryState::Abandoned, &detail)
                .await;
            InterruptingDelivery {
                state: ProbeDeliveryState::Abandoned,
                interrupt,
                attempts,
                detail: Some(detail),
            }
        }
    }
}

/// Settle a probe whose interrupt phase failed. Nothing was written, so this
/// is terminal: no reply can arrive to correct it.
async fn settle_interrupt_failure(
    server_state: &ServerState,
    run_id: &str,
    mut probe: PendingProbe,
    failure: InterruptFailure,
) -> InterruptingDelivery {
    let probe_id = probe.probe_id.clone();
    if failure.outcome == ProbeInterruptOutcome::DriverCannotInterrupt {
        tracing::error!(
            run_id,
            probe_id = %probe_id,
            detail = %failure.detail,
            "driver could not be interrupted; the probe waits for the next turn boundary",
        );
        // The caller was told this probe waits for a turn boundary, so the
        // dispatcher must not hand it straight back to a mid-turn PostToolUse.
        // Without this, every tool call re-attempts the same doomed interrupt.
        probe.requires_turn_boundary = true;
        return requeue_after_write_declined(
            server_state,
            run_id,
            probe,
            failure.outcome,
            failure.attempts,
            &failure.detail,
        )
        .await;
    }
    if super::pane_provider_limit::ProviderLimitDialogOnScreen::is_provider_limit_detail(&failure.detail) {
        if super::pane_provider_limit::ProviderLimitDialogOnScreen::is_requeue_failed_detail(&failure.detail) {
            return requeue_after_write_declined(
                server_state,
                run_id,
                probe,
                failure.outcome,
                failure.attempts,
                &failure.detail,
            )
            .await;
        }
        let state = server_state
            .settle_provider_limited_probe(run_id, &probe_id, failure.detail.clone())
            .await;
        return InterruptingDelivery {
            state,
            interrupt: failure.outcome,
            attempts: failure.attempts,
            detail: Some(failure.detail),
        };
    }
    // Drop the claim without re-queuing the same probe: it is settled
    // terminally, and leaving it in the pending queue would have a later
    // boundary deliver text the caller has already been told did not arrive.
    // A `[task-update]` notice still has to reach the worker, so the edit
    // goes back on the queue in the same critical section as the claim
    // release — then async notification runs.
    let state = if failure.worker_gone {
        ProbeDeliveryState::Abandoned
    } else {
        ProbeDeliveryState::InterruptFailed
    };
    let deferred_completion = if let ProbeOrigin::TaskUpdate(edit) = probe.origin
        && crate::app::task_update_notice::goes_back_on_the_queue_after(state)
    {
        server_state.release_claim_and_requeue_task_update(run_id, &probe_id, edit)
    } else {
        server_state
            .take_in_flight_probe_if(run_id, &probe_id, |_| true)
            .is_some_and(|claim| claim.deferred_completion)
    };
    tracing::warn!(
        run_id,
        probe_id = %probe_id,
        interrupt = failure.outcome.as_str(),
        attempts = failure.attempts,
        state = state.as_str(),
        detail = %failure.detail,
        "interrupting probe delivery failed before anything was written into the pane",
    );
    server_state.set_probe_lifecycle_detail(&probe_id, state, Some(failure.detail.clone()));
    server_state
        .surface_undelivered_probe(run_id, &probe_id, state, &failure.detail)
        .await;
    if deferred_completion {
        server_state.completion_handler.on_stop(run_id).await;
    }
    InterruptingDelivery::failed(failure.outcome, failure.attempts, failure.detail)
}

/// The run's pane was gone before delivery even started.
///
/// Drains and surfaces the run's **whole** queue, not just this probe: the
/// pane is gone, so every probe still waiting on it is equally undeliverable,
/// and settling only the one the caller asked about would leave its siblings
/// reading `queued` forever with nothing left to deliver them.
async fn abandon_before_write(
    server_state: &ServerState,
    run_id: &str,
    probe_id: &str,
    cause: &str,
) -> InterruptingDelivery {
    let drained = server_state.abandon_pending_probes_for_terminated_run(run_id, cause);
    server_state
        .surface_undelivered_probes(run_id, &drained, ProbeDeliveryState::Abandoned, cause)
        .await;
    if !drained.iter().any(|id| id == probe_id) {
        // The caller's own probe was not in the queue (already claimed and
        // settled elsewhere, or drained by a concurrent teardown). Surface it
        // explicitly so the answer we are about to give is backed by a record.
        server_state
            .surface_undelivered_probe(run_id, probe_id, ProbeDeliveryState::Abandoned, cause)
            .await;
    }
    InterruptingDelivery {
        state: ProbeDeliveryState::Abandoned,
        interrupt: ProbeInterruptOutcome::WorkerGone,
        attempts: 0,
        detail: Some(cause.to_owned()),
    }
}

/// Another dispatch path claimed the probe (or the run's delivery slot)
/// first. Report the probe's own recorded state rather than inventing one.
///
/// When that other path is in the middle of delivering *this* probe (the
/// in-flight slot names `probe_id` and the lifecycle is still `Queued` /
/// `Injected`), wait for it to record an outcome so the interrupting RPC
/// does not answer `queued` for a write that is already in flight — the
/// shape that made a delivered probe look like a lost one.
async fn raced_to_another_dispatcher(server_state: &ServerState, run_id: &str, probe_id: &str) -> InterruptingDelivery {
    let in_flight_id = server_state.in_flight_probe_id(run_id);
    let state = if in_flight_id.as_deref() == Some(probe_id) {
        wait_for_other_path_to_settle(server_state, probe_id).await
    } else {
        server_state
            .probe_lifecycle_state(probe_id)
            .unwrap_or(ProbeDeliveryState::Queued)
    };
    tracing::info!(
        run_id,
        probe_id,
        state = state.as_str(),
        in_flight = in_flight_id.as_deref(),
        "interrupting probe delivery could not claim the probe; another dispatch path holds it or \
         the run's delivery slot",
    );
    InterruptingDelivery {
        state,
        interrupt: ProbeInterruptOutcome::NotAttempted,
        attempts: 0,
        detail: Some(
            "another delivery path claimed this probe (or the run's single in-flight slot) before \
             the interrupt could run; its state above is what that path recorded"
                .to_owned(),
        ),
    }
}

/// Poll `probe_id`'s lifecycle until it leaves `Queued`/`Injected`, or until
/// [`OTHER_PATH_SETTLE_TIMEOUT`]. The other path has already claimed this
/// probe; we are only waiting to report the outcome it records.
async fn wait_for_other_path_to_settle(server_state: &ServerState, probe_id: &str) -> ProbeDeliveryState {
    const POLL: Duration = Duration::from_millis(50);
    let deadline = tokio::time::Instant::now() + OTHER_PATH_SETTLE_TIMEOUT;
    loop {
        let state = server_state
            .probe_lifecycle_state(probe_id)
            .unwrap_or(ProbeDeliveryState::Queued);
        if !state.is_in_progress() {
            return state;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return state;
        }
        tokio::time::sleep(POLL.min(deadline.saturating_duration_since(now))).await;
    }
}
