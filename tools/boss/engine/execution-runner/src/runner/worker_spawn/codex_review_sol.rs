//! Review-specific Sol routing; general worker Sol eligibility is unchanged.

use crate::work::WorkDb;
use boss_protocol::{ReviewBatchMember, ReviewBatchMemberRole};

pub(super) fn model_override(db: &WorkDb, member: &ReviewBatchMember) -> anyhow::Result<Option<&'static str>> {
    if member.role != ReviewBatchMemberRole::CodexReviewer
        || member.requested_driver != boss_protocol::DRIVER_SLUG_CODEX
    {
        return Ok(None);
    }
    let batch = db
        .review_batch(&member.batch_id)?
        .ok_or_else(|| anyhow::anyhow!("missing review batch {}", member.batch_id))?;
    Ok(crate::effort::sol::review_member_model(
        &member.requested_driver,
        batch.phase,
        batch.classification.profile,
    ))
}

#[cfg(test)]
mod tests;
