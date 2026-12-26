//! Recovery for a nudge an idle worker is still owed.
//!
//! An idle worker produces no further Stop, so a nudge that is held back has to
//! be kept until the recurring sweep can send it. Two kinds are kept in the
//! database ([`boss_work_db::OwedNudge`]), so they also survive an engine
//! restart: one held by a build wait, whose time limit the sweep enforces, and
//! the message telling a worker its done report was refused, which replaces
//! whatever nudge would otherwise be sent until the worker has received it or
//! declared again. All of it is behind the `stranded_nudge_recovery` flag.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Mutex;

use boss_work_db::OwedNudge;
use serde::{Deserialize, Serialize};

use super::*;
use crate::finalize_passes::AssistantTurnRead;

/// The owed nudges this process has handed to the probe queue, as the
/// fingerprint queued for each execution. In memory on purpose: the queue does not survive a restart either, so a
/// restarted engine sends an unconfirmed nudge again.
#[derive(Default)]
pub(super) struct OwedNudgeDeliveries(Mutex<HashMap<String, String>>);

impl OwedNudgeDeliveries {
    fn queued(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.0.lock().expect("OwedNudgeDeliveries mutex poisoned")
    }
}

/// The [`StopOutcome`]s a nudge can report, in the form a row keeps them.
#[derive(Serialize, Deserialize)]
enum StoredOutcome {
    AwaitingInput,
    AwaitingRunDoneDeclaration { reason: String },
    StalePr { pr_url: String, reason: String },
    EmptyDiffPr { pr_url: String },
}

impl StoredOutcome {
    fn encode(outcome: &StopOutcome) -> Option<String> {
        let stored = match outcome {
            StopOutcome::AwaitingInput => Self::AwaitingInput,
            StopOutcome::AwaitingRunDoneDeclaration { reason } => {
                Self::AwaitingRunDoneDeclaration { reason: reason.clone() }
            }
            StopOutcome::StalePr { pr_url, reason } => Self::StalePr {
                pr_url: pr_url.clone(),
                reason: reason.clone(),
            },
            StopOutcome::EmptyDiffPr { pr_url } => Self::EmptyDiffPr { pr_url: pr_url.clone() },
            _ => return None,
        };
        serde_json::to_string(&stored).ok()
    }

    fn decode(encoded: &str) -> StopOutcome {
        match serde_json::from_str(encoded) {
            Ok(Self::AwaitingRunDoneDeclaration { reason }) => StopOutcome::AwaitingRunDoneDeclaration { reason },
            Ok(Self::StalePr { pr_url, reason }) => StopOutcome::StalePr { pr_url, reason },
            Ok(Self::EmptyDiffPr { pr_url }) => StopOutcome::EmptyDiffPr { pr_url },
            Ok(Self::AwaitingInput) | Err(_) => StopOutcome::AwaitingInput,
        }
    }
}

/// The message for a refused `no-changes-needed` declaration, naming why.
pub(super) fn refused_no_op_probe(reason: &str) -> String {
    format!("{NO_OP_DECLARATION_REFUSED_PROBE}\n\nWhy it was refused: {reason}.")
}

impl WorkerCompletionHandler {
    pub(super) fn stranded_nudge_recovery(&self) -> bool {
        self.feature_flags.is_enabled("stranded_nudge_recovery")
    }

    /// The text build-wait wording is matched against: the final assistant
    /// message, since an earlier "waiting for the build" says nothing about
    /// how the turn ended.
    pub(super) async fn build_wait_narration(&self, execution_id: &str) -> Option<String> {
        if !self.stranded_nudge_recovery() {
            return self.read_final_triage_message(execution_id).await.into_message();
        }
        match self.read_assistant_text_turns(execution_id).await {
            AssistantTurnRead::Turns(mut turns) => turns.pop(),
            _ => None,
        }
    }

