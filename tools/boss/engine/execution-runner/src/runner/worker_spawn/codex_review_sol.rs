//! Review-specific Sol routing; general worker Sol eligibility is unchanged.

use crate::feature_flags::{CODEX_REVIEW_SOL_EXPERIMENT, ExperimentArmSet};
use crate::work::{TreatmentApplications, WorkDb};
use boss_protocol::{ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchPhase, ReviewProfile};

pub(super) fn model_override(
    db: &WorkDb,
    member: &ReviewBatchMember,
    arms: &ExperimentArmSet,
    applications: &mut TreatmentApplications,
) -> anyhow::Result<Option<&'static str>> {
    if !arms.is_treated(CODEX_REVIEW_SOL_EXPERIMENT) {
        return Ok(None);
    }
    let reason = if member.role != ReviewBatchMemberRole::CodexReviewer {
        Some("review_role")
    } else if member.requested_driver != "codex" {
        Some("driver")
    } else {
        let batch = db
            .review_batch(&member.batch_id)?
            .ok_or_else(|| anyhow::anyhow!("missing review batch {}", member.batch_id))?;
        if batch.phase != ReviewBatchPhase::PreMerge {
            Some("review_phase")
        } else if !matches!(
            batch.classification.profile,
            ReviewProfile::Light | ReviewProfile::Standard
        ) {
            Some("review_profile")
        } else {
            None
        }
    };
    super::application::decision(
        applications,
        CODEX_REVIEW_SOL_EXPERIMENT,
        reason.is_none(),
        Some("model"),
        reason.unwrap_or_default(),
    );
    Ok(reason.is_none().then_some(crate::driver::codex::SOL_MODEL))
}

#[cfg(test)]
mod tests;
