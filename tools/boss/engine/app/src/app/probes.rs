//! Probe queueing and lifecycle tracking.
//!
//! A *probe* is a question the coordinator (or the completion handler)
//! injects into a live worker's pane, delivered at the earliest point that
//! pane will take a write — during the `ProbeRun` call itself for a pane in a
//! writable posture, otherwise at a `PostToolUse` or `Stop` boundary. This
//! module owns the per-run pending queue, the single in-flight slot awaiting
//! a reply, and the observable [`ProbeDeliveryState`] each probe id moves
//! through.
//!
//! **The invariant this module owns:** `pending_probes` and `probe_lifecycle`
//! must never disagree. A probe id in `probe_lifecycle` at `Queued` is a live
//! promise that some dispatch path still holds the probe and intends to
//! deliver it. So a probe may only leave the pending queue by being
//! dispatched (which records what happened to it) or through
//! [`ServerState::drain_pending_probes`] (which settles it at an
//! undeliverable state and says why). A bare `pending_probes.remove(run_id)`
//! leaves the promise standing with nothing behind it: `probe_lifecycle`
//! keeps reading `Queued` even though nothing will ever deliver or drain the
//! probe again, so `bossctl probe-status` reports it as still on its way
//! indefinitely.

use super::*;

use boss_engine_completion::NudgeDelivery;
use boss_work_db::CreateAttentionItemInput;

pub use boss_engine_storage_values::attention_kinds::PROBE_UNDELIVERED_ATTENTION_KIND;

/// Adapter so the completion handler can queue probes onto
/// `ServerState::pending_probes` without depending on `ServerState`
/// directly. Same late-bind dance as `ServerStatePaneReleaser` — the
/// completion handler is built before the `Arc<ServerState>` exists,
/// then `set_server_state` plumbs the upgrade target in. A probe queued
/// through this adapter is queued from inside a `Stop` fan-out, and
/// `dispatch_probe_on_stop` — which runs later in that same fan-out —
/// types it into the pane via tmux `send-keys` as if the user had typed it.
#[derive(Default)]
pub(super) struct ServerStateProbeQueuer {
    server: std::sync::OnceLock<Weak<ServerState>>,
    /// The most recent engine nudge per run and whether an interrupting
    /// delivery task currently owns it. `deliver_queued_probes_now` consults
    /// this instead of inferring ownership from the worker's posture at the
    /// moment it runs, which can differ from the posture `queue_probe` saw.
    ///
    /// The entry outlives the delivery attempt: it is how
    /// [`ProbeQueuer::nudge_delivery`] finds the nudge whose fate the ladder
    /// is asking about. It is dropped once that nudge is known to have
    /// arrived, and replaced when the next one is queued.
    nudges: Arc<StdMutex<HashMap<String, QueuedNudge>>>,
}

#[derive(Debug, Clone)]
struct QueuedNudge {
    probe_id: String,
    /// True while a spawned `deliver_probe_interrupting` task is responsible
    /// for delivering `probe_id`.
    interrupt_owned: bool,
}

impl ServerStateProbeQueuer {
    pub(super) fn set_server_state(&self, weak: Weak<ServerState>) {
        let _ = self.server.set(weak);
    }

    fn worker_is_busy(server: &ServerState, run_id: &str) -> bool {
        server
            .worker_registry
            .slot_for_run(run_id)
            .is_some_and(|slot| server.pane_input_posture_for_run(run_id, slot) == PaneInputPosture::MidTurnBuffered)
    }

    /// Run the interrupting delivery for `probe_id` on a detached task, and
    /// release the nudge's ownership when it finishes. The caller must already
    /// have marked the nudge `interrupt_owned`.
    fn spawn_interrupting_delivery(&self, server: Arc<ServerState>, run_id: String, probe_id: String) {
        let nudges = self.nudges.clone();
        boss_task_scope::spawn(async move { deliver_owned_nudge(&nudges, &server, &run_id, &probe_id).await });
    }
}

/// Run the interrupting delivery for a nudge this caller owns, then release
/// the ownership (unless a newer nudge has replaced it meanwhile). The record
/// itself stays: the nudge's fate is still to be read.
async fn deliver_owned_nudge(
    nudges: &StdMutex<HashMap<String, QueuedNudge>>,
    server: &ServerState,
    run_id: &str,
    probe_id: &str,
) {
    super::probe_interrupt::deliver_probe_interrupting(server, run_id, probe_id).await;
    let mut guard = nudges.lock().expect("queuer nudges mutex poisoned");
    if let Some(nudge) = guard.get_mut(run_id).filter(|nudge| nudge.probe_id == probe_id) {
        nudge.interrupt_owned = false;
    }
}

impl ProbeQueuer for ServerStateProbeQueuer {
    fn clear_pending_turn_boundary_probes(&self, run_id: &str, reason: &str) -> bool {
        self.server.get().and_then(Weak::upgrade).is_some_and(|server| {
            !server
                .drain_pending_probes_matching(run_id, ProbeDeliveryState::Dropped, reason, |probe| {
                    probe.requires_turn_boundary
                })
                .is_empty()
        })
    }

    fn clear_pending_declaration_probes(&self, run_id: &str, reason: &str) -> bool {
        self.server.get().and_then(Weak::upgrade).is_some_and(|server| {
            !server
                .drain_pending_probes_matching(run_id, ProbeDeliveryState::Dropped, reason, |probe| {
                    probe.requires_turn_boundary || probe.origin == ProbeOrigin::Declaration
                })
                .is_empty()
        })
    }

    fn has_pending_turn_boundary_probe(&self, run_id: &str) -> bool {
        self.server
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|server| server.has_pending_turn_boundary_probe(run_id))
    }

    fn retry_pending_turn_boundary_probe(&self, run_id: &str) {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return;
        };
        if !server.has_pending_turn_boundary_probe(run_id) {
            return;
        }
        if server
            .wait_registry
            .active(run_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_some()
        {
            return;
        }
        if !server
            .live_worker_states
            .declaration_activity_for_run(run_id)
            .is_some_and(|activity| activity.at_turn_boundary && !activity.tool_in_flight)
        {
            return;
        }
        if server.has_blocking_probe_for_declaration(run_id) {
            return;
        }
        let run_id = run_id.to_owned();
        boss_task_scope::spawn(async move {
            super::worker_events::dispatch_probe_now(&server, &run_id).await;
        });
    }

    fn can_queue_turn_boundary_probe(&self, run_id: &str) -> bool {
        self.server.get().and_then(Weak::upgrade).is_some_and(|server| {
            !server.has_pending_probe(run_id)
                && !server.has_blocking_probe_for_declaration(run_id)
                && server
                    .live_worker_states
                    .declaration_activity_for_run(run_id)
                    .is_some_and(|activity| activity.at_turn_boundary)
        })
    }

    fn queue_probe_at_turn_boundary(&self, run_id: &str, text: &str) -> bool {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return false;
        };
        if server.has_pending_probe(run_id) || server.has_blocking_probe_for_declaration(run_id) {
            return false;
        }
        server.queue_probe_inner(
            run_id.to_owned(),
            text.to_owned(),
            false,
            false,
            QueueOptions {
                origin: ProbeOrigin::Requested,
                interrupt: false,
                requires_turn_boundary: true,
            },
        );
        let run_id = run_id.to_owned();
        // This path never takes interrupt ownership. Reservation checks the
        // real turn state again, including when a resumed hook races us.
        boss_task_scope::spawn(async move {
            super::worker_events::dispatch_probe_now(&server, &run_id).await;
        });
        true
    }

    fn queue_probe_without_turn_boundary(&self, run_id: &str, text: &str) -> bool {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return false;
        };
        // One question at a time: never stack this behind a probe that is
        // still queued or that the worker is still answering.
        if server.has_pending_probe(run_id) || server.has_blocking_probe_for_declaration(run_id) {
            return false;
        }
        let probe_id = server.queue_probe_inner(
            run_id.to_owned(),
            text.to_owned(),
            false,
            false,
            QueueOptions {
                origin: ProbeOrigin::Declaration,
                interrupt: false,
                requires_turn_boundary: false,
            },
        );
        self.nudges.lock().expect("queuer nudges mutex poisoned").insert(
            run_id.to_owned(),
            QueuedNudge {
                probe_id,
                interrupt_owned: false,
            },
        );
        let run_id = run_id.to_owned();
        // Never interrupts. The posture guard writes it into a parked prompt
        // or a composer the driver buffers mid-turn, and otherwise leaves it
        // queued for the driver's next tool or Stop boundary.
        boss_task_scope::spawn(async move {
            super::worker_events::dispatch_probe_now(&server, &run_id).await;
        });
        true
    }

    fn retry_probe_without_turn_boundary(&self, run_id: &str) {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return;
        };
        let run_id = run_id.to_owned();
        boss_task_scope::spawn(async move {
            super::worker_events::dispatch_probe_now(&server, &run_id).await;
        });
    }

    fn queue_probe(&self, run_id: &str, text: &str) {
        let Some(weak) = self.server.get() else {
            tracing::warn!(run_id, "probe queuer called before server state was bound");
            return;
        };
        let Some(server) = weak.upgrade() else {
            tracing::debug!(run_id, "probe queuer: server state already dropped");
            return;
        };
        // Keep the specific id: an older --no-interrupt probe must not be
        // substituted for this nudge when the worker is busy. Queued as the
        // engine's own message, so the interrupt below cuts short the
        // worker's own turn but never the reply turn of another probe.
        let probe_id = server.queue_engine_probe(run_id.to_owned(), text.to_owned(), ProbeOrigin::AutoNudge);
        let busy = Self::worker_is_busy(&server, run_id);
        self.nudges.lock().expect("queuer nudges mutex poisoned").insert(
            run_id.to_owned(),
            QueuedNudge {
                probe_id: probe_id.clone(),
                interrupt_owned: busy,
            },
        );
        if busy {
            self.spawn_interrupting_delivery(server, run_id.to_owned(), probe_id);
        }
    }

    fn clear_pending_probes(&self, run_id: &str, reason: &str) {
        let Some(weak) = self.server.get() else {
            tracing::warn!(run_id, "probe queuer called before server state was bound");
            return;
        };
        let Some(server) = weak.upgrade() else {
            tracing::debug!(run_id, "probe queuer: server state already dropped");
            return;
        };
        server.clear_pending_probes(run_id, reason);
    }

    /// Deliver parked workers through the ordinary immediate path. A nudge
    /// whose interrupting delivery task already owns it is left to that task
    /// rather than raced with a composer write. A nudge queued while the
    /// worker was parked that finds the worker busy by the time this runs
    /// takes over the interrupt itself, so it is not left waiting behind a
    /// long tool call. Drivers that reject mid-turn input keep waiting for
    /// their boundary.
    ///
    /// Spawned rather than awaited because [`ProbeQueuer`] is a sync trait
    /// and this is fire-and-forget by contract: the caller does not wait for
    /// the outcome, it reads the nudge's fate from [`Self::nudge_delivery`]
    /// the next time it has a decision to make. `dispatch_probe_now` logs and
    /// names every exit itself, so a failed or refused delivery still leaves
    /// a trace, and an undeliverable probe stays queued rather than being
    /// dropped.
    fn deliver_queued_probes_now(&self, run_id: &str) {
        let Some(weak) = self.server.get() else {
            tracing::warn!(run_id, "probe queuer called before server state was bound");
            return;
        };
        let Some(server) = weak.upgrade() else {
            tracing::debug!(run_id, "probe queuer: server state already dropped");
            return;
        };
        let run_id = run_id.to_owned();
        let nudges = self.nudges.clone();
        boss_task_scope::spawn(async move {
            // Decide under one lock so exactly one task owns the nudge.
            let takeover = {
                let mut guard = nudges.lock().expect("queuer nudges mutex poisoned");
                match guard.get_mut(&run_id) {
                    Some(nudge) if nudge.interrupt_owned => {
                        // queue_probe's interrupt task owns this nudge.
                        tracing::debug!(
                            run_id,
                            "probe queuer: nudge is owned by its scheduled interrupt delivery"
                        );
                        return;
                    }
                    Some(nudge)
                        if Self::worker_is_busy(&server, &run_id)
                            && server.probe_lifecycle_state(&nudge.probe_id) == Some(ProbeDeliveryState::Queued)
                            && server
                                .probe_record(&nudge.probe_id)
                                .is_some_and(|record| record.origin != ProbeOrigin::Declaration) =>
                    {
                        nudge.interrupt_owned = true;
                        Some(nudge.probe_id.clone())
                    }
                    _ => None,
                }
            };
            if let Some(probe_id) = takeover {
                tracing::debug!(
                    run_id,
                    probe_id,
                    "probe queuer: worker went busy after the nudge was queued; interrupting"
                );
                deliver_owned_nudge(&nudges, &server, &run_id, &probe_id).await;
                return;
            }
            let outcome = super::worker_events::dispatch_probe_now(&server, &run_id).await;
            tracing::debug!(
                run_id,
                ?outcome,
                "probe queuer: out-of-band delivery attempted for a sweep-driven nudge",
            );
        });
    }

    /// Read the fate of the run's most recent nudge off its own delivery
    /// record, which every dispatch path already keeps.
    ///
    /// Keyed to the nudge's probe id rather than to whatever the dispatcher
    /// last did for the run, so another probe's outcome is never mistaken for
    /// the nudge's: a coordinator probe that was abandoned says nothing about
    /// whether the worker saw the nudge queued behind it.
    fn nudge_delivery(&self, run_id: &str) -> NudgeDelivery {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return NudgeDelivery::Settled;
        };
        let mut guard = self.nudges.lock().expect("queuer nudges mutex poisoned");
        let Some(nudge) = guard.get(run_id) else {
            return NudgeDelivery::Settled;
        };
        let nudge_id = nudge.probe_id.clone();
        let Some(record) = server.probe_record(&nudge_id) else {
            guard.remove(run_id);
            return NudgeDelivery::Settled;
        };
        match record.state {
            // Waiting for a boundary, or written and waiting for the driver
            // to start a turn on it. Either way the worker has not been shown
            // it yet and the engine still intends that it will be.
            ProbeDeliveryState::Queued | ProbeDeliveryState::Injected | ProbeDeliveryState::Buffered => {
                NudgeDelivery::Pending { nudge_id }
            }
            // Written after an interrupt and recorded on the strength of the
            // write alone; the turn it should start has not been seen yet.
            ProbeDeliveryState::Consumed if record.resumed != Some(ProbeResumeEvidence::Confirmed) => {
                NudgeDelivery::Pending { nudge_id }
            }
            // Keep `nudges` populated while the worker is still inside the
            // nudge's reply turn (`Consumed`): if a subsequent
            // engine probe interrupts that turn before `Replied`, the next
            // evaluation must observe `Displaced` rather than mistaking the
            // interrupted nudge for an answered one.
            ProbeDeliveryState::Consumed => NudgeDelivery::Settled,
            ProbeDeliveryState::Replied => {
                guard.remove(run_id);
                NudgeDelivery::Settled
            }
            // Never written. `InterruptFailed` is a worker too busy to be cut
            // short, which says nothing against its pane: a boundary is
            // coming, and failing a working worker for it would be wrong.
            ProbeDeliveryState::Dropped | ProbeDeliveryState::InterruptFailed => NudgeDelivery::Withdrawn { nudge_id },
            // A displaced nudge settles `Orphaned`, or `Unconfirmed` when its
            // text was still buffered. Neither is a delivery failure.
            ProbeDeliveryState::Unconfirmed | ProbeDeliveryState::Orphaned if record.displaced_by_probe.is_some() => {
                NudgeDelivery::Displaced {
                    nudge_id,
                    was_submitted: record.submitted == Some(true)
                        && record.resumed == Some(ProbeResumeEvidence::Confirmed),
                    by_probe_id: record.displaced_by_probe.unwrap_or_default(),
                }
            }
            ProbeDeliveryState::Unconfirmed
            | ProbeDeliveryState::Abandoned
            | ProbeDeliveryState::Orphaned
            | ProbeDeliveryState::Undeliverable => NudgeDelivery::Failed {
                detail: record.detail.unwrap_or_else(|| {
                    format!(
                        "the nudge settled {} without reaching the worker",
                        record.state.as_str()
                    )
                }),
                nudge_id,
            },
        }
    }

    fn withdraw_nudge(&self, run_id: &str, reason: &str) -> bool {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return false;
        };
        let nudge_id = self
            .nudges
            .lock()
            .expect("queuer nudges mutex poisoned")
            .get(run_id)
            .map(|nudge| nudge.probe_id.clone());
        nudge_id.is_some_and(|nudge_id| server.drop_pending_probe(run_id, &nudge_id, reason))
    }
}