    /// Tell a worker its done report was refused. The message is recorded
    /// before anything can hold it back.
    pub(super) async fn nudge_refused_declaration(
        &self,
        execution: &crate::work::WorkExecution,
        probe_text: &str,
        fingerprint: &str,
    ) -> StopOutcome {
        if self.stranded_nudge_recovery()
            && let Some(proceed_outcome) = StoredOutcome::encode(&StopOutcome::AwaitingInput)
        {
            self.owe_nudge(
                OwedNudge::builder()
                    .execution_id(execution.id.clone())
                    .probe_text(probe_text)
                    .fingerprint(fingerprint)
                    .proceed_outcome(proceed_outcome)
                    .build(),
            );
        }
        on_heap(|| self.nudge_or_park(execution, probe_text, fingerprint, None, StopOutcome::AwaitingInput)).await
    }

    /// Record a nudge held by a build wait and put it on the recurring sweep,
    /// so the wait's time limit expires without another Stop.
    pub(super) fn hold_for_build_wait(
        &self,
        execution: &crate::work::WorkExecution,
        probe_text: &str,
        fingerprint: &str,
        bound_pr_url: Option<&str>,
        proceed_outcome: StopOutcome,
        waited_secs: i64,
    ) {
        if let Some(encoded) = StoredOutcome::encode(&proceed_outcome) {
            self.owe_nudge(
                OwedNudge::builder()
                    .execution_id(execution.id.clone())
                    .probe_text(probe_text)
                    .fingerprint(fingerprint)
                    .maybe_bound_pr_url(bound_pr_url)
                    .proceed_outcome(encoded)
                    .build_wait_since_epoch(boss_engine_utils::epoch_time::now_epoch_secs() - waited_secs)
                    .build(),
            );
        }
        self.background_children_tracker.record_intent(
            &execution.id,
            BackgroundNudgeIntent {
                probe_text: probe_text.to_owned(),
                fingerprint: fingerprint.to_owned(),
                bound_pr_url: bound_pr_url.map(str::to_owned),
                proceed_outcome,
                activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                hold: NudgeHold::BuildWait,
                recovery: true,
            },
        );
    }

    fn owe_nudge(&self, mut nudge: OwedNudge) {
        nudge.declaration_id = self.current_declaration_id(&nudge.execution_id);
        self.owed_nudge_deliveries.queued().remove(&nudge.execution_id);
        if let Err(err) = self.work_db.upsert_owed_nudge(&nudge) {
            tracing::error!(execution_id = %nudge.execution_id, ?err, "auto-nudge: could not record the owed nudge");
        }
    }

    /// The nudge still owed to `execution_id`, retiring it first if the worker
    /// has received it.
    pub(super) fn settle_owed_nudge(&self, execution_id: &str) -> Option<OwedNudge> {
        if !self.stranded_nudge_recovery() {
            return None;
        }
        let nudge = match self.work_db.owed_nudge(execution_id) {
            Ok(nudge) => nudge?,
            Err(err) => {
                tracing::warn!(execution_id, ?err, "auto-nudge: could not read the owed nudge");
                return None;
            }
        };
        // The queuer reports on the latest nudge, which says nothing about this
        // one unless it is the one that was queued.
        let queued = self.owed_nudge_deliveries.queued().get(execution_id) == Some(&nudge.fingerprint);
        if queued {
            match self.probe_queuer.nudge_delivery(execution_id) {
                NudgeDelivery::Settled
                | NudgeDelivery::Displaced {
                    was_submitted: true, ..
                } => {
                    self.delete_owed_nudge(execution_id);
                    return None;
                }
                NudgeDelivery::Pending { .. } => {}
                NudgeDelivery::Withdrawn { .. } | NudgeDelivery::Failed { .. } | NudgeDelivery::Displaced { .. } => {
                    self.requeue_owed_nudge(execution_id)
                }
            }
        }
        Some(nudge)
    }

