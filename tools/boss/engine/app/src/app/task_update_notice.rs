//! `[task-update]` notices: telling a live worker that its task was edited.
//!
//! A name or description edit on an active task produces a notice asking the
//! bound worker to re-read it. The notice is one of the engine's own messages
//! to that worker, alongside the completion ladder's auto-nudges. It travels
//! the run's probe queue like the auto-nudges, so neither can cut short the
//! other's reply turn: an interrupted auto-nudge is settled `Orphaned` and
//! counted by the ladder as a delivery failure. See "One ordered path for the
//! engine's own messages" in `tools/boss/docs/worker-liveness-contract.md`
//! for the incident history. Concretely:
//!
//! * it is queued on the run's probe queue, tagged
//!   [`ProbeOrigin::TaskUpdate`](super::probes::ProbeOrigin), so it holds the
//!   run's single in-flight slot while the worker answers it and waits its
//!   turn while the worker answers something else;
//! * at most one waits per run: an edit made while a notice is still queued
//!   is folded into it ([`ServerState::queue_task_update_probe`]), so the
//!   worker gets one re-read prompt however many edits piled up;
//! * it never sends `Escape` into a running build or tool call: when no
//!   other probe holds the slot, it routes through
//!   [`dispatch_probe_now`](super::worker_events::dispatch_probe_now), which
//!   types into a parked prompt, buffers into a mid-turn composer without
//!   interrupting, or stays queued for the next boundary when mid-turn input
//!   is refused.

use super::probes::TaskUpdateQueued;
use super::*;

/// The two fields of a task a worker is told about when they change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    pub name: String,
    pub description: String,
}

impl TaskSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
        }
    }
}

/// One change to a task as its worker needs to hear about it: how the task
/// read when the worker last saw it, and how it reads now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEdit {
    pub from: TaskSpec,
    pub to: TaskSpec,
}

impl TaskEdit {
    /// The notice for this edit, or `None` when it changes nothing.
    pub fn notice_text(&self) -> Option<String> {
        build_chore_update_message(
            &self.from.name,
            &self.to.name,
            &self.from.description,
            &self.to.description,
        )
    }

    /// This edit and `later` as one: from what the worker saw before this
    /// edit to what `later` left behind.
    pub fn followed_by(&self, later: &TaskEdit) -> TaskEdit {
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
pub fn goes_back_on_the_queue_after(state: ProbeDeliveryState) -> bool {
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
        if !matches!(queued, TaskUpdateQueued::Cancelled(_)) {
            self.restart_run_report_allowance(run_id);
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

    /// A message that asks a live run for more work starts its submission
    /// allowance again. Automatic nudges and declaration questions do not: they
    /// answer a worker that is not finishing, which is what the limit bounds.
    pub(super) fn restart_run_report_allowance(&self, run_id: &str) {
        if let Err(err) = self.work_db.restart_run_report_allowance(run_id) {
            tracing::warn!(run_id, ?err, "could not restart the run's submission allowance");
        }
    }

    pub(super) fn run_can_take_queued_probes(&self, run_id: &str) -> bool {
        self.worker_registry.slot_for_run(run_id).is_some() || self.spoke_probe_owner_remains(run_id)
    }

    /// Give the queued notice `probe_id` its first delivery opportunity.
    ///
    /// Whatever this does not deliver stays queued, and the worker's next
    /// `PostToolUse` or `Stop` boundary delivers it — so every exit here is
    /// "delivered", "settled with a reason", or "still queued", never lost.
    ///
    /// * While another probe holds the run's in-flight slot — the worker is
    ///   being handed, or is answering, a nudge or an explicitly requested probe —
    ///   the notice waits. Interrupting there would settle that probe as
    ///   undelivered and count a delivery failure against a healthy worker.
    /// * Otherwise the queue is drained in order through the ordinary
    ///   immediate dispatch without sending `Escape`: a parked worker is
    ///   handed the front of the queue now, a mid-turn buffering driver takes
    ///   it into its composer without interrupting any running build or tool
    ///   call, and a worker with no injectable posture keeps the notice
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
        let outcome = super::worker_events::dispatch_probe_now(self, run_id).await;
        tracing::debug!(
            run_id,
            probe_id,
            outcome = outcome.as_str(),
            "task-update: immediate dispatch attempted"
        );
    }
}