/// Why one call into a probe-dispatch path ended the way it did.
///
/// Returned by every `dispatch_probe_*` function and logged by that function
/// before it returns, so there is no exit from the dispatch path that leaves
/// no trace. The value exists on top of the log line because a test asserting
/// "the `None` branch was taken" should not have to parse `tracing` output.
///
/// The reason this is an explicit type rather than a bare `return`: a silent
/// exit (writing nothing to the trace) makes "the dispatcher never ran" and
/// "it ran and found an empty queue" indistinguishable from the outside —
/// which is exactly the difference between a bug being upstream or
/// downstream of this function. Every branch, including the routine
/// `NothingQueued` case, names itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeDispatchOutcome {
    /// The hook event was not a delivery boundary for this path (wrong event
    /// kind, or a driver whose `Stop` is not a turn boundary).
    NotADeliveryBoundary,
    /// The hook event carried no `run_id`, so no queue could be identified.
    NoRunId,
    /// Nothing was queued for the run. The overwhelmingly common outcome —
    /// most boundaries have no probe waiting.
    NothingQueued,
    /// Probes are queued but the run has no slot mapping, so there is no pane
    /// to write into. They stay queued for a later boundary.
    NoSlotMapping,
    /// Probes are queued but the `(activity, driver)` pair admits no write.
    /// They stay queued (fail closed — never write into a non-consuming
    /// foreground process).
    PostureRefused,
    /// A probe is already in flight for the run and still owes a
    /// `ProbeReplied`. The queue is left alone so the single in-flight slot
    /// is not overwritten; it drains after the next turn boundary.
    AlreadyInFlight,
    /// The queue was non-empty at the pre-pop peek and empty at the pop:
    /// another dispatch path won the race. Anomalous but not a loss — the
    /// winner owns the probe and records its outcome.
    RacedToEmpty,
    /// A probe was popped and dispatched; the value is the delivery state
    /// recorded for it. That state may be an undeliverable one (e.g.
    /// `Abandoned`) recorded without a successful delivery — this variant
    /// only means the probe left the queue through this call, not that it
    /// reached the pane.
    Dispatched(ProbeDeliveryState),
    /// A probe was popped, the write failed, and it was pushed back onto the
    /// front of the queue with its id intact for the next boundary.
    RequeuedAfterFailure,
}

/// What putting a claimed probe back on the queue did.
///
/// Distinct from a boolean so a cancel-out (`Withdrawn`) is not reported as a
/// requeue: the probe is in no queue and its record is
/// [`ProbeDeliveryState::Dropped`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeRequeueOutcome {
    /// The probe is at the front of the run's queue again, same id.
    Requeued,
    /// The returning notice and a notice queued meanwhile cancelled out.
    /// Neither is on the queue; both records are [`ProbeDeliveryState::Dropped`].
    Withdrawn,
    /// The run is gone, so the probe was settled [`ProbeDeliveryState::Abandoned`]
    /// instead of being queued against nothing that will drain it.
    Abandoned,
}

/// Claim release plus the queue transition, returned together because they
/// happen in one critical section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReleasedReservation {
    pub(super) outcome: ProbeRequeueOutcome,
    pub(super) deferred_completion: bool,
}

fn claim_is_terminal(records: &HashMap<String, ProbeRecord>, probe_id: &str) -> bool {
    records.get(probe_id).is_some_and(|record| record.state.is_terminal())
}

/// Drop terminal entries from a predecessor chain so a dead nested claim
/// cannot become the run's top slot again.
fn strip_terminal_claim_links(
    mut claim: Box<InFlightProbe>,
    records: &HashMap<String, ProbeRecord>,
) -> Option<Box<InFlightProbe>> {
    claim.previous_reply = claim
        .previous_reply
        .and_then(|previous| strip_terminal_claim_links(previous, records));
    if claim_is_terminal(records, &claim.probe_id) {
        claim.previous_reply
    } else {
        Some(claim)
    }
}

fn restore_live_predecessor(
    claims: &mut HashMap<String, InFlightProbe>,
    records: &HashMap<String, ProbeRecord>,
    run_id: &str,
    previous: Option<Box<InFlightProbe>>,
) {
    if let Some(claim) = previous.and_then(|claim| strip_terminal_claim_links(claim, records)) {
        claims.insert(run_id.to_owned(), *claim);
    }
}

fn find_awaiting_in_chain_mut<'a>(claim: &'a mut InFlightProbe, probe_id: &str) -> Option<&'a mut InFlightProbe> {
    let mut current = Some(claim);
    while let Some(entry) = current {
        if entry.probe_id == probe_id && entry.awaiting_turn_start {
            return Some(entry);
        }
        current = entry.previous_reply.as_deref_mut();
    }
    None
}

/// Unlink `probe_id` from anywhere in the run's claim chain, the way
/// [`ServerState::finish_previous_probe_reply`] walks predecessors, and never
/// restore a terminal entry as the top claim.
pub(super) fn unlink_probe_from_claim_chain(
    claims: &mut HashMap<String, InFlightProbe>,
    records: &HashMap<String, ProbeRecord>,
    run_id: &str,
    probe_id: &str,
) -> Option<InFlightProbe> {
    let mut claim = claims.remove(run_id)?;
    if claim.probe_id == probe_id {
        restore_live_predecessor(claims, records, run_id, claim.previous_reply.take());
        return Some(claim);
    }
    let mut link = &mut claim.previous_reply;
    let mut taken = None;
    while link.is_some() {
        if link.as_ref().is_some_and(|reply| reply.probe_id == probe_id) {
            let mut reply = link.take().expect("reply link was present");
            *link = reply.previous_reply.take();
            taken = Some(*reply);
            break;
        }
        link = &mut link.as_mut().expect("reply link was present").previous_reply;
    }
    restore_live_predecessor(claims, records, run_id, Some(Box::new(claim)));
    taken
}

fn take_matching_in_flight_claim(
    claims: &mut HashMap<String, InFlightProbe>,
    records: &HashMap<String, ProbeRecord>,
    run_id: &str,
    probe_id: &str,
) -> Option<InFlightProbe> {
    if claims.get(run_id)?.probe_id != probe_id || claims.get(run_id)?.reply_reading {
        return None;
    }
    let mut claim = claims.remove(run_id)?;
    restore_live_predecessor(claims, records, run_id, claim.previous_reply.take());
    Some(claim)
}

impl ProbeDispatchOutcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::NotADeliveryBoundary => "not_a_delivery_boundary",
            Self::NoRunId => "no_run_id",
            Self::NothingQueued => "nothing_queued",
            Self::NoSlotMapping => "no_slot_mapping",
            Self::PostureRefused => "posture_refused",
            Self::AlreadyInFlight => "already_in_flight",
            Self::RacedToEmpty => "raced_to_empty",
            Self::Dispatched(_) => "dispatched",
            Self::RequeuedAfterFailure => "requeued_after_failure",
        }
    }
}

/// Delivery options for [`BossServer::queue_probe_inner`], grouped to keep
/// its argument list small.
pub(super) struct QueueOptions {
    pub(super) origin: ProbeOrigin,
    pub(super) interrupt: bool,
    pub(super) requires_turn_boundary: bool,
}

/// Who is behind a queued probe. It decides one thing: whether delivering the
/// probe may cut short the reply turn of a probe the worker is already
/// answering.
///
/// The engine sends a worker messages on its own initiative — the completion
/// ladder's auto-nudges and the `[task-update]` notices a work-item edit
/// produces — and those must never preempt each other: an auto-nudge whose
/// reply turn the engine itself interrupted would be settled `Orphaned`, read
/// by the ladder as a failed delivery, and three of them fail a healthy
/// worker (see "One ordered path for the engine's own messages" in
/// `tools/boss/docs/worker-liveness-contract.md`). So an engine-originated
/// probe takes its turn in the run's queue behind whatever holds the
/// in-flight slot, and only a delivery somebody explicitly asked for keeps
/// the right to displace a submitted probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProbeOrigin {
    /// A delivery somebody asked for: `bossctl probe`, `bossctl agents send`,
    /// the coordinator. Its interrupting form may displace a probe that was
    /// already submitted and only awaits its reply.
    Requested,
    /// A completion question allowed without a Stop, but never during a wait.
    Declaration,
    /// An auto-nudge from the completion ladder.
    AutoNudge,
    /// A diagnostic asking a silent worker to declare a wait. Interrupt is
    /// reserved for drivers that reject mid-turn pane input.
    HungWait,
    /// A `[task-update]` notice. Carries the edit it describes so a later
    /// edit can be folded into it while it is still queued.
    TaskUpdate(super::task_update_notice::TaskEdit),
}

impl ProbeOrigin {
    /// True for a message the engine sends on its own initiative.
    pub(super) fn is_engine_originated(&self) -> bool {
        !matches!(self, Self::Requested)
    }
}

/// One queued probe that has not yet been dispatched into the worker.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct PendingProbe {
    pub(super) probe_id: String,
    pub(super) text: String,
    pub(super) origin: ProbeOrigin,
    /// Preserve the caller's delivery contract across competing dispatchers.
    pub(super) interrupt: bool,
    pub(super) deadline: tokio::time::Instant,
    /// The probe is a completion question that waits for a real turn boundary.
    #[builder(default)]
    pub(super) requires_turn_boundary: bool,
}

/// What [`ServerState::queue_task_update_probe`] did with an edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TaskUpdateQueued {
    /// No notice was waiting for the run: a new probe was queued.
    Queued(String),
    /// A notice was still waiting: it now describes both edits, under the
    /// probe id it already had.
    Folded(String),
    /// A notice was still waiting and the edits cancel out — the task reads
    /// as it did when the worker last saw it — so the notice was withdrawn.
    Cancelled(String),
}

