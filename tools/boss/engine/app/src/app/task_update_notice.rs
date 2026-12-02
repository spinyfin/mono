//! `[task-update]` notices: telling a live worker that its task was edited.
//!
//! A name or description edit on an active task produces a notice asking the
//! bound worker to re-read it. The notice is one of the engine's own messages
//! to that worker, alongside the completion ladder's auto-nudges, and the two
//! used to reach the pane by different routes: the notice was written (or
//! interrupted in) directly, outside the run's probe queue, while a nudge went
//! through it. Neither knew about the other, so a notice arriving while the
//! worker was answering a nudge cut that reply turn short. The nudge was then
//! settled as undelivered, the ladder counted a delivery failure, and a few
//! quick edits to one description failed a healthy worker.
//!
//! So a notice travels the same ordered path as every other probe
//! ("One ordered path for the engine's own messages" in
//! `tools/boss/docs/worker-liveness-contract.md`):
//!
//! * it is queued on the run's probe queue, tagged
//!   [`ProbeOrigin::TaskUpdate`](super::probes::ProbeOrigin), so it holds the
//!   run's single in-flight slot while the worker answers it and waits its
//!   turn while the worker answers something else;
//! * at most one waits per run: an edit made while a notice is still queued
//!   is folded into it ([`ServerState::queue_task_update_probe`]), so the
//!   worker gets one re-read prompt however many edits piled up;
//! * a worker busy with its *own* turn is still interrupted for it, as
//!   before — that is the worker's turn, not the reply to another message.

use super::pane_delivery::PaneInputPosture;
use super::probes::TaskUpdateQueued;
use super::*;

/// The two fields of a task a worker is told about when they change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TaskSpec {
    pub(super) name: String,
    pub(super) description: String,
}

impl TaskSpec {
    pub(super) fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
        }
    }
}

/// One change to a task as its worker needs to hear about it: how the task
/// read when the worker last saw it, and how it reads now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TaskEdit {
    pub(super) from: TaskSpec,
    pub(super) to: TaskSpec,
}

impl TaskEdit {
    /// The notice for this edit, or `None` when it changes nothing.
    pub(super) fn notice_text(&self) -> Option<String> {
        build_chore_update_message(
            &self.from.name,
            &self.to.name,
            &self.from.description,
            &self.to.description,
        )
    }

    /// This edit and `later` as one: from what the worker saw before this
    /// edit to what `later` left behind.
    pub(super) fn followed_by(&self, later: &TaskEdit) -> TaskEdit {
        TaskEdit {
            from: self.from.clone(),
            to: later.to.clone(),
        }
    }
}

/// Whether a notice whose interrupting delivery settled in `state` is put
/// back on the queue for the worker's next boundary.
///
/// Only when nothing was written and the run is still there to hear it:
/// `InterruptFailed` is a worker whose own turn would not yield. Every other
/// settlement either put the text in the pane (`Buffered`, `Unconfirmed`,
/// `Orphaned` — queueing it again would show the worker the notice twice) or
/// means the run is gone or the probe was deliberately discarded
/// (`Abandoned`, `Dropped` — queueing it again would strand or resurrect it).
pub(super) fn goes_back_on_the_queue_after(state: ProbeDeliveryState) -> bool {
    state == ProbeDeliveryState::InterruptFailed
}

impl ServerState {
    /// Put the notice for `edit` on `run_id`'s probe queue and return the id
    /// of the probe now carrying it, or `None` when nothing needs delivering
    /// (the edit changes nothing, cancels a waiting notice out, or the run
    /// has no pane left).
    ///
    /// Synchronous on purpose: the caller invokes it in edit order, before it
    /// hands delivery to a background task, so two quick edits cannot be
    /// queued in the wrong order by whichever task happened to run first.
    pub(super) fn queue_task_update_notice(&self, run_id: &str, edit: TaskEdit) -> Option<String> {
        if !self.run_can_take_queued_probes(run_id) {
            tracing::warn!(run_id, "task-update: the run has no live pane; notice not queued");
            return None;
        }
        let queued = self.queue_task_update_probe(run_id, edit, true)?;
        // The check above and the insert are not atomic with the teardown
        // drain in `release_worker_pane`: a probe queued after that drain ran
        // would read `queued` forever. Settle it here instead.
        if !self.run_can_take_queued_probes(run_id) {
            self.abandon_pending_probes_for_terminated_run(
                run_id,
                "run's pane was released while a task-update notice was being queued",
            );
            return None;
        }
        match queued {
            TaskUpdateQueued::Queued(probe_id) => {
                tracing::info!(run_id, %probe_id, "task-update: notice queued for the worker");
                Some(probe_id)
            }
            TaskUpdateQueued::Folded(probe_id) => {
                tracing::info!(
                    run_id,
                    %probe_id,
                    "task-update: folded into the notice already waiting for the worker; it gets one \
                     re-read prompt covering both edits",
                );
                Some(probe_id)
            }
            TaskUpdateQueued::Cancelled(probe_id) => {
                tracing::info!(
                    run_id,
                    %probe_id,
                    "task-update: the edit put the task back as the worker last saw it; the waiting \
                     notice was withdrawn",
                );
                None
            }
        }
    }