    /// The refusal message that must be sent instead of the caller's nudge.
    pub(super) fn owed_refusal(&self, execution_id: &str, caller_fingerprint: &str) -> Option<OwedNudge> {
        let nudge = self.settle_owed_nudge(execution_id)?;
        if nudge.build_wait_since_epoch.is_some() {
            return None;
        }
        // A different nudge after a new declaration: the refusal is history.
        if nudge.fingerprint != caller_fingerprint && self.declared_again(&nudge) {
            self.delete_owed_nudge(execution_id);
            return None;
        }
        Some(nudge)
    }

    /// Whether the worker has reported done since `nudge` was recorded. The
    /// report already in force at that time does not count.
    fn declared_again(&self, nudge: &OwedNudge) -> bool {
        self.current_declaration_id(&nudge.execution_id)
            .is_some_and(|id| nudge.declaration_id.as_ref() != Some(&id))
    }

    fn current_declaration_id(&self, execution_id: &str) -> Option<String> {
        self.work_db
            .current_run_done_declaration_id(execution_id)
            .unwrap_or_else(|err| {
                tracing::warn!(execution_id, ?err, "auto-nudge: could not read the current done report");
                None
            })
    }

    /// Drop a build-wait nudge once a later Stop, no longer held by that wait,
    /// has a different one to send. Replaying it would repeat an instruction
    /// the worker has moved past.
    pub(super) fn retire_superseded_build_wait(&self, execution_id: &str, probe_text: &str, fingerprint: &str) {
        let superseded = self.settle_owed_nudge(execution_id).is_some_and(|nudge| {
            nudge.build_wait_since_epoch.is_some()
                && (nudge.fingerprint != fingerprint || nudge.probe_text != probe_text)
        });
        if superseded {
            self.delete_owed_nudge(execution_id);
        }
    }

    /// Measure a build wait from its first sighting, also across a restart.
    pub(super) fn restore_build_wait(&self, execution_id: &str) {
        if let Some(since) = self
            .settle_owed_nudge(execution_id)
            .and_then(|nudge| nudge.build_wait_since_epoch)
        {
            self.build_wait_tracker.restore(execution_id, since);
        }
    }

    /// A nudge was handed to the probe queue. Only the owed one is tracked: any
    /// other leaves the owed nudge unconfirmed, so it is still to be sent.
    pub(super) fn note_owed_nudge_queued(&self, execution_id: &str, fingerprint: &str) {
        if !self.stranded_nudge_recovery() {
            return;
        }
        let owed = matches!(
            self.work_db.owed_nudge(execution_id),
            Ok(Some(nudge)) if nudge.fingerprint == fingerprint
        );
        let mut queued = self.owed_nudge_deliveries.queued();
        if owed {
            queued.insert(execution_id.to_owned(), fingerprint.to_owned());
        } else {
            queued.remove(execution_id);
        }
    }

    /// The queued nudge never arrived; it is still owed.
    pub(super) fn requeue_owed_nudge(&self, execution_id: &str) {
        self.owed_nudge_deliveries.queued().remove(execution_id);
    }

    /// Stop retrying once the nudge ladder has ended (the run parked or
    /// failed). A queued or debounced nudge is still on its way.
    pub(super) fn drop_owed_nudge_after(&self, execution_id: &str, outcome: &StopOutcome) {
        if self.stranded_nudge_recovery()
            && !matches!(outcome, StopOutcome::NudgeDebounced | StopOutcome::DbError)
            && !Self::nudge_queued_a_probe(outcome)
        {
            self.delete_owed_nudge(execution_id);
        }
    }

    /// Drop the owed nudge if it is the one identified by `fingerprint`.
    pub(super) fn drop_owed_nudge_matching(&self, execution_id: &str, fingerprint: &str) {
        if self
            .settle_owed_nudge(execution_id)
            .is_some_and(|nudge| nudge.fingerprint == fingerprint)
        {
            self.delete_owed_nudge(execution_id);
        }
    }

    fn delete_owed_nudge(&self, execution_id: &str) {
        self.requeue_owed_nudge(execution_id);
        if let Err(err) = self.work_db.delete_owed_nudge(execution_id) {
            tracing::warn!(execution_id, ?err, "auto-nudge: could not delete the owed nudge");
        }
    }