/// One probe that has been written into the worker's pane and is
/// waiting for the next `Stop` boundary so we can emit
/// `FrontendEvent::ProbeReplied` with the assistant turn that
/// landed in the transcript afterwards.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct InFlightProbe {
    /// A delivered declaration ask may yield its reply slot to the next
    /// bounded ask while the worker remains at Stop, retaining its reply.
    #[builder(default)]
    requires_turn_boundary: bool,
    /// A Stop reader holds this snapshot; keep it tracked until that read settles.
    #[builder(default)]
    reply_reading: bool,
    /// Earlier submitted reply contract retained across a new delivery claim.
    pub(super) previous_reply: Option<Box<InFlightProbe>>,
    pub(super) probe_id: String,
    /// Transcript path captured at dispatch time. Stashing it here
    /// (rather than re-querying `WorkRun` on the follow-up Stop)
    /// keeps reply extraction tied to the file the worker was
    /// actually writing when the probe landed, even if the run row
    /// is later updated to point elsewhere.
    pub(super) transcript_path: Option<String>,
    /// Bytes-on-disk size of the transcript at dispatch time. The
    /// follow-up Stop reads `[offset_bytes..len]` and parses each
    /// new JSONL line — anything earlier already pre-dated the probe
    /// and isn't part of the reply.
    pub(super) offset_bytes: u64,
    /// Exclusive upper bound of this probe's reply window. Set when a
    /// replacement probe displaces it: anything the transcript gains from the
    /// replacement's own snapshot onward answers the replacement, not this probe.
    pub(super) end_offset: Option<u64>,
    /// The probe was written into a pane the worker was parked at, and the
    /// engine has not yet seen the driver start a turn on it. Cleared by the
    /// first main-session turn start for the run; see
    /// [`super::parked_delivery`].
    #[builder(default)]
    awaiting_turn_start: bool,
    /// A turn boundary arrived while the claim still awaited evidence, so the
    /// reply reader refused it; confirmation must finish that boundary's work.
    #[builder(default)]
    stop_seen_while_awaiting: bool,
    /// Text whose submission must be proved before releasing verification.
    pub(super) awaiting_turn_text: Option<String>,
    /// A Stop decision is waiting for this write to settle.
    #[builder(default)]
    pub(super) deferred_completion: bool,
    /// Claimed by [`super::probe_interrupt::deliver_probe_interrupting`].
    #[builder(default)]
    pub(super) interrupt_delivery: bool,
    /// An `Escape` interrupt was issued while the worker was `Working` and its
    /// turn-ending boundary has not yet been accounted for.
    #[builder(default)]
    pub(super) interrupt_boundary_pending: bool,
    /// Set while `inject_after_interrupt` is actively writing and verifying the
    /// post-interrupt prompt, before it settles to `Consumed` / `Buffered` /
    /// `awaiting_turn_start`.
    #[builder(default)]
    pub(super) writing_after_interrupt: bool,
    /// `ServerState::current_fanout_seq` captured immediately before the
    /// post-interrupt write begins; any `Stop` fan-out with `fanout_seq <=`
    /// this value started before the probe was written and belongs to the
    /// interrupted turn, not this probe's reply turn.
    pub(super) submitted_after_fanout_seq: Option<u64>,
    /// Ingress sequence of the `UserPromptSubmit` that confirmed this
    /// interrupting probe's write, when the event carried one. A turn boundary
    /// the worker emitted after it ends the probe's own reply turn, however
    /// late the engine applies it.
    pub(super) turn_started_ingress_seq: Option<u64>,
}

/// Everything the engine knows about one probe id after it was accepted:
/// which run it targets, whether it was urgent, how far delivery got, and
/// (optionally) an operator-facing note about how it got there.
///
/// The state itself is [`boss_protocol::ProbeDeliveryState`] — the same enum
/// the wire uses — so `bossctl probe-status` reports exactly what the engine
/// recorded, with no second vocabulary to keep in sync.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct ProbeRecord {
    pub(super) run_id: String,
    pub(super) urgent: bool,
    pub(super) state: ProbeDeliveryState,
    pub(super) detail: Option<String>,
    /// Structured evidence from the interrupting path: whether the text was
    /// written into the pane. `None` for probes that never went through it.
    pub(super) submitted: Option<bool>,
    /// Whether the worker was seen resuming on the submitted text.
    pub(super) resumed: Option<ProbeResumeEvidence>,
    /// When this probe's reply turn was cut short by a later interrupting
    /// probe, the displacing probe id. Distinguishes engine-initiated
    /// displacement from an unreachable pane in [`ServerStateProbeQueuer::nudge_delivery`].
    pub(super) displaced_by_probe: Option<String>,
    /// Copied from the queued probe so hung-wait terminal transitions can emit
    /// a durable dispatch event after the in-memory record would otherwise be
    /// the only place that knew the outcome.
    #[builder(default = ProbeOrigin::Requested)]
    pub(super) origin: ProbeOrigin,
    /// A settle path recorded `Unconfirmed` as this probe's final outcome and
    /// gave up its claim, so the delivery deadline has nothing left to expire.
    /// An `Unconfirmed` probe without this is still awaiting receipt.
    #[builder(default)]
    pub(super) settled_unconfirmed: bool,
    /// Current delivery deadline (refreshed when reserved after waiting behind
    /// another in-flight probe, bounded by `max_deadline`).
    pub(super) deadline: Option<tokio::time::Instant>,
    /// Hard upper bound on delivery lifetime from acceptance.
    pub(super) max_deadline: Option<tokio::time::Instant>,
    /// Active budget duration reported if the deadline expires.
    pub(super) deadline_budget: Option<Duration>,
}

/// States of a probe whose text was written into the pane and which only
/// awaits its reply (as opposed to `Queued`/`Injected`, where the write itself
/// is still in progress).
fn awaits_reply_after_submission(state: ProbeDeliveryState) -> bool {
    matches!(
        state,
        ProbeDeliveryState::Consumed | ProbeDeliveryState::Unconfirmed | ProbeDeliveryState::Orphaned
    )
}

impl ServerState {
    /// Record the structured submission evidence for an interrupting delivery
    /// on `probe_id`'s status record (see [`ProbeRecord::submitted`]).
    pub(super) fn set_probe_submission(&self, probe_id: &str, submitted: bool, resumed: Option<ProbeResumeEvidence>) {
        if let Some(record) = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get_mut(probe_id)
        {
            if record.state == ProbeDeliveryState::Undeliverable {
                return;
            }
            // A delayed transport result cannot undo positive turn evidence.
            if record.resumed == Some(ProbeResumeEvidence::Confirmed)
                && resumed == Some(ProbeResumeEvidence::Unconfirmed)
            {
                return;
            }
            record.submitted = Some(submitted);
            record.resumed = resumed;
        }
    }

    /// Record that `probe_id`'s text was written into the pane, leaving any
    /// evidence of what followed as it is: the turn the write starts can be
    /// seen before the write is recorded.
    pub(super) fn mark_probe_written(&self, probe_id: &str) {
        if let Some(record) = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get_mut(probe_id)
        {
            record.submitted = Some(true);
        }
    }

    /// Mark `run_id`'s claim on `probe_id` as a parked write that still owes
    /// evidence of a turn. Set before the write goes out, so a turn that
    /// starts while the keys are still being sent is not missed.
    pub(super) fn mark_in_flight_probe_awaiting_turn_start(&self, run_id: &str, probe_id: &str, text: &str) {
        if let Some(entry) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
            .filter(|entry| entry.probe_id == probe_id)
        {
            entry.awaiting_turn_start = true;
            entry.awaiting_turn_text = Some(text.to_owned());
        }
    }

    pub(super) fn defer_completion_for_parked_probe(&self, run_id: &str) {
        if let Some(claim) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
        {
            claim.deferred_completion = true;
        }
    }

    /// Snapshot only the top claim still awaiting evidence for its own text.
    pub(super) fn parked_probe_snapshot(&self, run_id: &str) -> Option<InFlightProbe> {
        self.pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get(run_id)
            .filter(|claim| claim.awaiting_turn_start)
            .cloned()
    }

    /// Every claim in the run's chain that still awaits submission evidence,
    /// top first, so a nested buffered notice can match its own prompt.
    pub(super) fn awaiting_probe_claims(&self, run_id: &str) -> Vec<InFlightProbe> {
        let claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let mut out = Vec::new();
        let mut current = claims.get(run_id);
        while let Some(claim) = current {
            if claim.awaiting_turn_start {
                out.push(claim.clone());
            }
            current = claim.previous_reply.as_deref();
        }
        out
    }

    /// Record that a turn boundary arrived while `run_id`'s claim awaited
    /// evidence that its parked write was submitted.
    pub(super) fn note_boundary_for_awaiting_probe(&self, run_id: &str) {
        if let Some(claim) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
            .filter(|claim| claim.awaiting_turn_start || claim.writing_after_interrupt)
            && self.probe_lifecycle_state(&claim.probe_id) != Some(ProbeDeliveryState::Buffered)
        {
            claim.stop_seen_while_awaiting = true;
        }
    }

    /// Settle verification while holding the claim and lifecycle locks in
    /// claim-first order, so a late timeout cannot overwrite confirmation.
    pub(super) fn settle_awaiting_probe(&self, run_id: &str, probe_id: &str, confirmed: bool, detail: String) -> bool {
        self.settle_awaiting_probe_inner(run_id, probe_id, confirmed, detail)
            .is_some()
    }

    /// As [`Self::settle_awaiting_probe`]; `Some` carries whether a turn
    /// boundary was seen while the claim awaited evidence.
    pub(super) fn settle_awaiting_probe_inner(
        &self,
        run_id: &str,
        probe_id: &str,
        confirmed: bool,
        detail: String,
    ) -> Option<bool> {
        let (settled_state, stop_seen) = {
            let mut claims = self
                .pane
                .in_flight_probes
                .lock()
                .expect("in_flight_probes mutex poisoned");
            let mut records = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            let outcome = {
                let claim = claims
                    .get_mut(run_id)
                    .and_then(|claim| find_awaiting_in_chain_mut(claim, probe_id))?;
                let record = records.get_mut(probe_id).filter(|record| {
                    matches!(
                        record.state,
                        ProbeDeliveryState::Injected | ProbeDeliveryState::Consumed | ProbeDeliveryState::Buffered
                    )
                })?;
                claim.awaiting_turn_start = false;
                if confirmed {
                    claim.interrupt_boundary_pending = false;
                }
                let stop_seen = !claim.writing_after_interrupt && std::mem::take(&mut claim.stop_seen_while_awaiting);
                record.state = if confirmed {
                    ProbeDeliveryState::Consumed
                } else {
                    ProbeDeliveryState::Unconfirmed
                };
                record.settled_unconfirmed = !confirmed;
                record.submitted = Some(true);
                record.resumed = Some(if confirmed {
                    ProbeResumeEvidence::Confirmed
                } else {
                    ProbeResumeEvidence::Unconfirmed
                });
                record.detail = Some(detail);
                Some((record.state, stop_seen))
            };
            let (settled_state, stop_seen) = outcome?;
            if !confirmed {
                unlink_probe_from_claim_chain(&mut claims, &records, run_id, probe_id);
            }
            (settled_state, stop_seen)
        };
        // Locks dropped: the side effects take their own.
        self.after_probe_lifecycle_change(probe_id, settled_state);
        if !confirmed {
            // A failed settlement never acknowledges a worker signal; free the
            // tag without resolving any attention item.
            self.pane
                .probe_worker_signal_resolution
                .lock()
                .expect("probe_worker_signal_resolution mutex poisoned")
                .remove(probe_id);
        }
        Some(stop_seen)
    }

    /// Recheck ownership, evidence and activity immediately before Return.
    pub(super) fn parked_probe_needs_return(&self, run_id: &str, probe_id: &str, slot_id: u8) -> bool {
        let claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        claims
            .get(run_id)
            .is_some_and(|claim| claim.probe_id == probe_id && claim.awaiting_turn_start)
            && records.get(probe_id).is_some_and(|record| {
                matches!(
                    record.state,
                    ProbeDeliveryState::Injected | ProbeDeliveryState::Consumed | ProbeDeliveryState::Buffered
                ) && record.resumed != Some(ProbeResumeEvidence::Confirmed)
            })
            && self.pane_typed_input_activity(slot_id) != Some(boss_protocol::WorkerActivity::Working)
    }

    /// Whether `run_id`'s claim on `probe_id` is a parked write still owing
    /// evidence of a turn.
    pub(super) fn probe_awaiting_turn_start(&self, run_id: &str, probe_id: &str) -> bool {
        let claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let mut current = claims.get(run_id);
        while let Some(entry) = current {
            if entry.probe_id == probe_id {
                return entry.awaiting_turn_start;
            }
            current = entry.previous_reply.as_deref();
        }
        false
    }

    /// The transcript snapshot taken when `probe_id` claimed `run_id`'s
    /// delivery slot, or `(None, 0)` when it no longer holds it.
    pub(super) fn in_flight_probe_snapshot(&self, run_id: &str, probe_id: &str) -> (Option<String>, u64) {
        self.pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get(run_id)
            .filter(|entry| entry.probe_id == probe_id)
            .map_or((None, 0), |entry| (entry.transcript_path.clone(), entry.offset_bytes))
    }

    /// True while an interrupting delivery holds `run_id`'s slot for a probe
    /// it has claimed and not yet finished submitting: either before the write
    /// starts (`Queued`) or while `inject_after_interrupt` is writing into the
    /// newly parked pane (`writing_after_interrupt`).
    pub(super) fn probe_claimed_ahead_of_its_write(&self, run_id: &str) -> bool {
        let claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let Some(claim) = claims.get(run_id) else {
            return false;
        };
        if claim.writing_after_interrupt {
            return true;
        }
        let probe_id = claim.probe_id.clone();
        drop(claims);
        self.probe_lifecycle_state(&probe_id) == Some(ProbeDeliveryState::Queued)
    }

    pub(super) fn mark_in_flight_probe_interrupting(&self, run_id: &str, probe_id: &str) {
        if let Some(claim) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
            .filter(|claim| claim.probe_id == probe_id)
        {
            claim.interrupt_delivery = true;
            claim.interrupt_boundary_pending = true;
        }
    }

    pub(super) fn clear_in_flight_probe_interrupt_boundary_pending(&self, run_id: &str, probe_id: &str) {
        if let Some(claim) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
            .filter(|claim| claim.probe_id == probe_id)
        {
            claim.interrupt_boundary_pending = false;
        }
    }