    fn run_can_take_queued_probes(&self, run_id: &str) -> bool {
        self.worker_registry.slot_for_run(run_id).is_some() || self.spoke_probe_owner_remains(run_id)
    }

    /// Give the queued notice `probe_id` its first delivery opportunity.
    ///
    /// Whatever this does not deliver stays queued, and the worker's next
    /// `PostToolUse` or `Stop` boundary delivers it — so every exit here is
    /// "delivered", "settled with a reason", or "still queued", never lost.
    ///
    /// * While another probe holds the run's in-flight slot — the worker is
    ///   being handed, or is answering, a nudge or an operator's probe — the
    ///   notice waits. Interrupting there is what used to fail workers.
    /// * A worker mid-turn on its own work, on a driver that buffers pane
    ///   input, is interrupted and the notice submitted at its prompt.
    /// * Otherwise the queue is drained in order through the ordinary
    ///   immediate dispatch: a parked worker is handed the front of the
    ///   queue now, and a worker with no injectable posture keeps the notice
    ///   queued for its boundary.
    pub(super) async fn deliver_task_update_notice(self: &Arc<Self>, run_id: &str, probe_id: &str) {
        if self.has_in_flight_probe(run_id) {
            tracing::info!(
                run_id,
                probe_id,
                in_flight = self.in_flight_probe_id(run_id).as_deref(),
                "task-update: another probe is in flight for this worker; the notice waits for the \
                 boundary that ends its reply turn rather than interrupting it",
            );
            return;
        }
        let busy_on_its_own_turn = !self.spoke_probe_owner_remains(run_id)
            && self.worker_registry.slot_for_run(run_id).is_some_and(|slot_id| {
                self.pane_input_posture_for_run(run_id, slot_id) == PaneInputPosture::MidTurnBuffered
            });
        if !busy_on_its_own_turn {
            let outcome = super::worker_events::dispatch_probe_now(self, run_id).await;
            tracing::debug!(
                run_id,
                probe_id,
                outcome = outcome.as_str(),
                "task-update: immediate dispatch attempted"
            );
            return;
        }
        // A worker that cannot be stopped (a long tool call that ignores
        // Escape) leaves this probe settled `InterruptFailed` with nothing
        // written; the interrupting path puts the notice itself back on the
        // queue for the worker's next boundary.
        let delivery = super::probe_interrupt::deliver_probe_interrupting(self, run_id, probe_id).await;
        tracing::info!(
            run_id,
            probe_id,
            state = delivery.state.as_str(),
            interrupt = delivery.interrupt.as_str(),
            "task-update: interrupting delivery settled",
        );
    }

    /// Put a notice whose interrupting delivery wrote nothing back on the
    /// queue for the worker's next boundary, ahead of any later edit that
    /// queued behind it meanwhile (the two are folded into one notice).
    ///
    /// The probe that failed keeps its `InterruptFailed` record — that
    /// attempt did fail, and says so — while the worker is still told about
    /// the edit, under a fresh probe id, once it reaches a boundary.
    pub(super) fn requeue_task_update_after_failed_interrupt(
        &self,
        run_id: &str,
        failed_probe_id: &str,
        edit: TaskEdit,
    ) {
        if !self.run_can_take_queued_probes(run_id) {
            return;
        }
        let requeued = self.queue_task_update_probe(run_id, edit, false);
        tracing::info!(
            run_id,
            failed_probe_id,
            ?requeued,
            "task-update: the worker's turn could not be interrupted; notice re-queued for its next \
             boundary",
        );
    }
}
