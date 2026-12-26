//! The bound on the run-done backstop's wait for a turn boundary.
//!
//! [`crate::run_done_backstop::decide`] asks an undeclared run only at a
//! driver-reported Stop with no tool in flight. When the driver never reports
//! that boundary the question is held forever, and so is the worker slot: the
//! stale-worker sweep and the hung diagnostic both read an in-flight tool as
//! healthy, so nothing else raises a signal either. `agy` reaches this state
//! routinely: a command that outlives the tool's wait becomes a background
//! task, its `PreToolUse` stays unbalanced until it exits, and the parent's
//! `Stop{fullyIdle:false}` is (correctly) not a boundary.
//!
//! With `run_done_stuck_run_backstop` on, once the driver has sent no hook for
//! [`crate::run_done_backstop::STUCK_RUN_HORIZON_SECS`] the engine stops
//! waiting and asks anyway, through a non-interrupting write the pane posture
//! guard admits. The ask is a normal breaker strike on the declaration
//! fingerprint. If nothing comes back from the driver within
//! [`NUDGE_DELIVERY_DEADLINE`], or the breaker trips, the run parks for human
//! direction with the `run_undeclared` stamp and attention. It never closes a
//! run without an observed boundary and never infers completion: the
//! declaration remains the only way a run finishes on its own.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use super::*;
use crate::nudge_breaker::NUDGE_DELIVERY_DEADLINE;

/// Runtime kill switch; off restores the unbounded wait for a Stop.
pub(crate) const STUCK_RUN_BACKSTOP_FLAG: &str = "run_done_stuck_run_backstop";

/// A completion question asked without a turn boundary, keyed to the
/// silent stretch it was asked in.
#[derive(Clone, Copy, Debug)]
struct StuckAsk {
    /// The last driver activity when the question was asked. A different
    /// value later means the driver did something since, so this ask no
    /// longer describes the current silence.
    activity_at: i64,
    asked_at: Instant,
    /// Whether the queuer accepted the question for delivery.
    queued: bool,
}

/// Per-execution record of the outstanding no-boundary ask.
#[derive(Debug, Default)]
pub(crate) struct StuckAskLedger {
    asks: Mutex<HashMap<String, StuckAsk>>,
}

impl StuckAskLedger {
    fn current(&self, execution_id: &str, activity_at: i64) -> Option<StuckAsk> {
        self.asks
            .lock()
            .expect("StuckAskLedger mutex poisoned")
            .get(execution_id)
            .copied()
            .filter(|ask| ask.activity_at == activity_at)
    }

    fn record(&self, execution_id: &str, ask: StuckAsk) {
        self.asks
            .lock()
            .expect("StuckAskLedger mutex poisoned")
            .insert(execution_id.to_owned(), ask);
    }

    pub(crate) fn forget(&self, execution_id: &str) {
        self.asks
            .lock()
            .expect("StuckAskLedger mutex poisoned")
            .remove(execution_id);
    }
}

impl WorkerCompletionHandler {
    /// How long the driver has been silent, once that reaches the stuck-run
    /// bound and the kill switch is on.
    pub(super) fn stuck_run_silence_secs(
        &self,
        last_activity_epoch: Option<i64>,
        now_epoch_secs: i64,
        tool_in_flight: bool,
    ) -> Option<i64> {
        if !self.feature_flags.is_enabled(STUCK_RUN_BACKSTOP_FLAG) {
            return None;
        }
        if !tool_in_flight {
            let silent = now_epoch_secs.saturating_sub(last_activity_epoch?);
            // Ask and settle delivery before the stale sweep's 30-minute reap.
            return (silent >= crate::run_done_backstop::DEFAULT_DECLARATION_HORIZON_SECS).then_some(silent);
        }
        crate::run_done_backstop::stuck_silence_secs(last_activity_epoch, now_epoch_secs)
    }

