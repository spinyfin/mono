use super::*;

/// One row from [`WorkDb::list_queued_merge_queue_members`]: a task
/// currently sitting in GitHub's merge queue, keyed with its raw
/// `merge_queue_detail` JSON blob so the caller can re-derive a canonical
/// ordering across every member.
#[derive(Debug, Clone)]
pub struct QueuedMergeQueueMember {
    pub task_id: String,
    pub merge_queue_detail: Option<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Every task in `product_id` currently in GitHub's merge queue
    /// (`merge_queue_state = 'queued'`). Used by the merge poller's
    /// whole-queue renumbering pass (`merge_poller::renumber_merge_queue`)
    /// to recompute every member's displayed position whenever any one of
    /// them enters, exits, fails, or reorders — rather than leaving
    /// siblings with a stale (possibly now-duplicate or now-missing)
    /// position until their own next individual probe.
    pub fn list_queued_merge_queue_members(&self, product_id: &str) -> Result<Vec<QueuedMergeQueueMember>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, merge_queue_detail
             FROM tasks
             WHERE product_id = ?1
               AND merge_queue_state = 'queued'
               AND status NOT IN ('done', 'archived')
               AND deleted_at IS NULL",
        )?;
        let rows = stmt.query_map(params![product_id], |row| {
            Ok(QueuedMergeQueueMember {
                task_id: row.get(0)?,
                merge_queue_detail: row.get(1)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Live work items whose durable merge-queue projection is set (queued,
    /// auto-merge armed, or resolving a queue conflict). The merge poller
    /// probes these PRs in full every pass, including after an engine restart
    /// when in-memory queue memory is empty.
    ///
    /// Cost follows the live queue, not the history of `tasks`: the partial
    /// index `tasks_merge_queue_live_idx` holds only those rows.
    pub fn list_work_item_ids_in_merge_queue(&self) -> Result<HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM tasks INDEXED BY tasks_merge_queue_live_idx
              WHERE merge_queue_state IS NOT NULL
                AND status NOT IN ('done', 'archived')
                AND deleted_at IS NULL",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(collect_rows(rows)?.into_iter().collect())
    }

    /// Overwrite `merge_queue_detail` for one task after a whole-queue
    /// renumbering pass recomputed its canonical position. Guarded by
    /// `merge_queue_state = 'queued'` so a row that exited the queue
    /// between [`list_queued_merge_queue_members`](Self::list_queued_merge_queue_members)'s
    /// read and this write is left untouched — it will simply no longer
    /// appear in the next renumbering pass's member list either. Returns
    /// `true` when a row was actually updated (so the caller knows to emit
    /// a change event), `false` when the stored value already matched or
    /// the row is no longer a live queue member.
    pub fn update_task_merge_queue_detail(&self, task_id: &str, merge_queue_detail: &str) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE tasks
             SET merge_queue_detail = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND merge_queue_state = 'queued'
               AND COALESCE(merge_queue_detail, '') != ?2",
            params![task_id, merge_queue_detail],
        )?;
        Ok(changed > 0)
    }

    /// Update `merge_queue_detail` for a live task without modifying
    /// `merge_queue_state` and without requiring `merge_queue_state = 'queued'`.
    /// Used when attaching or refreshing `queue_url` on a locally-pending merge
    /// request (whose `merge_queue_state` is `NULL`) or on a queued/armed row.
    pub fn update_task_pending_merge_queue_detail(&self, task_id: &str, merge_queue_detail: &str) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE tasks
             SET merge_queue_detail = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived')
               AND COALESCE(merge_queue_detail, '') != ?2",
            params![task_id, merge_queue_detail],
        )?;
        Ok(changed > 0)
    }

    /// Cache the derived GitHub merge-queue URL (`https://github.com/<owner>/<repo>/queue/<base>`)
    /// observed for `work_item_id` (and as a fallback for `product_id`) so
    /// optimistic merge writes and locally-waiting merge intents can include
    /// `queue_url` immediately before the next PR poll completes.
    pub fn record_github_queue_url(&self, product_id: &str, work_item_id: &str, queue_url: &str) -> Result<()> {
        let url = queue_url.trim();
        if url.is_empty() {
            return Ok(());
        }
        let conn = self.connect()?;
        let task_key = format!("github_queue_url:task:{work_item_id}");
        let product_key = format!("github_queue_url:product:{product_id}");
        for key in [&task_key, &product_key] {
            conn.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value
                 WHERE value != excluded.value",
                params![key, url],
            )?;
        }
        Ok(())
    }

    /// Look up the cached GitHub merge-queue URL for `work_item_id`, falling
    /// back to the most recently observed URL for `product_id`.
    pub fn get_github_queue_url(&self, product_id: &str, work_item_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let task_key = format!("github_queue_url:task:{work_item_id}");
        if let Some(url) = conn
            .query_row("SELECT value FROM metadata WHERE key = ?1", params![task_key], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(url));
        }
        let product_key = format!("github_queue_url:product:{product_id}");
        Ok(conn
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                params![product_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .filter(|s| !s.is_empty()))
    }

    /// Cache the observed Trunk merge-queue URL (`https://app.trunk.io/<org>/merge-queue/<uuid>`)
    /// for `(product_id, target_branch)` (and `product_id` as fallback) so
    /// newly submitted or queued Trunk PRs immediately carry the queue link
    /// before their own `"Trunk Merge Queue (<branch>)"` check run appears.
    pub fn record_trunk_queue_url(&self, product_id: &str, target_branch: Option<&str>, queue_url: &str) -> Result<()> {
        let url = queue_url.trim();
        if url.is_empty() {
            return Ok(());
        }
        let conn = self.connect()?;
        let product_key = format!("trunk_queue_url:product:{product_id}");
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE value != excluded.value",
            params![product_key, url],
        )?;
        if let Some(branch) = target_branch.map(str::trim).filter(|s| !s.is_empty()) {
            let branch_key = format!("trunk_queue_url:product:{product_id}:branch:{branch}");
            conn.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value
                 WHERE value != excluded.value",
                params![branch_key, url],
            )?;
        }
        Ok(())
    }

    /// Look up the cached Trunk merge-queue URL for `(product_id, target_branch)`,
    /// falling back to the product-level cached URL.
    pub fn get_trunk_queue_url(&self, product_id: &str, target_branch: Option<&str>) -> Result<Option<String>> {
        let conn = self.connect()?;
        if let Some(branch) = target_branch.map(str::trim).filter(|s| !s.is_empty()) {
            let branch_key = format!("trunk_queue_url:product:{product_id}:branch:{branch}");
            if let Some(url) = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    params![branch_key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .filter(|s| !s.is_empty())
            {
                return Ok(Some(url));
            }
        }
        let product_key = format!("trunk_queue_url:product:{product_id}");
        Ok(conn
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                params![product_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .filter(|s| !s.is_empty()))
    }
}
