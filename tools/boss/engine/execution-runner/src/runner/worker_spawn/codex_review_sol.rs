//! Review-specific Sol routing; general worker Sol eligibility is unchanged.

use crate::feature_flags::{CODEX_REVIEW_SOL_EXPERIMENT, ExperimentArmSet};
use crate::work::WorkDb;
use boss_protocol::{ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchPhase, ReviewProfile};

pub(super) fn model_override(
    db: &WorkDb,
    member: &ReviewBatchMember,
    arms: &ExperimentArmSet,
) -> anyhow::Result<Option<&'static str>> {
    if !arms.is_treated(CODEX_REVIEW_SOL_EXPERIMENT)
        || member.requested_driver != "codex"
        || member.role != ReviewBatchMemberRole::CodexReviewer
    {
        return Ok(None);
    }
    let batch = db
        .review_batch(&member.batch_id)?
        .ok_or_else(|| anyhow::anyhow!("missing review batch {}", member.batch_id))?;
    Ok((batch.phase == ReviewBatchPhase::PreMerge
        && matches!(
            batch.classification.profile,
            ReviewProfile::Light | ReviewProfile::Standard
        ))
    .then_some(crate::driver::codex::SOL_MODEL))
}

#[cfg(test)]
mod tests;