    /// Ask an undeclared run whose driver went silent without a boundary the
    /// engine could observe, or park it visibly when an earlier ask in the
    /// same silent stretch went unanswered.
    pub(super) async fn ask_stuck_run_without_boundary(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: &str,
        silent_secs: i64,
        activity_at: i64,
    ) -> StopOutcome {
        // The same explicit suppressions every auto-nudge honours. A declared
        // wait was already handled by the caller.
        if let Some(record) = self.hold_registry.get(&execution.id) {
            self.stuck_asks.forget(&execution.id);
            self.probe_queuer
                .clear_pending_declaration_probes(&execution.id, "worker held");
            return StopOutcome::Held { reason: record.reason };
        }
        if let Some(reason) = self.unresolved_worker_signal_reason(execution) {
            self.stuck_asks.forget(&execution.id);
            self.probe_queuer
                .clear_pending_declaration_probes(&execution.id, "worker escalation pending");
            return StopOutcome::EscalationPending { reason };
        }
        if let Some(reason) = self.awaiting_project_plan_decision_reason(execution) {
            self.stuck_asks.forget(&execution.id);
            self.probe_queuer
                .clear_pending_declaration_probes(&execution.id, "awaiting project-plan decision");
            return StopOutcome::EscalationPending { reason };
        }
        let now = (self.now_fn)();
        if let Some(ask) = self.stuck_asks.current(&execution.id, activity_at) {
            let waited = now.saturating_duration_since(ask.asked_at);
            if waited < NUDGE_DELIVERY_DEADLINE && ask.queued {
                self.probe_queuer.retry_probe_without_turn_boundary(&execution.id);
            }
            if waited < NUDGE_DELIVERY_DEADLINE && ask.queued {
                return StopOutcome::AwaitingRunDoneDeclaration {
                    reason: format!(
                        "asked {}s ago without an observed turn boundary; waiting for the worker",
                        waited.as_secs()
                    ),
                };
            }
            if waited >= NUDGE_DELIVERY_DEADLINE {
                let delivered =
                    ask.queued && matches!(self.probe_queuer.nudge_delivery(&execution.id), NudgeDelivery::Settled);
                if ask.queued && !delivered {
                    self.nudge_breaker.revert_undelivered(&execution.id);
                }
                let what = if delivered {
                    format!(
                        "The engine asked it to run `boss propose done` without waiting for a Stop, and the \
                     driver sent nothing back in the {}s after the question.",
                        waited.as_secs()
                    )
                } else {
                    format!(
                        "The engine could not deliver the completion question: the question was refused or its pane write \
                     was never confirmed, and {}s later nothing had changed.",
                        waited.as_secs()
                    )
                };
                return self
                    .park_stuck_undeclared_run(execution, bound_pr_url, silent_secs, &what)
                    .await;
            }
        }
        let fingerprint = format!("run_done_undeclared:{}", execution.id);
        match self
            .nudge_breaker
            .record(&execution.id, &fingerprint, self.max_unproductive_nudges, now)
        {
            NudgeDecision::Proceed { count } => {
                let queued = self
                    .probe_queuer
                    .queue_probe_without_turn_boundary(&execution.id, crate::run_done_backstop::PROBE_DECLARE_DONE);
                if !queued {
                    self.nudge_breaker.revert_undelivered(&execution.id);
                }
                let asked_at = if queued {
                    now
                } else {
                    self.stuck_asks
                        .current(&execution.id, activity_at)
                        .map_or(now, |ask| ask.asked_at)
                };
                self.stuck_asks.record(
                    &execution.id,
                    StuckAsk {
                        activity_at,
                        asked_at,
                        queued,
                    },
                );
                if queued {
                    RUN_DONE_BACKSTOP_ASKED_WITHOUT_STOP.inc(&self.metrics);
                }
                tracing::warn!(
                    execution_id = %execution.id,
                    bound_pr_url,
                    silent_secs,
                    nudge_count = count,
                    queued,
                    kind = %execution.kind,
                    "run_done backstop: the driver has sent no hook for the stuck-run bound and never \
                     reported a turn boundary; asking for a declaration without waiting for a Stop",
                );
                StopOutcome::AwaitingRunDoneDeclaration {
                    reason: if queued {
                        format!("asked for a declaration after {silent_secs}s of driver silence with no Stop")
                    } else {
                        "completion queue busy; retrying within the delivery deadline".to_owned()
                    },
                }
            }
            NudgeDecision::TooSoon { .. } => StopOutcome::AwaitingRunDoneDeclaration {
                reason: "a completion question was just asked; waiting before asking again".to_owned(),
            },
            NudgeDecision::Trip { count } => {
                let what = format!(
                    "The engine asked {count} time(s) for `boss propose done` and got no declaration; the \
                     driver has not reported a turn boundary since."
                );
                self.park_stuck_undeclared_run(execution, bound_pr_url, silent_secs, &what)
                    .await
            }
        }
    }

    /// Park a run whose driver went silent without declaring, keeping its
    /// lease and pane, and make the reason visible. Closing it into review
    /// would need an observed idle boundary, which is exactly what is missing.
    async fn park_stuck_undeclared_run(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: &str,
        silent_secs: i64,
        what_happened: &str,
    ) -> StopOutcome {
        self.stuck_asks.forget(&execution.id);
        self.probe_queuer
            .clear_pending_declaration_probes(&execution.id, "undeclared run parked");
        let reason = format!(
            "Worker sent no hook for {silent_secs}s without declaring completion or reporting a turn boundary; \
             awaiting human direction"
        );
        if let Err(err) = self.work_db.set_execution_awaiting_human(&execution.id, true) {
            tracing::error!(execution_id = %execution.id, ?err, "run_done backstop: could not park a stuck run");
            return StopOutcome::DbError;
        }
        self.publisher
            .publish(
                &execution.id,
                &execution.work_item_id,
                "waiting_human",
                "run_undeclared_parked",
            )
            .await;
        tracing::warn!(
            execution_id = %execution.id,
            bound_pr_url,
            silent_secs,
            what_happened,
            "run_done backstop: parked a silent run that never declared itself done",
        );
        let explanation = format!(
            "The worker's driver sent no hook for {silent_secs}s and never reported a turn boundary the \
             engine could observe, so the normal completion question (asked only at a Stop) could not \
             fire. {what_happened}"
        );
        self.record_run_undeclared_park(
            execution,
            crate::run_done_gate::UndeclaredPark {
                bound_pr_url,
                waited_secs: silent_secs,
                title: "Worker went silent without declaring itself done",
                explanation: &explanation,
            },
        )
        .await;
        StopOutcome::RunUndeclaredParked {
            reason,
            waited_secs: silent_secs,
        }
    }
}
