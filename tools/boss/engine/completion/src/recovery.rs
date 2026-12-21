//! Declaration versus recovery authority for PR-backed run completion.
//!
//! Discovering a PR (hook output, a branch lookup, a poller recheck, or a
//! repair sweep) is evidence about a deliverable. It is not evidence that a
//! live worker finished its run. Normal completion therefore belongs to the
//! worker's applied `run_done` declaration. Inference is reserved for
//! attributed recovery: a confirmed dead worker, a restart/outage
//! reconciliation that found no surviving worker, or the existing
//! unanswered-declaration backstop at a stable idle boundary.
//!
//! `pr_inference_recovery_only` (effective only under
//! `worker_terminal_protocol`) enforces that split at the final transition.
//! Turning it off restores the legacy inference decisions without weakening
//! the existing association, base, revision-contribution, or teardown guards.

use super::*;

/// Bounded origin for a recovery decision. These values are safe to use in
/// metric names and structured log fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySource {
    /// PR URL/state observed in the worker's hook stream.
    Hook,
    /// Branch-keyed `gh pr list --head` reconstruction from a Stop.
    ColdLookup,
    /// GitHub state/head probes of an already-bound PR at Stop.
    BoundPr,
    /// Durable worker PR proposal, verified against GitHub at Stop.
    Proposal,
    /// Periodic live-execution recheck (staged, proposal, cold, or metadata).
    Poller,
    /// Late terminal-execution recheck.
    LateSweep,
    /// Abandoned pushed-branch PR recovery.
    AbandonedBranch,
    /// Binding-only repair of a suspect or missing association.
    BindingRepair,
    /// The existing stable-idle, unanswered-declaration backstop.
    UndeclaredBackstop,
}

impl RecoverySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::ColdLookup => "cold_lookup",
            Self::BoundPr => "bound_pr",
            Self::Proposal => "proposal",
            Self::Poller => "poller",
            Self::LateSweep => "late_sweep",
            Self::AbandonedBranch => "abandoned_branch",
            Self::BindingRepair => "binding_repair",
            Self::UndeclaredBackstop => "undeclared_backstop",
        }
    }

    /// Map the existing finalize source strings onto the bounded recovery
    /// vocabulary. Explicit recheck-late callers pass their own source.
    pub(crate) fn from_finalize_source(source: &str) -> Self {
        match source {
            "run_undeclared_pr" => Self::UndeclaredBackstop,
            "pr_recheck_late" => Self::LateSweep,
            "pr_recheck"
            | "pr_recheck_staged"
            | "pr_recheck_sha_delta"
            | "pr_recheck_proposal"
            | "pr_recheck_metadata" => Self::Poller,
            "stop" => Self::ColdLookup,
            "stop_staged" | "stop_driver_fallback" => Self::Hook,
            "stop_proposal" => Self::Proposal,
            _ if source.starts_with("stop") || source == "metadata_only_fix" => Self::BoundPr,
            _ => Self::ColdLookup,
        }
    }
}

/// Why recovery was authorized or deferred. Deliberately bounded so it can
/// be used as a metric-name component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryReason {
    WorkerGone,
    WorkerActive,
    WorkerLivenessUnknown,
    WorkerWait,
    OperatorHold,
    ToolInFlight,
    LiveDescendants,
    UnansweredDeclaration,
    BindingRepair,
    PrDiscovered,
    /// An applied `run_done` outcome that is not a successful delivery.
    NonDeliveryDeclaration,
    /// The declaration row could not be read. Fail closed rather than
    /// treating the run as undeclared.
    StorageUnavailable,
}

impl RecoveryReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkerGone => "worker_gone",
            Self::WorkerActive => "worker_active",
            Self::WorkerLivenessUnknown => "worker_liveness_unknown",
            Self::WorkerWait => "worker_wait",
            Self::OperatorHold => "operator_hold",
            Self::ToolInFlight => "tool_in_flight",
            Self::LiveDescendants => "live_descendants",
            Self::UnansweredDeclaration => "unanswered_declaration",
            Self::BindingRepair => "binding_repair",
            Self::PrDiscovered => "pr_discovered",
            Self::NonDeliveryDeclaration => "non_delivery_declaration",
            Self::StorageUnavailable => "storage_unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryOutcome {
    Attempted,
    Deferred,
    Completed,
}

impl RecoveryOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Attempted => "attempted",
            Self::Deferred => "deferred",
            Self::Completed => "completed",
        }
    }
}