    /// The worker accepted an engine-written prompt (`ingress_seq` is that
    /// `UserPromptSubmit`'s place in its emission order). A driver that emits
    /// no boundary for an interrupted turn owes none from here on, so the next
    /// in-order boundary ends the probe's own turn.
    pub(super) fn clear_interrupt_boundary_on_prompt_submit(&self, run_id: &str, ingress_seq: Option<u64>) {
        if let Some(claim) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
        {
            claim.interrupt_boundary_pending = false;
            if claim.interrupt_delivery && claim.turn_started_ingress_seq.is_none() {
                claim.turn_started_ingress_seq = ingress_seq;
            }
        }
    }

    /// Atomically stamp the post-interrupt write window and advance lifecycle
    /// to `Injected` before keys are sent, so an already-draining `Stop` from
    /// the interrupted turn cannot mistake `Injected` for a completed probe
    /// reply turn.
    pub(super) fn begin_post_interrupt_probe_write(&self, run_id: &str, probe_id: &str) {
        let seq = self.current_fanout_seq();
        {
            let mut claims = self
                .pane
                .in_flight_probes
                .lock()
                .expect("in_flight_probes mutex poisoned");
            if let Some(claim) = claims.get_mut(run_id).filter(|claim| claim.probe_id == probe_id) {
                claim.writing_after_interrupt = true;
                claim.submitted_after_fanout_seq = Some(seq);
            }
            let mut records = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            if let Some(record) = records.get_mut(probe_id) {
                record.state = ProbeDeliveryState::Injected;
            }
        }
        self.after_probe_lifecycle_change(probe_id, ProbeDeliveryState::Injected);
    }

    pub(super) fn finish_post_interrupt_probe_write(
        &self,
        run_id: &str,
        probe_id: &str,
        clear_boundary_pending: bool,
    ) -> bool {
        if let Some(claim) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
            .filter(|claim| claim.probe_id == probe_id)
        {
            claim.writing_after_interrupt = false;
            if clear_boundary_pending {
                claim.interrupt_boundary_pending = false;
                claim.awaiting_turn_start = false;
            }
            return !claim.awaiting_turn_start && std::mem::take(&mut claim.stop_seen_while_awaiting);
        }
        false
    }

    /// Whether a turn-boundary fan-out (`fanout_seq`) belongs to the turn
    /// preceding an in-flight interrupting probe rather than the probe's own
    /// reply turn. Consumes `interrupt_boundary_pending` when matched.
    ///
    /// `stale_boundary` says the live-state reducer refused the boundary as
    /// out of order: the worker emitted it (at `boundary_ingress_seq`) before
    /// an event the engine has already applied. That only makes it the
    /// interrupted turn's late `Stop` for a run holding an interrupting claim;
    /// with no such claim an out-of-order boundary is handled like any other,
    /// so its completion decision and any probe reply it carries are not
    /// withheld with nothing scheduled to revisit them.
    pub(super) fn consume_pre_probe_interrupt_boundary(
        &self,
        run_id: &str,
        fanout_seq: u64,
        stale_boundary: bool,
        boundary_ingress_seq: Option<u64>,
    ) -> bool {
        let mut claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let Some(claim) = claims.get_mut(run_id) else {
            return false;
        };
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let state = records.get(&claim.probe_id).map(|record| record.state);
        let confirmed = records
            .get(&claim.probe_id)
            .is_some_and(|record| record.resumed == Some(ProbeResumeEvidence::Confirmed));
        drop(records);
        if state == Some(ProbeDeliveryState::Queued) {
            claim.interrupt_boundary_pending = false;
            return true;
        }
        if claim.interrupt_delivery {
            let started_before_write = claim.submitted_after_fanout_seq.is_none_or(|seq| fanout_seq <= seq);
            // A refused boundary predates the probe's turn unless the worker
            // demonstrably emitted it after accepting the probe's prompt.
            let emitted_after_probe_turn_started = matches!(
                (claim.turn_started_ingress_seq, boundary_ingress_seq),
                (Some(started), Some(boundary)) if boundary > started
            );
            if emitted_after_probe_turn_started
                || (!stale_boundary
                    && confirmed
                    && !claim.interrupt_boundary_pending
                    && (boundary_ingress_seq.is_none() || claim.turn_started_ingress_seq.is_none()))
            {
                return false;
            }
            let late_interrupted_boundary = stale_boundary;
            if started_before_write
                || claim.writing_after_interrupt
                || claim.interrupt_boundary_pending
                || late_interrupted_boundary
            {
                claim.interrupt_boundary_pending = false;
                return true;
            }
        }
        false
    }

    /// Move `probe_id` from `from` to `to`, and only from `from`. Returns the
    /// state now on record, which is `to` exactly when this call made the
    /// move.
    ///
    /// A pane write and the worker's reaction to it race by construction: the
    /// turn the write starts can begin, and even end, while the engine is
    /// still deciding what to record for the write. Whichever path observed
    /// more must win, so a state another path already advanced is left alone.
    pub(super) fn advance_probe_lifecycle(
        &self,
        probe_id: &str,
        from: ProbeDeliveryState,
        to: ProbeDeliveryState,
        detail: Option<String>,
    ) -> Option<ProbeDeliveryState> {
        {
            let mut guard = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            let record = guard.get_mut(probe_id)?;
            if record.state != from {
                return Some(record.state);
            }
            record.state = to;
            record.detail = detail;
        }
        self.after_probe_lifecycle_change(probe_id, to);
        Some(to)
    }

    /// Push probe text onto the queue for `run_id`, mint a fresh
    /// `probe_id`, and return it so the caller can correlate the
    /// queued probe with the eventual `FrontendEvent::ProbeReplied`
    /// push. Non-urgent probes append to the back (FIFO); urgent
    /// probes push to the front so they fire before any queued
    /// non-urgent probes.
    ///
    /// Queueing says nothing about *where* the probe is delivered — that
    /// is chosen from the worker's pane posture at each delivery
    /// opportunity (during this call for a writable pane, then at every
    /// `PostToolUse`, then at every `Stop`). One probe is delivered per
    /// reply cycle: see [`Self::has_in_flight_probe`].
    pub fn queue_probe(&self, run_id: String, text: String, urgent: bool) -> String {
        self.queue_probe_inner(
            run_id,
            text,
            urgent,
            false,
            QueueOptions {
                origin: ProbeOrigin::Requested,
                interrupt: false,
                requires_turn_boundary: false,
            },
        )
    }

    /// Queue one of the engine's own messages — see [`ProbeOrigin`]. It joins
    /// the back of the run's queue and never displaces a probe the worker is
    /// already answering.
    pub(super) fn queue_engine_probe(&self, run_id: String, text: String, origin: ProbeOrigin) -> String {
        debug_assert!(origin.is_engine_originated());
        // A parked worker can become busy before any dispatcher claims the
        // nudge. Preserve the existing busy-worker policy across that race.
        let interrupt = self.run_mid_turn_pane_input(&run_id) == boss_engine_driver::MidTurnPaneInput::Buffers;
        self.queue_probe_inner(
            run_id,
            text,
            false,
            false,
            QueueOptions {
                origin,
                interrupt,
                requires_turn_boundary: false,
            },
        )
    }

    /// Queue a `[task-update]` notice for `edit`, or fold `edit` into the
    /// notice already waiting in `run_id`'s queue.
    ///
    /// At most one notice waits per run. Several edits made before the worker
    /// reaches a delivery boundary reach it as one re-read prompt spanning
    /// the task as the worker last saw it to the task as it now stands,
    /// rather than as one prompt — and one turn — per edit. `edit_is_newer`
    /// says which side of the waiting notice `edit` belongs on: `true` for a
    /// fresh edit, `false` for an older notice coming back after a delivery
    /// attempt that wrote nothing.
    ///
    /// Returns `None` when `edit` changes nothing and no notice is waiting.
    ///
    /// The search and the insert share one `pending_probes` critical section,
    /// so two edits racing each other cannot both conclude that nothing is
    /// queued. Lock order is `pending_probes` → `probe_lifecycle`; the
    /// lifecycle lock is a leaf everywhere else.
    pub(super) fn queue_task_update_probe(
        &self,
        run_id: &str,
        edit: super::task_update_notice::TaskEdit,
        edit_is_newer: bool,
    ) -> Option<TaskUpdateQueued> {
        let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        self.queue_task_update_into(&mut pending, run_id, edit, edit_is_newer)
    }

    /// [`Self::queue_task_update_probe`] against an already-held `pending_probes`
    /// map. Lock order is `in_flight_probes` → `pending_probes` → `probe_lifecycle`.
    fn queue_task_update_into(
        &self,
        pending: &mut HashMap<String, VecDeque<PendingProbe>>,
        run_id: &str,
        edit: super::task_update_notice::TaskEdit,
        edit_is_newer: bool,
    ) -> Option<TaskUpdateQueued> {
        let waiting = pending.get_mut(run_id).and_then(|queue| {
            queue.iter_mut().find_map(|probe| match &probe.origin {
                ProbeOrigin::TaskUpdate(waiting_edit) => Some((waiting_edit.clone(), probe)),
                _ => None,
            })
        });
        if let Some((waiting_edit, probe)) = waiting {
            let merged = if edit_is_newer {
                waiting_edit.followed_by(&edit)
            } else {
                edit.followed_by(&waiting_edit)
            };
            let probe_id = probe.probe_id.clone();
            if let Some(text) = merged.notice_text() {
                probe.text = text;
                probe.origin = ProbeOrigin::TaskUpdate(merged);
                return Some(TaskUpdateQueued::Folded(probe_id));
            }
            if let Some(queue) = pending.get_mut(run_id) {
                queue.retain(|probe| probe.probe_id != probe_id);
                if queue.is_empty() {
                    pending.remove(run_id);
                }
            }
            self.set_probe_lifecycle_detail(
                &probe_id,
                ProbeDeliveryState::Dropped,
                Some(
                    "a later edit put the task back as the worker last saw it, so there was nothing left to tell it"
                        .to_owned(),
                ),
            );
            return Some(TaskUpdateQueued::Cancelled(probe_id));
        }
        let text = edit.notice_text()?;
        let now = tokio::time::Instant::now();
        let budget = super::probe_deadline::NON_INTERRUPTING_QUEUE_TIMEOUT;
        let deadline = now + budget;
        let max_deadline = now + super::probe_deadline::PROBE_MAX_DELIVERY_LIFETIME;
        let probe_id = self.allocate_probe_id();
        // The record must exist before the probe is visible to a dispatcher.
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .insert(
                probe_id.clone(),
                ProbeRecord::builder()
                    .run_id(run_id)
                    .urgent(false)
                    .state(ProbeDeliveryState::Queued)
                    .deadline(deadline)
                    .max_deadline(max_deadline)
                    .deadline_budget(budget)
                    .build(),
            );
        pending.entry(run_id.to_owned()).or_default().push_back(
            PendingProbe::builder()
                .probe_id(probe_id.clone())
                .text(text)
                .origin(ProbeOrigin::TaskUpdate(edit))
                .interrupt(false)
                .deadline(deadline)
                .build(),
        );
        self.watch_probe_deadline(run_id, &probe_id, deadline);
        Some(TaskUpdateQueued::Queued(probe_id))
    }

    /// Same as [`Self::queue_probe`], but additionally tags the minted probe
    /// for [`Self::mark_probe_for_worker_signal_resolution`] — atomically,
    /// under the same critical section that makes the probe visible to
    /// concurrent dispatchers.
    ///
    /// A caller that instead calls `queue_probe` followed by a separate
    /// `mark_probe_for_worker_signal_resolution` opens a window: the probe
    /// becomes dispatchable the moment `queue_probe` inserts it into
    /// `pending_probes`, and a concurrent `Stop`/`PostToolUse` fan-out on
    /// another task can claim and deliver it — running
    /// `set_probe_lifecycle_detail(Consumed)` — before the tag is inserted.
    /// `resolve_worker_signal_attentions_if_pending` finds nothing to
    /// resolve, and because the tag is inserted only afterwards, the
    /// worker-signal attention this probe was meant to ack never resolves.
    /// Use this method for any probe whose delivery is meant to ack an
    /// open `worker_signal` attention item.
    /// The delivery mode is recorded before a boundary dispatcher can claim it.
    pub fn queue_probe_resolving_worker_signal(
        &self,
        run_id: String,
        text: String,
        urgent: bool,
        interrupt: bool,
    ) -> String {
        self.queue_probe_inner(
            run_id,
            text,
            urgent,
            true,
            QueueOptions {
                origin: ProbeOrigin::Requested,
                interrupt,
                requires_turn_boundary: false,
            },
        )
    }

