//! Heads published by review-fix revisions, which the `single_review_pass`
//! experiment does not send back to automated pre-merge review.

use crate::*;

/// Every family member execution that pushed a review fix, with the heads it
/// recorded. A review fix is a revision minted by a pre-merge review; a
/// post-merge follow-up is not one. A head the run left where it found it was
/// not published by it, and reads as NULL. `?1` is the family root, `?2` the
/// pre-merge review provenance prefix and `?3` the post-merge one.
fn review_fix_runs_sql() -> String {
    let family = crate::review_badge::review_family_cte("?1", crate::review_badge::ReviewKey::Owner);
    format!(
        "{family},
         fix_runs(pr_head_after, contributed_head, finished_at, seq) AS (
             SELECT NULLIF(NULLIF(e.pr_head_after, ''), COALESCE(e.pr_head_before, '')),
                    NULLIF(NULLIF(e.revision_stop_contributed_head, ''), COALESCE(e.pr_head_before, '')),
                    e.finished_at, e.rowid
             FROM family f
             JOIN tasks t ON t.id = f.id
             JOIN work_executions e ON e.work_item_id = f.id
             WHERE f.root = ?1 AND t.kind = 'revision' AND e.kind = 'revision_implementation'
               AND substr(t.created_via, 1, length(?2)) = ?2
               AND substr(t.created_via, 1, length(?3)) != ?3
         )"
    )
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Whether a review-fix revision of `root`'s family published `head`.
    pub fn review_fix_published_head(&self, root: &str, head: &str) -> Result<bool> {
        let conn = self.connect()?;
        let sql = format!(
            "{} SELECT EXISTS(SELECT 1 FROM fix_runs WHERE ?4 IN (pr_head_after, contributed_head))",
            review_fix_runs_sql()
        );
        Ok(conn.query_row(
            &sql,
            params![
                root,
                CREATED_VIA_PR_REVIEW_PREFIX,
                CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
                head
            ],
            |row| row.get(0),
        )?)
    }

    /// The head of `root`'s newest review fix that finished after the family's
    /// newest completed review, if any. Under a single review pass it replaces
    /// the reviewed head as the baseline a later push is compared against, so a
    /// rebase on top of an unreviewed fix does not bring that fix back to review.
    pub fn unreviewed_review_fix_head(&self, root: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let sql = format!(
            "{} SELECT COALESCE(pr_head_after, contributed_head) FROM fix_runs
             WHERE COALESCE(pr_head_after, contributed_head) IS NOT NULL
               AND CAST(finished_at AS INTEGER) >= COALESCE((
                 SELECT MAX(CAST(v.created_at AS INTEGER))
                 FROM family f JOIN pr_review_verdicts v ON v.work_item_id = f.id
                 WHERE f.root = ?1 AND v.gate_outcome IN (?4, ?5, ?6)), 0)
             ORDER BY CAST(finished_at AS INTEGER) DESC, seq DESC LIMIT 1",
            review_fix_runs_sql()
        );
        Ok(conn
            .query_row(
                &sql,
                params![
                    root,
                    CREATED_VIA_PR_REVIEW_PREFIX,
                    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
                    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                    REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
                    REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED,
                ],
                |row| row.get(0),
            )
            .optional()?)
    }
}

#[cfg(test)]
#[path = "single_review_pass_tests.rs"]
mod tests;
