//! Transactional projection of the standing-request review-admission kill switch.
use crate::*;

const KEY: &str = "merge_review_standing_request_readmission";

/// SQL boolean: whether the deferred-admission sweep may admit a fresh
/// pre-merge review for an active standing merge request's unreviewed head.
/// Missing metadata keeps the default-on kill switch enabled.
pub(crate) const ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_review_standing_request_readmission'), 1)";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime flag at boot and whenever its override changes.
    pub fn set_merge_review_standing_request_readmission(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![KEY, if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }
}
