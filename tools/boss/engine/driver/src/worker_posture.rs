//! Which [`WorkerKind`] posture an execution runs with, and whether drivers
//! must declare support for the restricted ones to be eligible.
//!
//! A driver that can only launch [`WorkerKind::Standard`] coding workers
//! omits [`crate::Capability::RestrictedWorkerPostures`];
//! [`crate::KindRequirements::for_kind`] then refuses it for every execution
//! kind whose posture is anything else, so allocation never picks a driver
//! whose launch configuration would reject the run.

use std::sync::atomic::{AtomicBool, Ordering};

use boss_protocol::ExecutionKind;

use crate::WorkerKind;

/// The posture an execution of `kind` launches with. Every spawn path and the
/// capability gate derive it from here.
pub fn worker_kind_for_execution(kind: &ExecutionKind) -> WorkerKind {
    match kind {
        ExecutionKind::PrReview => WorkerKind::Reviewer,
        ExecutionKind::AutomationTriage => WorkerKind::Triage,
        ExecutionKind::AnswerAgent => WorkerKind::AnswerAgent,
        ExecutionKind::PrReviewGuide => WorkerKind::ReviewGuide,
        ExecutionKind::Progression => WorkerKind::Progression,
        ExecutionKind::ChoreImplementation
        | ExecutionKind::CiRemediation
        | ExecutionKind::ConflictResolution
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::ProductDesign
        | ExecutionKind::ProjectDesign
        | ExecutionKind::RevisionImplementation
        | ExecutionKind::TaskImplementation => WorkerKind::Standard,
    }
}

// Process-wide mirror of the `restricted_posture_driver_gate` engine flag:
// eligibility is also answered by callers that hold no database connection or
// flag store.
static RESTRICTED_POSTURE_GATE_ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether a restricted posture requires
/// [`crate::Capability::RestrictedWorkerPostures`].
pub fn restricted_posture_gate_enabled() -> bool {
    crate::test_support::RESTRICTED_POSTURE_GATE_OVERRIDE
        .with(std::cell::Cell::get)
        .unwrap_or_else(|| RESTRICTED_POSTURE_GATE_ENABLED.load(Ordering::Acquire))
}

/// Mirror the live `restricted_posture_driver_gate` engine feature flag.
pub fn set_restricted_posture_gate_enabled(enabled: bool) {
    let scoped = crate::test_support::RESTRICTED_POSTURE_GATE_OVERRIDE.with(|value| {
        if value.get().is_some() {
            value.set(Some(enabled));
            true
        } else {
            false
        }
    });
    if !scoped {
        RESTRICTED_POSTURE_GATE_ENABLED.store(enabled, Ordering::Release);
    }
}
