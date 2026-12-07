//! Review-specific Sol routing; general worker Sol eligibility is unchanged.

use crate::work::WorkDb;
use boss_protocol::{ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchPhase, ReviewProfile};

pub(super) fn model_override(db: &WorkDb, member: &ReviewBatchMember) -> anyhow::Result<Option<&'static str>> {
    if member.role != ReviewBatchMemberRole::CodexReviewer || member.requested_driver != "codex" {
        return Ok(None);
    }
    let batch = db
        .review_batch(&member.batch_id)?
        .ok_or_else(|| anyhow::anyhow!("missing review batch {}", member.batch_id))?;
    let eligible = batch.phase == ReviewBatchPhase::PreMerge
        && matches!(
            batch.classification.profile,
            ReviewProfile::Light | ReviewProfile::Standard
        );
    Ok(eligible.then_some(crate::driver::codex::SOL_MODEL))
}

#[cfg(test)]
mod tests;