    /// With the flag off, forget the retries this feature put on the recurring
    /// sweep. Other background-nudge intents stay.
    pub(super) fn drop_disabled_recovery_intents(&self) {
        if !self.stranded_nudge_recovery() {
            self.background_children_tracker.forget_recovery_intents();
        }
    }

    pub(super) fn owed_nudge_execution_ids(&self) -> Vec<String> {
        if !self.stranded_nudge_recovery() {
            return Vec::new();
        }
        self.work_db.owed_nudge_execution_ids().unwrap_or_else(|err| {
            tracing::warn!(?err, "auto-nudge: could not list owed nudges");
            Vec::new()
        })
    }

    /// The owed-nudge part of the recurring recheck. `Break` ends the recheck;
    /// `Continue` leaves an intent in place for it to replay, rebuilding one
    /// from the database when this process has none (an engine restart).
    pub(super) fn recheck_owed_nudge(&self, execution_id: &str) -> ControlFlow<Option<StopOutcome>> {
        let Some(nudge) = self.settle_owed_nudge(execution_id) else {
            return ControlFlow::Continue(());
        };
        let execution = match self.work_db.get_execution(execution_id) {
            Ok(execution) if execution.status.is_live() => execution,
            Ok(_) => {
                self.delete_owed_nudge(execution_id);
                self.background_children_tracker.forget(execution_id);
                return ControlFlow::Break(None);
            }
            Err(err) => {
                tracing::warn!(execution_id, ?err, "auto-nudge: could not load execution; will retry");
                return ControlFlow::Break(None);
            }
        };
        let intent = self.background_children_tracker.intent(execution_id);
        if self.declared_again(&nudge) {
            self.delete_owed_nudge(execution_id);
            // A pending declaration question finalizes from the new declaration.
            if intent
                .is_some_and(|intent| matches!(intent.proceed_outcome, StopOutcome::AwaitingRunDoneDeclaration { .. }))
            {
                return ControlFlow::Continue(());
            }
            self.background_children_tracker.forget_intent(execution_id);
            return ControlFlow::Break(None);
        }
        // An explicit hold only defers the nudge; wait for it without
        // re-announcing it on every pass.
        if let Some(record) = self.hold_registry.get(execution_id) {
            return ControlFlow::Break(Some(StopOutcome::Held { reason: record.reason }));
        }
        if let Some(reason) = self.unresolved_worker_signal_reason(&execution) {
            return ControlFlow::Break(Some(StopOutcome::EscalationPending { reason }));
        }
        let replace_intent = match (nudge.build_wait_since_epoch, &intent) {
            (_, None) => true,
            // A refusal outranks whatever was being retried before it.
            (None, Some(intent)) => intent.fingerprint != nudge.fingerprint,
            (Some(_), Some(_)) => false,
        };
        if let Some(since) = nudge.build_wait_since_epoch {
            self.build_wait_tracker.restore(execution_id, since);
            if intent.as_ref().is_none_or(|intent| intent.hold == NudgeHold::BuildWait)
                && let BuildWaitDecision::Suppress { waited_secs } = self.build_wait_tracker.record(
                    execution_id,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                    self.build_wait_horizon_secs,
                )
            {
                return ControlFlow::Break(Some(StopOutcome::BuildWaitPending { waited_secs }));
            }
        }
        if replace_intent {
            let hold = if nudge.build_wait_since_epoch.is_some() {
                NudgeHold::BuildWait
            } else {
                NudgeHold::Debounced
            };
            self.background_children_tracker.record_intent(
                execution_id,
                BackgroundNudgeIntent {
                    proceed_outcome: StoredOutcome::decode(&nudge.proceed_outcome),
                    probe_text: nudge.probe_text,
                    fingerprint: nudge.fingerprint,
                    bound_pr_url: nudge.bound_pr_url,
                    activity_watermark: None,
                    hold,
                    recovery: true,
                },
            );
        }
        ControlFlow::Continue(())
    }
}