    pub(super) fn queue_probe_inner(
        &self,
        run_id: String,
        text: String,
        urgent: bool,
        resolves_worker_signal: bool,
        options: QueueOptions,
    ) -> String {
        let QueueOptions {
            origin,
            interrupt,
            requires_turn_boundary,
        } = options;
        let now = tokio::time::Instant::now();
        let budget = if interrupt {
            super::probe_deadline::PROBE_DELIVERY_TIMEOUT
        } else {
            super::probe_deadline::NON_INTERRUPTING_QUEUE_TIMEOUT
        };
        let deadline = now + budget;
        let max_deadline = now + super::probe_deadline::PROBE_MAX_DELIVERY_LIFETIME;
        let probe_id = self.allocate_probe_id();
        let probe = PendingProbe::builder()
            .probe_id(probe_id.clone())
            .text(text)
            .origin(origin.clone())
            .interrupt(interrupt)
            .deadline(deadline)
            .requires_turn_boundary(requires_turn_boundary)
            .build();
        // Urgency lives on the queue (position) and on the lifecycle record
        // below (`ProbeRecord::urgent`, what `bossctl probe-status` reports).
        // It is deliberately not carried on the pending entry: nothing after
        // insertion branches on it, because transport is chosen from the
        // worker's pane posture rather than from the caller's flag.
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .insert(
                probe_id.clone(),
                ProbeRecord::builder()
                    .run_id(run_id.clone())
                    .urgent(urgent)
                    .state(ProbeDeliveryState::Queued)
                    .origin(origin)
                    .deadline(deadline)
                    .max_deadline(max_deadline)
                    .deadline_budget(budget)
                    .build(),
            );
        // Tag for worker-signal resolution BEFORE the probe is inserted into
        // `pending_probes` below — i.e. before any concurrent dispatcher can
        // possibly see and deliver it. See the doc on
        // [`Self::queue_probe_resolving_worker_signal`] for why ordering
        // this after the insert would be a race.
        if resolves_worker_signal {
            self.mark_probe_for_worker_signal_resolution(&probe_id, &run_id);
        }
        let mut guard = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        let queue = guard.entry(run_id.clone()).or_default();
        if urgent {
            queue.push_front(probe);
        } else {
            queue.push_back(probe);
        }
        drop(guard);
        self.watch_probe_deadline(&run_id, &probe_id, deadline);
        if self.kiro_probe_delivery_enabled() && self.boundary_control_for_run(&run_id).is_some() {
            self.start_native_control_watch(&run_id);
        }
        probe_id
    }

    /// Record a probe that failed terminally before entering `pending_probes`,
    /// so `probe-status` and undelivered-probe attention carry a durable record
    /// without exposing the probe to a concurrent queue dispatcher.
    pub(super) async fn record_failed_probe_before_queue(
        &self,
        run_id: &str,
        state: ProbeDeliveryState,
        detail: String,
    ) -> String {
        debug_assert!(!state.is_in_progress() && !state.is_delivered());
        let now = tokio::time::Instant::now();
        let probe_id = self.allocate_probe_id();
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .insert(
                probe_id.clone(),
                ProbeRecord::builder()
                    .run_id(run_id)
                    .urgent(false)
                    .state(state)
                    .detail(detail.clone())
                    .deadline(now)
                    .max_deadline(now)
                    .deadline_budget(Duration::ZERO)
                    .build(),
            );
        self.surface_undelivered_probe(run_id, &probe_id, state, &detail).await;
        probe_id
    }

    /// Push a pre-minted `PendingProbe` back onto the front of the queue for
    /// `run_id`. Used when a pane write fails after the probe was already
    /// claimed — a later delivery opportunity retries, and the caller's
    /// `probe_id` stays stable across the retry. Delivery sites should call
    /// [`Self::release_probe_reservation`], which frees the in-flight slot
    /// and runs this merge in the same critical section.
    ///
    /// Refuses to re-queue against a run with no live slot mapping: nothing
    /// drains a run's queue after the run itself is gone (only
    /// [`Self::drain_pending_probes`] does, and its callers are teardown
    /// paths that already ran), so pushing a probe back on would leave it
    /// reading `queued` forever. In that case the probe is settled as
    /// [`ProbeDeliveryState::Abandoned`].
    ///
    /// Returns [`ProbeRequeueOutcome::Withdrawn`] when a returning
    /// `[task-update]` notice and a notice queued meanwhile cancel out:
    /// both records are [`ProbeDeliveryState::Dropped`] and the queue is
    /// left without them.
    #[cfg(test)]
    pub(super) fn requeue_probe_front(&self, run_id: String, probe: PendingProbe) -> ProbeRequeueOutcome {
        if !self.run_can_take_queued_probes(&run_id) {
            tracing::warn!(
                run_id,
                probe_id = %probe.probe_id,
                "pane write failed and the run's slot mapping is already gone; \
                 abandoning instead of re-queuing against a dead run",
            );
            self.set_probe_lifecycle_detail(
                &probe.probe_id,
                ProbeDeliveryState::Abandoned,
                Some("the pane write failed and the run was released before it could be retried".to_owned()),
            );
            return ProbeRequeueOutcome::Abandoned;
        }
        let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        self.finish_requeue(&mut pending, run_id, probe)
    }

    fn finish_requeue(
        &self,
        pending: &mut HashMap<String, VecDeque<PendingProbe>>,
        run_id: String,
        probe: PendingProbe,
    ) -> ProbeRequeueOutcome {
        if self.probe_lifecycle_state(&probe.probe_id) == Some(ProbeDeliveryState::Undeliverable) {
            return ProbeRequeueOutcome::Abandoned;
        }
        let returning_id = probe.probe_id.clone();
        let mut probe = probe;
        let mut superseded = None;
        if let ProbeOrigin::TaskUpdate(returning) = probe.origin.clone()
            && let Some(queue) = pending.get_mut(&run_id)
            && let Some(index) = queue
                .iter()
                .position(|queued| matches!(queued.origin, ProbeOrigin::TaskUpdate(_)))
            && let Some(waiting) = queue.remove(index)
            && let ProbeOrigin::TaskUpdate(waiting_edit) = &waiting.origin
        {
            // The returning notice is the older one: the edit that queued
            // `waiting` happened while it was out for delivery.
            let merged = returning.followed_by(waiting_edit);
            superseded = Some(waiting.probe_id);
            match merged.notice_text() {
                Some(text) => {
                    probe.text = text;
                    probe.origin = ProbeOrigin::TaskUpdate(merged);
                }
                None => {
                    if queue.is_empty() {
                        pending.remove(&run_id);
                    }
                    for id in [returning_id.as_str(), superseded.as_deref().unwrap_or_default()] {
                        if id.is_empty() {
                            continue;
                        }
                        self.set_probe_lifecycle_detail(
                            id,
                            ProbeDeliveryState::Dropped,
                            Some(
                                "a later edit put the task back as the worker last saw it, so there was nothing left to tell it"
                                    .to_owned(),
                            ),
                        );
                    }
                    return ProbeRequeueOutcome::Withdrawn;
                }
            }
        }
        pending.entry(run_id).or_default().push_front(probe);
        if let Some(id) = superseded {
            self.set_probe_lifecycle_detail(
                &id,
                ProbeDeliveryState::Dropped,
                Some("folded into the earlier task-update notice that came back to the queue".to_owned()),
            );
        }
        ProbeRequeueOutcome::Requeued
    }

