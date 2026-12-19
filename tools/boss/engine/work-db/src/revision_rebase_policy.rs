//! Shared derivation for when a `revision_implementation` run must rebase onto
//! the current base branch even if the PR is currently mergeable.
//!
//! Used by both `boss pr status` (live policy for `cube workspace local-rebase`)
//! and worker prompt composition so the prompt and publication policy never
//! disagree.

use crate::WorkDb;
use crate::queue_ci_evidence::queue_ci_verification_required;
use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CiRemediation};

/// Why a revision run requires rebasing onto current base even on a mergeable PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionRebaseRequirement {
    ConflictResolution,
    QueueCiVerification,
    MainRedResume,
}

impl RevisionRebaseRequirement {
    /// Human-readable justification reported by `cube workspace local-rebase`
    /// and expected in the PR body when publishing the rewrite.
    pub fn rewrite_reason(self) -> &'static str {
        match self {
            Self::ConflictResolution => "Rebased onto the default branch to resolve merge conflicts",
            Self::QueueCiVerification => "Rebased onto current main for merge-queue CI verification",
            Self::MainRedResume => "Rebased onto green main after main-red CI wait",
        }
    }
}

/// Derive rebase-required status from already-loaded revision context.
pub fn derive_revision_rebase_requirement(
    has_conflict_attempt: bool,
    ci_attempt: Option<&CiRemediation>,
    has_resolved_main_red_wait: bool,
) -> Option<RevisionRebaseRequirement> {
    if has_conflict_attempt {
        return Some(RevisionRebaseRequirement::ConflictResolution);
    }
    if ci_attempt.is_some_and(queue_ci_verification_required) {
        return Some(RevisionRebaseRequirement::QueueCiVerification);
    }
    if has_resolved_main_red_wait {
        return Some(RevisionRebaseRequirement::MainRedResume);
    }
    None
}

impl WorkDb {
    /// Derive whether a `revision_implementation` execution requires rebasing
    /// onto current base (conflict resolution, merge-queue CI verification, or
    /// resume after a main-red wait).
    pub fn revision_rebase_requirement(
        &self,
        created_via: Option<&str>,
        execution_id: &str,
    ) -> Option<RevisionRebaseRequirement> {
        let has_conflict_attempt = created_via
            .and_then(|cv| cv.strip_prefix(CREATED_VIA_MERGE_CONFLICT_PREFIX))
            .and_then(|id| self.get_conflict_resolution(id).ok().flatten())
            .is_some();
        let ci_attempt = created_via
            .and_then(|cv| cv.strip_prefix(CREATED_VIA_CI_FIX_PREFIX))
            .and_then(|id| self.get_ci_remediation(id).ok().flatten());
        let has_resolved_main_red_wait = self
            .resolved_main_red_wait_for_resume_execution(execution_id)
            .ok()
            .flatten()
            .is_some_and(|wait| wait.resolved_main_sha.is_some());
        derive_revision_rebase_requirement(has_conflict_attempt, ci_attempt.as_ref(), has_resolved_main_red_wait)
    }
}