/// Who may authorize a PR-backed terminal transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionAuthority {
    /// `pr_inference_recovery_only` is off: retain the previous decisions.
    LegacyInference,
    /// An applied `run_done` outcome that may carry a PR transition.
    WorkerDeclaration,
    /// Inference is acting as an exceptional, attributed recovery.
    Recovery {
        source: RecoverySource,
        reason: RecoveryReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryWorkerLiveness {
    Alive,
    Dead,
    Unknown,
}

/// Restart-robust liveness supplied by the engine host. Completion must not
/// infer death from a missing in-memory slot: `Unknown` is never permission
/// to complete.
pub trait RecoveryLivenessProbe: Send + Sync {
    fn recovery_liveness(&self, execution_id: &str) -> RecoveryWorkerLiveness;
}

/// Conservative default for tests and for hosts that have not wired a
/// durable liveness probe.
pub struct UnknownRecoveryLiveness;

impl RecoveryLivenessProbe for UnknownRecoveryLiveness {
    fn recovery_liveness(&self, _execution_id: &str) -> RecoveryWorkerLiveness {
        RecoveryWorkerLiveness::Unknown
    }
}

/// Test adapter: a configured live-state registry is authoritative within
/// the fixture. Production uses the host's combined live-registry +
/// durable-pid probe.
#[cfg(test)]
pub(crate) struct LiveRegistryRecoveryLiveness {
    states: Arc<crate::live_worker_state::LiveWorkerStateRegistry>,
}

#[cfg(test)]
impl LiveRegistryRecoveryLiveness {
    pub(crate) fn new(states: Arc<crate::live_worker_state::LiveWorkerStateRegistry>) -> Self {
        Self { states }
    }
}

#[cfg(test)]
impl RecoveryLivenessProbe for LiveRegistryRecoveryLiveness {
    fn recovery_liveness(&self, execution_id: &str) -> RecoveryWorkerLiveness {
        if self.states.is_run_live(execution_id) {
            RecoveryWorkerLiveness::Alive
        } else {
            RecoveryWorkerLiveness::Dead
        }
    }
}

pub(crate) fn observe(metrics: &Registry, source: RecoverySource, reason: RecoveryReason, outcome: RecoveryOutcome) {
    let name = format!(
        "completion_recovery.{}.{}.{}",
        source.as_str(),
        reason.as_str(),
        outcome.as_str()
    );
    let description = format!(
        "PR-inference recovery outcome: source={}, reason={}, outcome={}.",
        source.as_str(),
        reason.as_str(),
        outcome.as_str()
    );
    metrics.counter_inc_by_dynamic(&name, &description, 1);
}

/// Record PR evidence observed by a hook/collector. Discovery is an
/// attempt only; it becomes a completed recovery solely when the
/// final-transition gate authorizes it.
pub fn record_discovery(metrics: &boss_metrics::Registry, source: RecoverySource, execution_id: &str, pr_url: &str) {
    observe(
        metrics,
        source,
        RecoveryReason::PrDiscovered,
        RecoveryOutcome::Attempted,
    );
    tracing::info!(
        execution_id,
        pr_url,
        recovery_source = source.as_str(),
        recovery_reason = RecoveryReason::PrDiscovered.as_str(),
        recovery_outcome = "attempted",
        "pr inference recovery: PR discovery retained as evidence, not completion authority",
    );
}

/// Record a binding repair performed by a sweep. Binding repair has no
/// terminal authority: it may restore the association, but never completes a
/// run. Kept here so every inference/repair caller logs the same bounded
/// source and reason vocabulary.
pub fn record_binding_repair(
    metrics: &boss_metrics::Registry,
    source: RecoverySource,
    execution_id: &str,
    work_item_id: &str,
    pr_url: &str,
) {
    observe(
        metrics,
        source,
        RecoveryReason::BindingRepair,
        RecoveryOutcome::Attempted,
    );
    observe(
        metrics,
        source,
        RecoveryReason::BindingRepair,
        RecoveryOutcome::Completed,
    );
    tracing::info!(
        execution_id,
        work_item_id,
        pr_url,
        recovery_source = source.as_str(),
        recovery_reason = RecoveryReason::BindingRepair.as_str(),
        recovery_outcome = "completed",
        recovery_effect = "binding_only",
        "pr inference recovery: binding repaired without completing the run",
    );
}

/// Record a discovery that was retained as evidence but did not authorize a
/// terminal transition.
pub(crate) fn record_deferred(
    metrics: &Registry,
    source: RecoverySource,
    reason: RecoveryReason,
    execution_id: &str,
    pr_url: &str,
) {
    observe(metrics, source, reason, RecoveryOutcome::Attempted);
    observe(metrics, source, reason, RecoveryOutcome::Deferred);
    tracing::info!(
        execution_id,
        pr_url,
        recovery_source = source.as_str(),
        recovery_reason = reason.as_str(),
        recovery_outcome = "deferred",
        "pr inference recovery: terminal transition deferred; a worker declaration remains required",
    );
}

impl WorkerCompletionHandler {
    fn inference_recovery_only(&self) -> bool {
        self.feature_flags.worker_terminal_policy().inference_recovery_only
    }

    fn run_done_outcome(&self, execution_id: &str) -> anyhow::Result<Option<boss_protocol::RunDoneOutcome>> {
        self.work_db.execution_run_done_outcome(execution_id)
    }

    /// Outcomes that may authorize a PR-backed terminal transition.
    ///
    /// `delivered` always may. A revision that declared `no-changes-needed`
    /// may still be reclassified onto a new published head (the contribution
    /// gate keeps that path). Blocked, waiting-prerequisites, and a primary
    /// no-changes-needed are answers that the run is not a successful
    /// delivery, so they must not skip holds and liveness.
    fn declaration_authorizes_pr_transition(
        execution: &crate::work::WorkExecution,
        outcome: boss_protocol::RunDoneOutcome,
    ) -> bool {
        match outcome {
            boss_protocol::RunDoneOutcome::Delivered => true,
            boss_protocol::RunDoneOutcome::NoChangesNeeded
                if execution.kind == ExecutionKind::RevisionImplementation =>
            {
                true
            }
            _ => false,
        }
    }

    fn recovery_liveness(&self, execution_id: &str) -> RecoveryWorkerLiveness {
        self.recovery_liveness.recovery_liveness(execution_id)
    }

    /// Resolve declaration versus recovery authority immediately before a
    /// terminal transition. Callers must already have run association,
    /// base, revision-contribution and lifecycle validation.
    pub(crate) fn completion_authority(
        &self,
        execution: &crate::work::WorkExecution,
        source: RecoverySource,
        eligible: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<CompletionAuthority, RecoveryReason> {
        if !self.inference_recovery_only() {
            return Ok(CompletionAuthority::LegacyInference);
        }
        match self.run_done_outcome(&execution.id) {
            Ok(Some(outcome)) => {
                if Self::declaration_authorizes_pr_transition(execution, outcome) {
                    return Ok(CompletionAuthority::WorkerDeclaration);
                }
                return Err(RecoveryReason::NonDeliveryDeclaration);
            }
            Ok(None) => {}
            Err(_) => return Err(RecoveryReason::StorageUnavailable),
        }
        // Even a dead worker's outstanding operator/worker signals protect
        // its row. These are the same checks the undeclared-close backstop
        // uses; recovery must not race past them.
        if self.hold_registry.get(&execution.id).is_some() {
            return Err(RecoveryReason::OperatorHold);
        }
        if !self
            .active_completion_wait(&execution.id)
            .is_ok_and(|wait| wait.is_none())
            || !self
                .try_unresolved_worker_signal_reason(execution)
                .is_ok_and(|signal| signal.is_none())
        {
            return Err(RecoveryReason::WorkerWait);
        }
        if self
            .live_worker_states
            .as_ref()
            .and_then(|states| states.declaration_activity_for_run(&execution.id))
            .is_some_and(|activity| activity.tool_in_flight)
        {
            return Err(RecoveryReason::ToolInFlight);
        }
        if !self
            .background_activity_probe
            .live_delegated_descendant_count(&execution.id)
            .is_ok_and(|count| count == 0)
        {
            return Err(RecoveryReason::LiveDescendants);
        }
        if source == RecoverySource::UndeclaredBackstop {
            // `close_recorded_pr_after_unanswered_asks` is the only caller
            // that supplies this source. It must also supply the stable-idle
            // revalidation closure; without it this authority is never
            // granted, so a future caller cannot turn the backstop into an
            // unchecked inference path.
            let Some(check) = eligible else {
                return Err(RecoveryReason::WorkerActive);
            };
            if !check() {
                return Err(RecoveryReason::WorkerActive);
            }
            return Ok(CompletionAuthority::Recovery {
                source,
                reason: RecoveryReason::UnansweredDeclaration,
            });
        }

        let liveness = self.recovery_liveness(&execution.id);
        let reason = match liveness {
            RecoveryWorkerLiveness::Alive => return Err(RecoveryReason::WorkerActive),
            RecoveryWorkerLiveness::Unknown => return Err(RecoveryReason::WorkerLivenessUnknown),
            RecoveryWorkerLiveness::Dead => RecoveryReason::WorkerGone,
        };
        Ok(CompletionAuthority::Recovery { source, reason })
    }

    /// Enforce [`Self::completion_authority`] at the final transition. On a
    /// deferral, route the run into the existing declaration backstop rather
    /// than manufacturing a successful completion.
    pub(crate) async fn enforce_completion_authority(
        &self,
        execution: &crate::work::WorkExecution,
        pr_url: &str,
        source: RecoverySource,
        eligible: Option<&(dyn Fn() -> bool + Send + Sync)>,
        at_stop: bool,
        count_attempt: bool,
    ) -> Result<Option<CompletionAuthority>, StopOutcome> {
        match self.completion_authority(execution, source, eligible) {
            Ok(authority) => {
                if count_attempt && let CompletionAuthority::Recovery { source, reason } = authority {
                    observe(&self.metrics, source, reason, RecoveryOutcome::Attempted);
                }
                Ok(Some(authority))
            }
            Err(RecoveryReason::StorageUnavailable) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    pr_url,
                    "pr completion: run_done declaration lookup failed; refusing completion"
                );
                Err(StopOutcome::DbError)
            }
            Err(reason) => {
                record_deferred(&self.metrics, source, reason, &execution.id, pr_url);
                // The declaration backstop already owns this attempt. A wait
                // or resumed activity during its reads is retryable; re-entering
                // the backstop here can restart its ask/park decision recursively.
                if source == RecoverySource::UndeclaredBackstop {
                    return Err(Self::undeclared_close_deferred());
                }
                let outcome = on_heap(|| self.await_run_done_declaration(execution, pr_url, at_stop)).await;
                Err(outcome)
            }
        }
    }

    pub(crate) fn record_recovery_completed(
        &self,
        authority: Option<CompletionAuthority>,
        execution_id: &str,
        pr_url: &str,
    ) {
        let Some(CompletionAuthority::Recovery { source, reason }) = authority else {
            return;
        };
        observe(&self.metrics, source, reason, RecoveryOutcome::Completed);
        tracing::info!(
            execution_id,
            pr_url,
            recovery_source = source.as_str(),
            recovery_reason = reason.as_str(),
            recovery_outcome = "completed",
            "pr inference recovery: completed terminal transition without a worker declaration",
        );
    }

    /// Late PR sweeps and repair sweeps restore an association only. Count
    /// the repair outcome without ever treating it as run completion.
    pub(crate) fn record_binding_repair_transition(
        &self,
        source: RecoverySource,
        execution_id: &str,
        work_item_id: &str,
        pr_url: &str,
    ) {
        record_binding_repair(&self.metrics, source, execution_id, work_item_id, pr_url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_discovery_counts_an_attempt_without_completing() {
        let metrics = boss_metrics::Registry::new();
        record_discovery(&metrics, RecoverySource::Hook, "exec-1", "https://example/pr/1");

        assert_eq!(
            metrics.counter_value("completion_recovery.hook.pr_discovered.attempted"),
            Some(1)
        );
        assert_eq!(
            metrics.counter_value("completion_recovery.hook.pr_discovered.completed"),
            None
        );
    }

    #[test]
    fn binding_repair_counts_attempt_and_completion_without_run_completion() {
        let metrics = boss_metrics::Registry::new();
        record_binding_repair(
            &metrics,
            RecoverySource::BindingRepair,
            "exec-1",
            "task-1",
            "https://example/pr/1",
        );

        assert_eq!(
            metrics.counter_value("completion_recovery.binding_repair.binding_repair.attempted"),
            Some(1)
        );
        assert_eq!(
            metrics.counter_value("completion_recovery.binding_repair.binding_repair.completed"),
            Some(1)
        );
        assert_eq!(
            metrics.counter_value("completion_recovery.binding_repair.binding_repair.deferred"),
            None
        );
    }
}