    fn allocate_probe_id(&self) -> String {
        format!(
            "probe-{}",
            self.background.next_probe_id.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Pop the next pending probe for `run_id`, if any, without claiming the
    /// run's in-flight slot.
    ///
    /// Test-only: every production delivery site goes through
    /// [`Self::try_reserve_probe_for_delivery`], which pops *and* claims
    /// atomically. A bare pop would reintroduce the window this rule exists to
    /// close, so it stays out of the shipped build rather than sitting there
    /// as the obvious-looking wrong choice.
    #[cfg(test)]
    pub(super) fn pop_pending_probe(&self, run_id: &str) -> Option<PendingProbe> {
        let mut guard = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        let queue = guard.get_mut(run_id)?;
        let probe = queue.pop_front();
        if queue.is_empty() {
            guard.remove(run_id);
        }
        probe
    }

    /// The next queued probe must keep its interrupt contract on every path.
    pub(super) fn next_probe_interrupts(&self, run_id: &str) -> bool {
        self.pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .and_then(|queue| queue.front())
            .is_some_and(|probe| probe.interrupt)
    }

    /// True when a probe has been written into `run_id`'s pane (or claimed
    /// the run's delivery slot and is about to be) and its `ProbeReplied` is
    /// still outstanding.
    ///
    /// Cheap pre-check only — [`Self::try_reserve_probe_for_delivery`] is the
    /// one that decides, atomically. Every turn boundary clears the slot
    /// unconditionally (`take_in_flight_probe` in
    /// `dispatch_probe_reply_on_stop`), so a probe held back by this is
    /// deferred by at most one reply cycle rather than stalled.
    ///
    /// "Unconditionally" is what keeps that true for a driver that folds a
    /// mid-turn prompt into the running turn instead of starting a new one
    /// for it (Codex, measured). Such a prompt produces no boundary of its
    /// own, so a slot released only on "the probe's own turn boundary" would
    /// never be released and every later probe for the run would queue behind
    /// it forever. Releasing on the next boundary of any kind — which the
    /// running turn still reaches — is what makes the folded case a shorter
    /// wait rather than an infinite one.
    pub(super) fn has_in_flight_probe(&self, run_id: &str) -> bool {
        self.pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .contains_key(run_id)
    }

    /// Start (or refresh) the active delivery budget once `probe` claims the
    /// delivery slot, bounded by its overall acceptance lifetime. Returns a
    /// tighter deadline to watch when the active budget expires earlier than
    /// the watcher scheduled at acceptance (e.g. a non-interrupting probe with
    /// a longer queue wait budget that is now actively being delivered).
    fn refresh_reserved_probe_deadline(&self, probe: &mut PendingProbe) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        let mut records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let record = records.get_mut(&probe.probe_id)?;
        let previous_deadline = record.deadline.unwrap_or(probe.deadline);
        let max_deadline = record
            .max_deadline
            .unwrap_or(now + super::probe_deadline::PROBE_MAX_DELIVERY_LIFETIME);
        let refreshed = (now + super::probe_deadline::PROBE_DELIVERY_TIMEOUT).min(max_deadline);
        record.deadline = Some(refreshed);
        record.deadline_budget = Some(super::probe_deadline::PROBE_DELIVERY_TIMEOUT);
        probe.deadline = refreshed;
        (refreshed < previous_deadline).then_some(refreshed)
    }

    pub(super) fn next_probe_requires_turn_boundary(&self, run_id: &str) -> bool {
        self.pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .and_then(|queue| queue.front())
            .is_some_and(|probe| probe.requires_turn_boundary)
    }

    pub(super) fn has_pending_turn_boundary_probe(&self, run_id: &str) -> bool {
        self.pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .is_some_and(|queue| queue.iter().any(|probe| probe.requires_turn_boundary))
    }

    pub(super) fn has_non_boundary_pending_probe(&self, run_id: &str) -> bool {
        self.pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .is_some_and(|queue| queue.iter().any(|probe| !probe.requires_turn_boundary))
    }

    fn turn_boundary_probe_is_deliverable(&self, run_id: &str) -> bool {
        self.wait_registry
            .active(run_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_none()
            && self
                .live_worker_states
                .declaration_activity_for_run(run_id)
                .is_some_and(|activity| activity.at_turn_boundary)
    }

    fn declaration_reply_can_yield(&self, held: &InFlightProbe) -> bool {
        !held.reply_reading
            && self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned")
                .get(&held.probe_id)
                .is_some_and(|record| {
                    // A parked-pane write stays `Injected` after its submission is
                    // confirmed, and then only awaits the reply like `Consumed`.
                    let submitted_write =
                        record.state == ProbeDeliveryState::Injected && record.submitted == Some(true);
                    (held.requires_turn_boundary
                        || (record.origin == ProbeOrigin::Declaration
                            && (record.resumed == Some(ProbeResumeEvidence::Confirmed)
                                || record.submitted == Some(true))))
                        && (awaits_reply_after_submission(record.state) || submitted_write)
                        && record.submitted != Some(false)
                })
    }

    fn has_blocking_probe_for_declaration(&self, run_id: &str) -> bool {
        self.pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get(run_id)
            .is_some_and(|held| !self.declaration_reply_can_yield(held))
    }

    pub(super) fn probe_delivery_slot_blocked(&self, run_id: &str) -> bool {
        let boundary_ok = self.turn_boundary_probe_is_deliverable(run_id);
        let waiting = self
            .wait_registry
            .active(run_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_some();
        let next_is_boundary = self
            .pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .and_then(|queue| {
                queue
                    .iter()
                    .find(|probe| {
                        (!probe.requires_turn_boundary || boundary_ok)
                            && !(waiting && probe.origin == ProbeOrigin::Declaration)
                    })
                    .map(|probe| probe.requires_turn_boundary || probe.origin == ProbeOrigin::Declaration)
            });
        match next_is_boundary {
            Some(true) => self.has_blocking_probe_for_declaration(run_id),
            Some(false) | None => self.has_in_flight_probe(run_id),
        }
    }

    /// Claim the next queued probe for `run_id` **and** the run's single
    /// in-flight slot in one atomic step, or return `None` if either is
    /// unavailable.
    ///
    /// This is what makes "one probe in flight per run" a rule rather than a
    /// hope. There are three concurrent delivery sites — the `ProbeRun` call
    /// itself, every `PostToolUse`, and every `Stop` — and the pane write
    /// between claiming a probe and recording it takes a round trip plus a
    /// verification window. Checking `in_flight_probes` separately from
    /// popping would let two of those sites both observe an empty slot and
    /// both deliver, and since the slot holds one entry the first probe's
    /// pending `ProbeReplied` would be silently discarded.
    ///
    /// The caller snapshots `transcript_path`/`offset_bytes` *before* calling
    /// so the in-flight entry is complete from the moment it exists: any
    /// boundary that lands mid-write still finds a well-formed entry to
    /// extract a reply against, never a half-populated placeholder.
    ///
    /// Release the claim with [`Self::release_probe_reservation`] if the
    /// write cannot be completed.
    ///
    /// Lock order is `in_flight_probes` → `pending_probes` →
    /// `probe_lifecycle`, including the deadline refresh while reserving.
    pub(super) fn try_reserve_probe_for_delivery(
        &self,
        run_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<PendingProbe> {
        let mut in_flight = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        let queue = pending.get_mut(run_id)?;
        let boundary_ok = self.turn_boundary_probe_is_deliverable(run_id);
        let waiting = self
            .wait_registry
            .active(run_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_some();
        let position = queue.iter().position(|probe| {
            (!probe.requires_turn_boundary || boundary_ok) && !(waiting && probe.origin == ProbeOrigin::Declaration)
        })?;
        let claiming_boundary =
            queue.get(position)?.requires_turn_boundary || queue.get(position)?.origin == ProbeOrigin::Declaration;
        if let Some(held) = in_flight.get(run_id)
            && (!claiming_boundary || !self.declaration_reply_can_yield(held))
        {
            return None;
        }
        let mut probe = queue.remove(position)?;
        if queue.is_empty() {
            pending.remove(run_id);
        }
        let tighter_deadline = self.refresh_reserved_probe_deadline(&mut probe);
        let mut previous_reply = in_flight.remove(run_id).map(Box::new);
        if let Some(previous) = previous_reply.as_deref_mut() {
            previous.end_offset = Some(offset_bytes);
        }
        in_flight.insert(
            run_id.to_owned(),
            InFlightProbe::builder()
                .requires_turn_boundary(probe.requires_turn_boundary)
                .maybe_previous_reply(previous_reply)
                .probe_id(&probe.probe_id)
                .maybe_transcript_path(transcript_path)
                .offset_bytes(offset_bytes)
                .build(),
        );
        drop(pending);
        drop(in_flight);
        if let Some(deadline) = tighter_deadline {
            self.watch_probe_deadline(run_id, &probe.probe_id, deadline);
        }
        Some(probe)
    }

    /// Like [`Self::try_reserve_probe_for_delivery`], but claims **only**
    /// `probe_id` — wherever it sits in `run_id`'s queue — rather than
    /// whatever happens to be at the front.
    ///
    /// The interrupting delivery path is handed a specific `probe_id` by its
    /// caller and must claim *that* probe. Popping the front unconditionally
    /// (as [`Self::try_reserve_probe_for_delivery`] does) is correct for
    /// every boundary dispatcher, which has no particular probe in mind and
    /// simply wants the next one — but it is wrong here: if a
    /// `--no-interrupt` probe was queued earlier and is still waiting behind
    /// nothing being delivered, an interrupting probe issued afterwards would
    /// pop and deliver *that* older probe's text while answering with the
    /// caller's own (different) probe id, reporting a delivery that never
    /// happened for the probe the caller actually asked about. An interrupt
    /// is a targeted, immediate action on one probe, not a "next in line"
    /// dispatch, so this searches the whole queue rather than only the front
    /// — the probes behind it keep their relative order.
    ///
    /// A slot held by an already-*submitted* probe (one that only awaits its
    /// reply at the next boundary) does not block this claim: the interrupt
    /// owns the delivery slot while the earlier reply snapshot is retained. A slot
    /// held by a probe still `Queued`/`Injected` does block it, keeping an active
    /// write from being delivered twice. An interrupting request may also take
    /// over a `Buffered` holder; that notice still requires receipt evidence.
    ///
    /// That displacement is reserved for a delivery somebody asked for. An
    /// engine-originated probe ([`ProbeOrigin::is_engine_originated`]) is
    /// refused whenever the slot is held at all, exactly as
    /// [`Self::try_reserve_probe_for_delivery`] refuses: the turn in progress
    /// is the worker answering another probe, and the engine does not cut its
    /// own message's reply short to deliver another of its own. The probe
    /// stays `Queued` and the boundary that ends that reply turn delivers it.
    ///
    /// Returns `None` — routing the caller to
    /// [`super::probe_interrupt::raced_to_another_dispatcher`] — both when
    /// the run's slot is already claimed and when `probe_id` is not present
    /// in the queue at all (already claimed by another dispatcher, or
    /// already settled).
    pub(super) fn try_reserve_specific_probe_for_delivery(
        &self,
        run_id: &str,
        probe_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) -> Option<PendingProbe> {
        let mut in_flight = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        if let Some(held) = in_flight.get(run_id) {
            let (yields_to_the_holder, incoming_interrupts) = self
                .pane
                .pending_probes
                .lock()
                .expect("pending_probes mutex poisoned")
                .get(run_id)
                .and_then(|queue| queue.iter().find(|probe| probe.probe_id == probe_id))
                .map_or((false, false), |probe| {
                    (probe.origin.is_engine_originated(), probe.interrupt)
                });
            if yields_to_the_holder {
                return None;
            }
            let records = self
                .pane
                .probe_lifecycle
                .lock()
                .expect("probe_lifecycle mutex poisoned");
            let record = records.get(&held.probe_id)?;
            // A requested interrupting probe may proceed past a non-interrupting
            // `Buffered` holder so buffered notices cannot starve an urgent
            // interrupt; active writes (`writing_after_interrupt`) and unconfirmed
            // parked writes (`Injected` / `awaiting_turn_start` non-buffered)
            // still keep the slot until they settle or expire.
            let can_displace_buffered =
                incoming_interrupts && record.state == ProbeDeliveryState::Buffered && !held.writing_after_interrupt;
            if !can_displace_buffered
                && (held.awaiting_turn_start
                    || held.writing_after_interrupt
                    || !awaits_reply_after_submission(record.state)
                    || record.submitted == Some(false))
            {
                return None;
            }
        }
        let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        let queue = pending.get_mut(run_id)?;
        let position = queue.iter().position(|probe| probe.probe_id == probe_id)?;
        // Completion questions never enter the interrupting delivery path,
        // even if another caller attempts to claim their specific id.
        if queue.get(position)?.requires_turn_boundary || queue.get(position)?.origin == ProbeOrigin::Declaration {
            return None;
        }
        // Engine messages go out in queue order: one may not overtake an
        // earlier one. A delivery somebody explicitly asked for keeps its
        // priority; the refused probe is delivered at the next boundary.
        if queue[position].origin.is_engine_originated()
            && queue
                .iter()
                .take(position)
                .any(|earlier| earlier.origin.is_engine_originated())
        {
            return None;
        }
        let mut probe = queue.remove(position)?;
        if queue.is_empty() {
            pending.remove(run_id);
        }
        let tighter_deadline = self.refresh_reserved_probe_deadline(&mut probe);
        let previous_reply = in_flight.remove(run_id).map(Box::new);
        in_flight.insert(
            run_id.to_owned(),
            InFlightProbe::builder()
                .maybe_previous_reply(previous_reply)
                .probe_id(&probe.probe_id)
                .maybe_transcript_path(transcript_path)
                .offset_bytes(offset_bytes)
                .build(),
        );
        drop(pending);
        drop(in_flight);
        if let Some(deadline) = tighter_deadline {
            self.watch_probe_deadline(run_id, &probe.probe_id, deadline);
        }
        Some(probe)
    }

    /// Re-point the in-flight entry for `run_id` at a fresh transcript
    /// snapshot, without disturbing the claim itself.
    ///
    /// The interrupting delivery path claims the probe *before* it cuts the
    /// worker's turn short (so no other dispatcher can deliver the same text
    /// on the boundary that interrupt produces), which means the snapshot
    /// taken at claim time pre-dates the cancelled turn's own trailing
    /// output. Left alone, `dispatch_probe_reply_on_stop` would read that
    /// output back as the worker's "reply" to a probe it had not been shown
    /// yet. Re-snapshotting immediately before the write closes that window
    /// while keeping the claim — releasing and re-claiming would reopen the
    /// race the early claim exists to prevent.
    ///
    /// A no-op when the run holds no in-flight entry.
    pub(super) fn update_in_flight_probe_snapshot(
        &self,
        run_id: &str,
        probe_id: &str,
        transcript_path: Option<String>,
        offset_bytes: u64,
    ) {
        if let Some(entry) = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get_mut(run_id)
            .filter(|entry| entry.probe_id == probe_id)
        {
            entry.transcript_path = transcript_path;
            entry.offset_bytes = offset_bytes;
            // The displaced reply's window runs up to the replacement's write.
            if let Some(previous) = entry.previous_reply.as_deref_mut() {
                previous.end_offset.get_or_insert(offset_bytes);
            }
        }
    }

    /// The probe id currently claimed for `run_id`, without taking the claim.
    ///
    /// Lets the reply path decide whether a boundary is *its* boundary before
    /// it consumes the reservation — see the call site in
    /// `dispatch_probe_reply_on_stop`.
    pub(super) fn in_flight_probe_id(&self, run_id: &str) -> Option<String> {
        self.pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .get(run_id)
            .map(|entry| entry.probe_id.clone())
    }

    /// Give back a claim taken by [`Self::try_reserve_probe_for_delivery`]
    /// when the pane write did not happen: the probe returns to the front of
    /// the queue with its id intact (callers waiting on the matching
    /// `ProbeReplied` must not see their id reissued) and the run's in-flight
    /// slot is freed for the next attempt — unless the run's slot mapping is
    /// already gone, in which case the probe is settled `Abandoned` instead.
    ///
    /// Claim release and the pending-queue merge are one operation under the
    /// `in_flight_probes` → `pending_probes` lock order. A concurrent
    /// dispatcher cannot claim a notice queued meanwhile in the window
    /// between those two steps: it blocks on `in_flight_probes` until the
    /// returning notice has been merged (older edit first, later probe id
    /// settled `Dropped`) or both have cancelled out (`Withdrawn`).
    pub(super) fn release_probe_reservation(&self, run_id: &str, probe: PendingProbe) -> ReleasedReservation {
        let mut in_flight = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        // Hold `pending_probes` before dropping the claim so a dispatcher
        // blocked on `in_flight_probes` cannot observe an empty slot with
        // the waiting notice still unmerged.
        let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let deferred_completion = take_matching_in_flight_claim(&mut in_flight, &records, run_id, &probe.probe_id)
            .is_some_and(|claim| claim.deferred_completion);
        drop(records);
        let outcome = if !self.run_can_take_queued_probes(run_id) {
            tracing::warn!(
                run_id,
                probe_id = %probe.probe_id,
                "pane write failed and the run's slot mapping is already gone; \
                 abandoning instead of re-queuing against a dead run",
            );
            self.set_probe_lifecycle_detail(
                &probe.probe_id,
                ProbeDeliveryState::Abandoned,
                Some("the pane write failed and the run was released before it could be retried".to_owned()),
            );
            ProbeRequeueOutcome::Abandoned
        } else {
            self.finish_requeue(&mut pending, run_id.to_owned(), probe)
        };
        ReleasedReservation {
            outcome,
            deferred_completion,
        }
    }

    /// Drop the in-flight claim and put `edit` back on the queue in the same
    /// critical section, so a notice queued while the interrupt was in flight
    /// is merged rather than claimed by a dispatcher that saw the empty slot.
    ///
    /// The failed probe keeps its own lifecycle record; the worker is still
    /// told about the edit under the waiting probe id, or a fresh one.
    pub(super) fn release_claim_and_requeue_task_update(
        &self,
        run_id: &str,
        failed_probe_id: &str,
        edit: super::task_update_notice::TaskEdit,
    ) -> bool {
        let mut in_flight = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let deferred_completion = take_matching_in_flight_claim(&mut in_flight, &records, run_id, failed_probe_id)
            .is_some_and(|claim| claim.deferred_completion);
        drop(records);
        if !self.run_can_take_queued_probes(run_id) {
            return deferred_completion;
        }
        let requeued = self.queue_task_update_into(&mut pending, run_id, edit, false);
        tracing::info!(
            run_id,
            failed_probe_id,
            ?requeued,
            "task-update: the worker's turn could not be interrupted; notice re-queued for its next \
             boundary",
        );
        deferred_completion
    }

    /// True when at least one probe is queued (not yet written into the
    /// pane) for `run_id`. Lets a dispatcher no-op on the overwhelming
    /// majority of boundaries without touching the registry, the driver
    /// table, or the DB. Use [`Self::pending_probe_count`] instead when the
    /// exit being taken wants to report *how many* probes it left queued.
    pub(super) fn has_pending_probe(&self, run_id: &str) -> bool {
        self.pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .is_some_and(|queue| !queue.is_empty())
    }

    /// How many probes are queued (not yet dispatched) for `run_id`.
    ///
    /// Lets a dispatch path distinguish "nothing to do" from "something to do
    /// that I cannot do" *before* it decides whether an exit is routine or
    /// anomalous, without claiming anything — the claim must stay behind the
    /// fail-closed posture guard.
    pub(super) fn pending_probe_count(&self, run_id: &str) -> usize {
        self.pane
            .pending_probes
            .lock()
            .expect("pending_probes mutex poisoned")
            .get(run_id)
            .map(VecDeque::len)
            .unwrap_or(0)
    }

    /// Remove every not-yet-delivered probe queued for `run_id` and settle
    /// each one at the terminal `state`, with `detail` recorded as the
    /// operator-facing explanation. Returns the drained probe ids.
    ///
    /// **This is the only sanctioned way to remove a queued probe without
    /// delivering it.** Removing from `pending_probes` without a matching
    /// `probe_lifecycle` transition leaves the record reading `Queued` — a
    /// live promise with nothing behind it — and nothing revisits it, so
    /// `bossctl probe-status` would report the probe as still on its way
    /// indefinitely. Draining through here keeps the two tables in step and
    /// logs one line per probe, so the drop is both visible in the trace and
    /// answerable over the wire.
    ///
    /// Leaves any already-injected in-flight probe untouched: those are past
    /// the queue and their outcome is settled by the reply path.
    pub(super) fn drain_pending_probes(&self, run_id: &str, state: ProbeDeliveryState, detail: &str) -> Vec<String> {
        self.drain_pending_probes_matching(run_id, state, detail, |_| true)
    }

    pub(super) fn drain_pending_probes_matching(
        &self,
        run_id: &str,
        state: ProbeDeliveryState,
        detail: &str,
        matches: impl Fn(&PendingProbe) -> bool,
    ) -> Vec<String> {
        debug_assert!(
            state.is_undeliverable(),
            "draining a queued probe means it will never be delivered; \
             {} is not an undeliverable state",
            state.as_str(),
        );
        let drained = {
            let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
            let queued = pending.remove(run_id).unwrap_or_default();
            let (drained, retained): (VecDeque<_>, VecDeque<_>) = queued.into_iter().partition(matches);
            if !retained.is_empty() {
                pending.insert(run_id.to_owned(), retained);
            }
            drained
        };
        let mut ids = Vec::with_capacity(drained.len());
        for probe in drained {
            tracing::warn!(
                run_id,
                probe_id = %probe.probe_id,
                state = state.as_str(),
                detail,
                "queued probe drained undelivered; recording terminal delivery state",
            );
            self.set_probe_lifecycle_detail(&probe.probe_id, state, Some(detail.to_owned()));
            ids.push(probe.probe_id);
        }
        ids
    }

    /// Remove the one probe `probe_id` from `run_id`'s queue, if it is still
    /// there, and settle it `Dropped` with `reason`. Returns whether it was
    /// removed. A probe that has been claimed for delivery is no longer in
    /// the queue and is left to the path that claimed it.
    pub(super) fn drop_pending_probe(&self, run_id: &str, probe_id: &str, reason: &str) -> bool {
        {
            let mut pending = self.pane.pending_probes.lock().expect("pending_probes mutex poisoned");
            let Some(queue) = pending.get_mut(run_id) else {
                return false;
            };
            let Some(position) = queue.iter().position(|probe| probe.probe_id == probe_id) else {
                return false;
            };
            queue.remove(position);
            if queue.is_empty() {
                pending.remove(run_id);
            }
        }
        tracing::warn!(
            run_id,
            probe_id,
            reason,
            "queued probe withdrawn undelivered; recording it dropped",
        );
        self.set_probe_lifecycle_detail(probe_id, ProbeDeliveryState::Dropped, Some(reason.to_owned()));
        true
    }

    /// Drop every not-yet-delivered probe queued for `run_id`. Used by
    /// the completion handler to discard a stale nudge (e.g. one
    /// requeued for retry after a failed pane write) once a Stop
    /// reveals a blocker/escalation attention from a proposal. Legacy effort markers only get
    /// corrective guidance and never create this attention hold —
    /// otherwise `dispatch_probe_on_stop` would pop and deliver it
    /// regardless of that Stop's own (suppressed) completion outcome.
    ///
    /// `reason` is required and lands in the probe's status record: a
    /// deliberate discard is a legitimate outcome, but only if the caller who
    /// was told "queued" can find out that it happened and why.
    fn clear_pending_probes(&self, run_id: &str, reason: &str) {
        self.drain_pending_probes(run_id, ProbeDeliveryState::Dropped, reason);
    }

    /// Settle queued and in-flight probes for a run whose pane is being released, and forget its spoke turn state.
    pub(super) async fn settle_probes_for_released_run(&self, run_id: &str) {
        self.spoke_turns.forget(run_id);
        if let Err(error) = self.work_db.forget_spoke_turn_state(run_id) {
            tracing::warn!(run_id, error = %error, "cannot forget persisted spoke turn state");
        }
        let abandoned = self.abandon_pending_probes_for_terminated_run(run_id, "worker pane released");
        self.surface_undelivered_probes(
            run_id,
            &abandoned,
            ProbeDeliveryState::Abandoned,
            "the worker's pane was released before the probe's delivery boundary arrived",
        )
        .await;
        for orphaned in self.orphan_in_flight_probe_for_terminated_run(run_id, "worker pane released") {
            self.surface_undelivered_probe(
                run_id,
                &orphaned,
                ProbeDeliveryState::Orphaned,
                "the worker's pane was released before it answered the probe",
            )
            .await;
        }
    }

    /// Settle every probe still queued for `run_id` as [`ProbeDeliveryState::Abandoned`],
    /// because the run is going away: its pane is being released, so no
    /// delivery boundary will ever arrive.
    ///
    /// Called from [`ServerState::release_worker_pane`], which is the single
    /// choke point every teardown path funnels through (completion, `bossctl
    /// agents stop`, the stale/terminal/dead-pid sweeps, engine shutdown).
    /// Without this a probe accepted with a `next_turn_boundary` commitment
    /// outlives the run it was addressed to and reports `queued` forever.
    ///
    /// Returns the drained probe ids so a caller that just minted a probe
    /// (`handle_probe_run`'s post-insert re-check) can tell whether its own
    /// probe was among the ones abandoned, without hand-copying this
    /// function's drain-and-log body.
    pub(super) fn abandon_pending_probes_for_terminated_run(&self, run_id: &str, cause: &str) -> Vec<String> {
        let ids = self.drain_pending_probes(
            run_id,
            ProbeDeliveryState::Abandoned,
            &format!("{cause}; the worker was gone before the probe's delivery boundary arrived"),
        );
        if !ids.is_empty() {
            tracing::warn!(
                run_id,
                probe_ids = %ids.join(","),
                cause,
                "run terminated with probes still queued; the accepted delivery commitment could \
                 not be honoured — recorded as abandoned rather than left queued",
            );
        }
        ids
    }

    /// Settle a probe that was written into `run_id`'s pane but never
    /// answered, because the run is going away.
    ///
    /// [`Self::abandon_pending_probes_for_terminated_run`] covers probes
    /// still in the *queue*; this covers the one past it. An in-flight probe
    /// is normally settled by the reply path at the worker's next turn
    /// boundary — but a run torn down before that boundary produces no reply,
    /// ever, and the record would sit at `Consumed`/`Buffered` for the life
    /// of the engine process. Reporting "the worker got it" for text nobody
    /// acted on is the same class of lie as reporting `queued` for a probe
    /// nothing will deliver, so it is recorded as
    /// [`ProbeDeliveryState::Orphaned`]: the bytes did reach the pane, and a
    /// reply that somehow still arrives corrects the record.
    ///
    /// Deliberately does **not** rewrite a probe already at a state the reply
    /// path settled — only the delivered-but-unanswered states are re-stated.
    /// The in-flight *slot* is freed either way: the run is going away, so a
    /// slot held against it can only pin a probe that no longer has anywhere
    /// to go. Walks the whole retained reply chain and returns every probe id
    /// that was actually re-stated, so the caller surfaces exactly the ones it changed.
    pub(super) fn orphan_in_flight_probe_for_terminated_run(&self, run_id: &str, cause: &str) -> Vec<String> {
        let mut chain = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned")
            .remove(run_id)
            .map(Box::new);
        let mut restated = Vec::new();
        while let Some(mut in_flight) = chain {
            chain = in_flight.previous_reply.take();
            let probe_id = in_flight.probe_id;
            match self
                .probe_record(&probe_id)
                .map(|record| (record.state, record.submitted))
            {
                Some((
                    ProbeDeliveryState::Consumed | ProbeDeliveryState::Buffered | ProbeDeliveryState::Unconfirmed,
                    _,
                )) => {}
                // Written into a parked pane and still waiting for the turn
                // it should have started: the write itself is finished, so
                // there is no other task left to record its outcome.
                Some((ProbeDeliveryState::Injected, Some(true))) => {}
                // `Replied` already has the worker's answer; `Injected` means the
                // write is still in flight on another task and that task records
                // its own outcome — via `record_pane_write_outcome`, which
                // rechecks the run's slot mapping before it claims
                // `Consumed`/`Buffered` and downgrades to `Orphaned` when this
                // very teardown has already cleared it; anything else is already
                // settled.
                _ => continue,
            }
            tracing::warn!(
                run_id,
                probe_id = %probe_id,
                cause,
                "run terminated with a delivered probe still unanswered; recording orphaned rather \
                 than leaving it reading as consumed",
            );
            self.set_probe_lifecycle_detail(
                &probe_id,
                ProbeDeliveryState::Orphaned,
                Some(format!(
                    "{cause}; the text reached the pane but the run ended before the worker produced \
                     the turn boundary its reply would have arrived on"
                )),
            );
            restated.push(probe_id);
        }
        restated
    }

    /// Tell somebody that `probe_id` will not be delivered.
    ///
    /// `bossctl probe-status` already reports the terminal state correctly.
    /// What was missing is any reason for the issuer to look: a coordinator
    /// that was told "accepted" and never told otherwise assumes the text
    /// landed. So an abandonment is pushed on two surfaces that reach an
    /// observer without being asked:
    ///
    /// * [`FrontendEvent::ProbeDeliveryEscalated`] on the run's probe topic —
    ///   the same channel an unconfirmed mid-turn write already escalates on,
    ///   for anything subscribed while the run is live; and
    /// * a [`PROBE_UNDELIVERED_ATTENTION_KIND`] attention item against the
    ///   execution — which outlives the run, so the record is still there
    ///   after the worker and its topic subscribers are gone.
    ///
    /// Best-effort on both: a probe that could not be delivered must not also
    /// fail the teardown it was noticed during.
    pub(super) async fn surface_undelivered_probe(
        &self,
        run_id: &str,
        probe_id: &str,
        state: ProbeDeliveryState,
        cause: &str,
    ) {
        debug_assert!(
            state.is_undeliverable(),
            "surfacing is for probes the engine gave up on; {} is not one",
            state.as_str(),
        );
        self.topic_broker
            .publish(
                &probe_topic(run_id),
                FrontendEventEnvelope::push(FrontendEvent::ProbeDeliveryEscalated {
                    run_id: run_id.to_owned(),
                    probe_id: probe_id.to_owned(),
                    reason: format!(
                        "probe settled {} without confirmed model receipt: {cause}",
                        state.as_str()
                    ),
                }),
            )
            .await;
        self.file_undelivered_probe_attention(run_id, probe_id, state, cause)
            .await;
    }

    /// Convenience for the teardown paths, which settle a whole batch at
    /// once and hold the ids as a `Vec`.
    pub(super) async fn surface_undelivered_probes(
        &self,
        run_id: &str,
        probe_ids: &[String],
        state: ProbeDeliveryState,
        cause: &str,
    ) {
        for probe_id in probe_ids {
            self.surface_undelivered_probe(run_id, probe_id, state, cause).await;
        }
    }

    /// File the durable half of [`Self::surface_undelivered_probe`].
    ///
    /// Split out because every step here can legitimately fail on a run the
    /// engine is already tearing down (the execution row may be gone, the
    /// work item may have been deleted), and none of those failures may
    /// escape: the caller is mid-teardown and has nothing useful to do with
    /// an error.
    async fn file_undelivered_probe_attention(
        &self,
        run_id: &str,
        probe_id: &str,
        state: ProbeDeliveryState,
        cause: &str,
    ) {
        let text = self
            .probe_record(probe_id)
            .map(|record| record.urgent)
            .map(|urgent| if urgent { "urgent probe" } else { "probe" })
            .unwrap_or("probe");
        let verdict = if state == ProbeDeliveryState::Undeliverable {
            "delivery could not be confirmed before the deadline"
        } else {
            "never delivered to the worker"
        };
        let body = format!(
            "A {text} accepted for this run: {verdict}.\n\n\
             - probe: `{probe_id}`\n\
             - execution: `{run_id}`\n\
             - final delivery state: `{}`\n\n\
             Why: {cause}.\n\n\
             Acceptance and delivery are different states. The engine accepted this probe \
             because the run had a live pane at the time, then the delivery boundary it \
             committed to did not confirm that the worker received the text. There is no \
             confirmed model receipt. Text already written may still arrive; inspect the transcript \
             before reissuing to avoid duplicates. If the instruction was load-bearing (an effort-escalation acknowledgement, a \
             \"re-read the spec\" nudge after a description edit, a hold on some action), verify \
             whether it took effect before relying on it.\n\n\
             Full record: `bossctl probe-status {probe_id}`.",
            state.as_str(),
        );
        self.file_probe_attention(run_id, probe_id, format!("Probe {probe_id}: {verdict}"), body)
            .await;
    }

    /// File a [`PROBE_UNDELIVERED_ATTENTION_KIND`] item against `run_id` and
    /// announce it. Best-effort throughout: the caller is reporting a
    /// delivery problem and has nothing useful to do with a second one.
    pub(super) async fn file_probe_attention(&self, run_id: &str, probe_id: &str, title: String, body: String) {
        let input = CreateAttentionItemInput {
            body_markdown: body,
            kind: PROBE_UNDELIVERED_ATTENTION_KIND.to_owned(),
            title,
            execution_id: Some(run_id.to_owned()),
            resolved_at: None,
            status: None,
            work_item_id: None,
        };
        let item = match self.work_db.create_attention_item(input) {
            Ok(item) => item,
            Err(err) => {
                tracing::warn!(
                    run_id,
                    probe_id,
                    ?err,
                    "could not file the undelivered-probe attention item; the abandonment is \
                     still recorded in probe-status but nothing will surface it to an operator",
                );
                return;
            }
        };
        let Ok(execution) = self.work_db.get_execution(run_id) else {
            return;
        };
        let Ok(work_item) = self.work_db.get_work_item(&execution.work_item_id) else {
            return;
        };
        self.publisher
            .publish_frontend_event_on_product(work_item.product_id(), FrontendEvent::AttentionItemCreated { item })
            .await;
    }

    /// Whether the worker process behind `run_id` probes *dead* right now.
    ///
    /// Used to keep [`ProbeDeliveryState::Consumed`] honest: a pane write
    /// that returns `Ok` only proves tmux accepted the keys, and a
    /// pane whose foreground process has already exited will accept those
    /// bytes with nobody to read them (observed with a `codex` pane, where the
    /// probe was nonetheless recorded `consumed`). Reuses the shared
    /// [`boss_engine_runtime::dead_pid_sweep::probe_pid`] liveness probe rather than a
    /// second `kill(pid, 0)` implementation.
    ///
    /// Deliberately conservative — this returns `true` only for a positive
    /// `ESRCH` verdict on a recorded pid. No recorded pid (`0`, i.e. the app
    /// has not reported one yet), `EPERM`, or any other errno all yield
    /// `false`, so an unverifiable worker keeps the pre-existing behaviour
    /// instead of being libelled as dead.
    pub(super) fn run_process_probes_dead(&self, run_id: &str) -> bool {
        let Some(shell_pid) = self.live_worker_states.shell_pid_for_run(run_id) else {
            return false;
        };
        if shell_pid <= 0 {
            return false;
        }
        matches!(
            boss_engine_runtime::dead_pid_sweep::probe_pid(shell_pid),
            boss_engine_runtime::dead_pid_sweep::PidStatus::Dead
        )
    }

    /// Take and return the in-flight probe for `run_id`, restoring any
    /// earlier reply contract. Production teardown walks the chain itself in
    /// [`Self::orphan_in_flight_probe_for_terminated_run`].
    #[cfg(test)]
    pub(super) fn take_in_flight_probe(&self, run_id: &str) -> Option<InFlightProbe> {
        let mut claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let mut claim = claims.remove(run_id)?;
        restore_live_predecessor(&mut claims, &records, run_id, claim.previous_reply.take());
        Some(claim)
    }

    /// Remove only the inspected claim, checking its lifecycle under the ownership lock.
    pub(super) fn take_in_flight_probe_if(
        &self,
        run_id: &str,
        probe_id: &str,
        eligible: impl FnOnce(ProbeDeliveryState) -> bool,
    ) -> Option<InFlightProbe> {
        self.take_in_flight_probe_where(run_id, probe_id, |_, state| eligible(state))
    }

    /// A boundary may extract a reply only after the parked text was submitted.
    pub(super) fn take_submitted_probe_reply(&self, run_id: &str, probe_id: &str) -> Option<InFlightProbe> {
        self.take_in_flight_probe_where(run_id, probe_id, |claim, state| {
            !claim.awaiting_turn_start
                && !claim.writing_after_interrupt
                && matches!(
                    state,
                    ProbeDeliveryState::Injected
                        | ProbeDeliveryState::Consumed
                        | ProbeDeliveryState::Buffered
                        | ProbeDeliveryState::Unconfirmed
                        | ProbeDeliveryState::Orphaned
                )
        })
    }

    fn take_in_flight_probe_where(
        &self,
        run_id: &str,
        probe_id: &str,
        eligible: impl FnOnce(&InFlightProbe, ProbeDeliveryState) -> bool,
    ) -> Option<InFlightProbe> {
        let mut claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        if claims.get(run_id)?.probe_id != probe_id || claims.get(run_id)?.reply_reading {
            return None;
        }
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        if !eligible(claims.get(run_id)?, records.get(probe_id)?.state) {
            return None;
        }
        take_matching_in_flight_claim(&mut claims, &records, run_id, probe_id)
    }

    /// Settle displaced reply contracts only after a confirmed interrupt.
    pub(super) fn settle_interrupted_probe_reply(&self, run_id: &str, probe_id: &str) -> Vec<String> {
        let mut claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let Some(claim) = claims.get_mut(run_id).filter(|claim| claim.probe_id == probe_id) else {
            return Vec::new();
        };
        let mut previous = claim.previous_reply.take();
        let mut records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let mut ids = Vec::new();
        while let Some(mut reply) = previous {
            if let Some(record) = records.get_mut(&reply.probe_id)
                && record.state != ProbeDeliveryState::Replied
            {
                let was_buffered = record.state == ProbeDeliveryState::Buffered;
                record.state = if was_buffered {
                    ProbeDeliveryState::Unconfirmed
                } else {
                    ProbeDeliveryState::Orphaned
                };
                record.detail = Some(if was_buffered {
                    format!("buffered input may survive interrupting probe {probe_id}; receipt is unconfirmed")
                } else {
                    format!("reply turn interrupted by probe {probe_id}")
                });
                record.displaced_by_probe = Some(probe_id.to_owned());
                record.settled_unconfirmed = was_buffered;
                ids.push(reply.probe_id);
            }
            previous = reply.previous_reply.take();
        }
        drop(records);
        drop(claims);
        let mut resolutions = self
            .pane
            .probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned");
        for id in &ids {
            resolutions.remove(id);
        }
        drop(resolutions);
        for id in &ids {
            if let Some(record) = self.probe_record(id) {
                self.after_probe_lifecycle_change(id, record.state);
            }
        }
        ids
    }

    /// Lease an earlier snapshot only after its own prompt receipt is confirmed.
    /// Keep an awaiting buffered notice owned until its bounded lifecycle settles it.
    pub(super) fn take_previous_probe_reply(&self, run_id: &str) -> Option<InFlightProbe> {
        let mut claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let mut previous = claims.get_mut(run_id)?.previous_reply.as_deref_mut();
        while let Some(reply) = previous {
            if !reply.reply_reading && !reply.awaiting_turn_start {
                reply.reply_reading = true;
                return Some(reply.clone());
            }
            previous = reply.previous_reply.as_deref_mut();
        }
        None
    }

    /// Commit a leased reply only while its snapshot is still owned.
    /// A confirmed interrupt may settle it while transcript I/O is pending.
    pub(super) fn commit_previous_probe_reply(&self, run_id: &str, probe_id: &str) -> bool {
        let claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let mut reply = claims.get(run_id);
        while let Some(entry) = reply {
            if entry.probe_id == probe_id && entry.reply_reading && !entry.awaiting_turn_start {
                self.set_probe_lifecycle(probe_id, ProbeDeliveryState::Replied);
                return true;
            }
            reply = entry.previous_reply.as_deref();
        }
        false
    }

    /// Complete a leased read without resurrecting a reply settled by an interrupt.
    pub(super) fn finish_previous_probe_reply(&self, run_id: &str, probe_id: &str, replied: bool) {
        let mut claims = self
            .pane
            .in_flight_probes
            .lock()
            .expect("in_flight_probes mutex poisoned");
        let records = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        let Some(mut claim) = claims.remove(run_id) else {
            return;
        };
        if claim.probe_id == probe_id {
            if replied {
                restore_live_predecessor(&mut claims, &records, run_id, claim.previous_reply.take());
                return;
            }
            claim.reply_reading = false;
        } else {
            let mut link = &mut claim.previous_reply;
            while link.is_some() {
                if link.as_ref().is_some_and(|reply| reply.probe_id == probe_id) {
                    let mut reply = link.take().expect("reply link was present");
                    if replied {
                        *link = reply.previous_reply.take();
                    } else {
                        reply.reply_reading = false;
                        *link = Some(reply);
                    }
                    break;
                }
                link = &mut link.as_mut().expect("reply link was present").previous_reply;
            }
        }
        restore_live_predecessor(&mut claims, &records, run_id, Some(Box::new(claim)));
    }

    /// Record `probe_id`'s current delivery stage. Call sites drive
    /// every transition explicitly (see [`ProbeDeliveryState`]) —
    /// there's no automatic advancement based on other bookkeeping,
    /// so a probe id with no entry has never been queued in this
    /// process (or the engine restarted).
    ///
    /// A transition for an id that was never queued is dropped rather than
    /// inventing a record: `run_id`/`urgent` are only knowable at queue time,
    /// and a status answer that guessed them would be worse than "unknown
    /// probe id".
    pub(super) fn set_probe_lifecycle(&self, probe_id: &str, state: ProbeDeliveryState) {
        self.set_probe_lifecycle_detail(probe_id, state, None);
    }

    /// [`Self::set_probe_lifecycle`] plus an operator-facing note explaining
    /// how the probe reached `state` — surfaced verbatim by
    /// `bossctl probe-status`. Passing `None` clears any previous note, so a
    /// probe that recovers from `Unconfirmed` doesn't keep a stale
    /// explanation.
    pub(super) fn set_probe_lifecycle_detail(&self, probe_id: &str, state: ProbeDeliveryState, detail: Option<String>) {
        let mut guard = self
            .pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned");
        match guard.get_mut(probe_id) {
            Some(record) => {
                if record.state == ProbeDeliveryState::Undeliverable {
                    return;
                }
                record.state = state;
                record.detail = detail;
            }
            None => tracing::warn!(
                probe_id,
                state = state.as_str(),
                "probe lifecycle transition for an id that was never queued; dropping",
            ),
        }
        drop(guard);
        self.after_probe_lifecycle_change(probe_id, state);
    }

    /// What a probe reaching `state` settles beyond its own record.
    pub(super) fn after_probe_lifecycle_change(&self, probe_id: &str, state: ProbeDeliveryState) {
        if state.is_delivered() {
            self.resolve_worker_signal_attentions_if_pending(probe_id);
        } else if state.is_undeliverable() {
            // This probe will never reach `is_delivered()` now, so its
            // worker-signal tag (if any) would otherwise sit in
            // `probe_worker_signal_resolution` for the life of the engine
            // process — never resolving an attention (correctly, since the
            // probe never landed) but never freed either. Drop the tag
            // without touching any attention item.
            self.pane
                .probe_worker_signal_resolution
                .lock()
                .expect("probe_worker_signal_resolution mutex poisoned")
                .remove(probe_id);
        }
        if let Some(record) = self.probe_record(probe_id)
            && matches!(record.origin, ProbeOrigin::HungWait)
            && state != ProbeDeliveryState::Queued
        {
            self.emit_hung_wait_probe_lifecycle(probe_id, &record);
        }
    }

    fn emit_hung_wait_probe_lifecycle(&self, probe_id: &str, record: &ProbeRecord) {
        use boss_dispatch_events::{DispatchEvent, Outcome, Stage};
        let displaced = record.displaced_by_probe.is_some();
        let outcome = if record.state.is_delivered()
            || record.state.is_in_progress()
            || (record.state == ProbeDeliveryState::Orphaned && displaced)
        {
            Outcome::Ok
        } else if record
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("suppressed"))
        {
            Outcome::Skipped
        } else {
            Outcome::Error
        };
        let reason = format!(
            "lifecycle: {}; {}",
            record.state.as_str(),
            record.detail.as_deref().unwrap_or("hung-wait probe transition"),
        );
        let mut event = DispatchEvent::new(Stage::ExecutionLivenessReconcile, outcome, &record.run_id);
        if let Ok(execution) = self.work_db.get_execution(&record.run_id) {
            event = event.with_work_item(&execution.work_item_id);
        }
        self.dispatch_events.emit_sync(event.with_details(serde_json::json!({
            "action": "hung_wait_probe",
            "probe_id": probe_id,
            "probe_state": record.state.as_str(),
            "displaced": displaced,
            "detail": record.detail,
            "reason": reason,
        })));
    }

    /// Tag `probe_id` (targeting `run_id`) so that once its lifecycle first
    /// reaches [`ProbeDeliveryState::is_delivered`], the run's open
    /// `worker_signal` attention items are resolved.
    ///
    /// Called from [`Self::queue_probe_resolving_worker_signal`] — the entry
    /// point `handle_probe_run` uses for every human/coordinator-issued
    /// probe — under the same critical section that queues the probe, so
    /// the tag exists before the probe is visible to any dispatcher.
    /// Acceptance alone is not the ack gesture, delivery is — see the field
    /// doc on [`ServerState::probe_worker_signal_resolution`] for the
    /// asymmetry this closes.
    pub(super) fn mark_probe_for_worker_signal_resolution(&self, probe_id: &str, run_id: &str) {
        self.pane
            .probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned")
            .insert(probe_id.to_owned(), run_id.to_owned());
    }

    /// Resolve the run's open `worker_signal` attention items if `probe_id`
    /// was tagged by [`Self::mark_probe_for_worker_signal_resolution`] and
    /// has not already resolved them. Idempotent: the tag is removed on the
    /// first delivered transition, so a later `Replied` (or a duplicate
    /// `Consumed`/`Buffered` write) is a no-op here.
    fn resolve_worker_signal_attentions_if_pending(&self, probe_id: &str) {
        let run_id = self
            .pane
            .probe_worker_signal_resolution
            .lock()
            .expect("probe_worker_signal_resolution mutex poisoned")
            .remove(probe_id);
        let Some(run_id) = run_id else {
            return;
        };
        match self.work_db.resolve_worker_signal_attentions_for_execution(&run_id) {
            Ok(0) => {}
            Ok(resolved) => {
                tracing::info!(
                    run_id,
                    probe_id,
                    resolved,
                    "probe delivered: resolved unresolved worker-escalation/blocker attention \
                     item(s) now that the acknowledgement actually reached the worker",
                );
            }
            Err(err) => {
                tracing::warn!(
                    run_id,
                    probe_id,
                    ?err,
                    "probe delivered: failed to resolve worker-escalation attention items",
                );
            }
        }
    }

    /// Full record for `probe_id`, if this engine process queued it.
    /// Answers `FrontendRequest::ProbeStatus`.
    pub(super) fn probe_record(&self, probe_id: &str) -> Option<ProbeRecord> {
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get(probe_id)
            .cloned()
    }

    /// Query the current lifecycle stage for `probe_id`, if any is
    /// tracked. Used by `dispatch_probe_reply_on_stop` to skip reply
    /// extraction for a probe the engine never actually dispatched,
    /// and by tests to assert the corrected no-auto-redelivery
    /// behavior without depending on internal queue contents.
    pub(super) fn probe_lifecycle_state(&self, probe_id: &str) -> Option<ProbeDeliveryState> {
        self.pane
            .probe_lifecycle
            .lock()
            .expect("probe_lifecycle mutex poisoned")
            .get(probe_id)
            .map(|record| record.state)
    }
}
