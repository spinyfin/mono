//! The replies the validator refused from single-call review-guide attempts.
//!
//! A reply can be tens of kilobytes, so it is deliberately not part of
//! [`PrReviewGuideAttempt`] and is read only by the call that corrects it.

use crate::review_guide_jobs::PrReviewGuideAttemptStatus;
use crate::schema_init::table_has_column;
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261223_2215_review_guide_rejected_replies";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "pr_review_guide_attempts", "rejected_reply")? {
        conn.execute_batch("ALTER TABLE pr_review_guide_attempts ADD COLUMN rejected_reply TEXT")?;
    }
    Ok(())
}

impl WorkDb {
    /// Keep the latest reply the validator refused from this attempt.
    pub fn keep_pr_review_guide_rejected_reply(&self, attempt_id: &str, reply: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE pr_review_guide_attempts SET rejected_reply = ?2 WHERE id = ?1",
            params![attempt_id, reply],
        )?;
        Ok(())
    }

    /// The reply last refused from this attempt, if any.
    pub fn pr_review_guide_rejected_reply(&self, attempt_id: &str) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT rejected_reply FROM pr_review_guide_attempts WHERE id = ?1",
                [attempt_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// The reply an earlier attempt at the same comparison, with the same
    /// prompt version, was refused for. `None` once a later attempt has
    /// succeeded: there is then nothing left to correct.
    pub fn pr_review_guide_reply_to_correct(&self, attempt: &PrReviewGuideAttempt) -> Result<Option<String>> {
        let latest: Option<(String, Option<String>)> = self
            .connect()?
            .query_row(
                "SELECT status, rejected_reply FROM pr_review_guide_attempts
                 WHERE comparison_id = ?1 AND prompt_version = ?2 AND request_epoch < ?3
                   AND (status = ?4 OR rejected_reply IS NOT NULL)
                 ORDER BY request_epoch DESC LIMIT 1",
                params![
                    attempt.comparison_id,
                    attempt.prompt_version,
                    attempt.request_epoch,
                    PrReviewGuideAttemptStatus::Succeeded.as_str(),
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(latest
            .and_then(|(status, reply)| reply.filter(|_| status != PrReviewGuideAttemptStatus::Succeeded.as_str())))
    }

    /// `(root_task_id, canonical_pr_url)` of a guide series, to name the PR in
    /// logs.
    pub fn pr_review_guide_series_identity(&self, series_id: &str) -> Result<Option<(String, String)>> {
        self.connect()?
            .query_row(
                "SELECT root_task_id, canonical_pr_url FROM pr_review_guide_source_series WHERE id = ?1",
                [series_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }
}
