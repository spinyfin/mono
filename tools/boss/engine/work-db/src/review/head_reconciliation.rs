//! Recover reviews missed by publication completion, including external pushes.

use crate::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Return the last review's execution and the cycle count when an observed
    /// head needs automatic review. Recorded skips and failed batches belong to
    /// their existing recovery policies; a poll must not override them.
    pub fn moved_head_review_candidate(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        revision_reviews: bool,
    ) -> Result<Option<(String, i64)>> {
        let conn = self.connect()?;
        let family = crate::review_badge::review_family_cte("?1", crate::review_badge::ReviewKey::Owner);
        let upkeep = crate::parking::upkeep_eligible_task_sql("root");
        let authorizes = crate::merge_request_review_policy::authorizes_head_review_sql("root.id", Some("?3"));
        let held = crate::ci_continuation::held_sql("root.id");
        let sql = format!(
            "{family}
             SELECT v.execution_id, root.review_cycle
             FROM tasks root JOIN pr_review_verdicts v ON v.id = (
                 SELECT latest.id FROM family f
                 JOIN pr_review_verdicts latest ON latest.work_item_id = f.id
                 WHERE f.root = root.id AND NULLIF(latest.head_sha, '') IS NOT NULL
                   AND (
                       latest.gate_outcome IN ('completed_clean', 'completed_with_findings',
                           'revision_creation_failed', 'stale_head')
                       OR ({authorizes} AND latest.gate_outcome IN ('skipped_cycle_cap',
                           'skipped_noop', 'skipped_noop_clean'))
                   )
                 ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1)
             WHERE root.id = ?1 AND root.pr_url = ?2 AND root.pr_head_sha = ?3
               AND ?3 != '' AND v.head_sha != ?3
               AND root.status IN ('active', 'in_review', 'blocked') AND {upkeep} AND NOT {held}
               AND NOT EXISTS (SELECT 1 FROM family f
                   JOIN pr_review_verdicts settled ON settled.work_item_id = f.id
                   WHERE f.root = root.id AND settled.head_sha = ?3
                     AND NOT ({authorizes} AND settled.gate_outcome = 'skipped_cycle_cap'))
               AND NOT EXISTS (SELECT 1 FROM pr_review_batches b
                   WHERE b.cycle_root_id = root.id AND b.phase = 'pre_merge'
                     AND (b.target_sha = ?3 OR b.status NOT IN ('completed', 'failed')))
               AND NOT EXISTS (SELECT 1 FROM family f JOIN work_executions e ON e.work_item_id = f.id
                   WHERE f.root = root.id AND e.kind IN ('chore_implementation', 'task_implementation',
                       'revision_implementation', 'ci_remediation', 'conflict_resolution', 'pr_review')
                     AND e.status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned'))
               AND NOT EXISTS (SELECT 1 FROM family f JOIN tasks pending ON pending.id = f.id
                   WHERE f.root = root.id AND pending.kind = 'revision'
                     AND pending.deleted_at IS NULL AND pending.status = 'todo')
               AND (?4 OR NOT EXISTS (SELECT 1 FROM family f
                   JOIN work_executions e ON e.work_item_id = f.id
                   WHERE f.root = root.id AND e.kind = 'revision_implementation' AND e.pr_head_after = ?3))"
        );
        Ok(conn
            .query_row(&sql, params![root, pr_url, head, revision_reviews], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?)
    }
}
