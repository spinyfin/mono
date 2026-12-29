//! Per-head evidence for a hold that did not advance. Publisher instances are
//! short lived, so deduplication is shared by the full and targeted passes.
use boss_observation_contracts::PrLifecycleProbe;
use boss_work_db::{CiContinuation, WorkDb};

use crate::{RequiredChecks, RequiredContexts};

pub(crate) struct HeadVerdict {
    pub verdict: RequiredChecks,
    pub reason: &'static str,
    pub required: Option<RequiredContexts>,
    pub target_head: Option<String>,
    pub error: Option<String>,
}

impl std::fmt::Debug for HeadVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadVerdict")
            .field("verdict", &self.verdict)
            .field("reason", &self.reason)
            .field("required", &self.required)
            .field("target_head", &self.target_head)
            .field("error", &self.error)
            .finish()
    }
}

impl HeadVerdict {
    pub fn new(verdict: RequiredChecks, reason: &'static str) -> Self {
        Self {
            verdict,
            reason,
            required: None,
            target_head: None,
            error: None,
        }
    }
}

/// A pass can be cancelled by its caller before the target-read timeout fires.
/// Preserve that reason rather than losing the only evidence of the read.
pub(crate) struct Evaluation<'a> {
    pub db: &'a WorkDb,
    pub row: &'a CiContinuation,
    pub probe: &'a PrLifecycleProbe,
    pub head: &'a str,
    pub finished: bool,
}

impl Drop for Evaluation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            held(
                self.db,
                self.row,
                Some(self.probe),
                self.head,
                "required_checks_evaluation_cancelled",
                &(),
            );
        }
    }
}

fn is_routine(reason: &str) -> bool {
    matches!(reason, "parked" | "merge_conflict") || reason.ends_with(":Pending") || reason.ends_with(":Failed")
}

pub(crate) fn held(
    db: &WorkDb,
    row: &CiContinuation,
    probe: Option<&PrLifecycleProbe>,
    head: &str,
    reason: &str,
    evidence: &impl std::fmt::Debug,
) {
    if !db.first_ci_continuation_diagnostic(&row.pr_url, head, reason) {
        return;
    }
    if is_routine(reason) {
        tracing::info!(
            pr_url = %row.pr_url,
            work_item_id = %row.work_item_id,
            delivering_item_id = %row.delivering_item_id,
            execution_id = %row.execution_id,
            head,
            accepted_head = %row.accepted_head,
            state = ?row.state,
            reason,
            ?evidence,
            node_id = ?probe.and_then(|p| p.node_id.as_deref()),
            is_draft = ?probe.and_then(|p| p.is_draft),
            lifecycle = ?probe.map(|p| &p.state),
            checks = ?probe.and_then(|p| p.ci_checks.as_ref()),
            "CI continuation held",
        );
    } else {
        tracing::warn!(
            pr_url = %row.pr_url,
            work_item_id = %row.work_item_id,
            delivering_item_id = %row.delivering_item_id,
            execution_id = %row.execution_id,
            head,
            accepted_head = %row.accepted_head,
            state = ?row.state,
            reason,
            ?evidence,
            node_id = ?probe.and_then(|p| p.node_id.as_deref()),
            is_draft = ?probe.and_then(|p| p.is_draft),
            lifecycle = ?probe.map(|p| &p.state),
            checks = ?probe.and_then(|p| p.ci_checks.as_ref()),
            "CI continuation held",
        );
    }
}
