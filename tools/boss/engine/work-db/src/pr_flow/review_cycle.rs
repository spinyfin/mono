use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Return `(review_cycle, last_reviewed_sha)` for `task_id`.
    ///
    /// `review_cycle` is the number of `pr_review` passes that have completed
    /// for this task's PR. `last_reviewed_sha` is the PR HEAD SHA recorded at
    /// the end of the most recent pass, or `None` if no pass has completed yet.
    ///
    /// Used by the cycle-bound check in `boss_engine::completion::WorkerCompletionHandler`
    /// before enqueuing a new `pr_review` execution.
    pub fn get_task_review_cycle_state(&self, task_id: &str) -> Result<(i64, Option<String>)> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT review_cycle, last_reviewed_sha FROM tasks WHERE id = ?1",
            [task_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .with_context(|| format!("unknown task: {task_id}"))
    }

    /// Atomically increment `review_cycle` by 1 and set `last_reviewed_sha`.
    ///
    /// Called from `boss_engine::completion::WorkerCompletionHandler::finalize_pr_review_pass`
    /// after a `pr_review` execution completes, regardless of whether a
    /// revision was warranted. A missing or empty `last_reviewed_sha` records
    /// `NULL` (the reviewer could not determine the HEAD SHA).
    /// The cycle state is shared by a task and its revisions.
    pub fn increment_task_review_cycle(&self, task_id: &str, last_reviewed_sha: Option<&str>) -> Result<()> {
        let conn = self.connect()?;
        let rows = conn.execute(
            "UPDATE tasks
             SET review_cycle      = review_cycle + 1,
                 last_reviewed_sha = ?2,
                 updated_at        = ?3
             WHERE id = ?1
               AND deleted_at IS NULL",
            params![task_id, last_reviewed_sha.filter(|s| !s.is_empty()), now_string(),],
        )?;
        if rows == 0 {
            bail!("unknown or deleted task: {task_id}");
        }
        Ok(())
    }

    /// Resolve the task id whose `review_cycle` / `last_reviewed_sha`
    /// columns should record a completed reviewer pass triggered by
    /// `task_id`'s completion.
    ///
    /// For a `revision` task, walks to the chain root (the task that owns
    /// the PR the revision pushes commits onto) and returns *its* id
    /// instead. Each revision is a brand-new task row, so tracking cycle
    /// state on the revision itself would silently reset the cycle-bound
    /// (`max_review_cycles`) and no-op-skip gates to zero on every single
    /// revision — defeating both once revisions can trigger reviews of
    /// their own. Bookkeeping instead accumulates on one persistent row
    /// across the whole chain, mirroring how the chain root is already the
    /// source of truth for `pr_url` (see [`Self::get_revision_chain_root_pr_url`]).
    ///
    /// Returns `task_id` unchanged for a non-revision task, or when the
    /// chain root can't be resolved (broken parent link — fails open so a
    /// data anomaly degrades to "count from zero" rather than an error).
    pub fn review_cycle_root_id(&self, task_id: &str) -> String {
        let Ok(conn) = self.connect() else {
            return task_id.to_owned();
        };
        match query_task(&conn, task_id) {
            Ok(Some(t)) if t.kind == TaskKind::Revision => get_chain_root_task(&conn, task_id)
                .ok()
                .flatten()
                .map(|root| root.id)
                .unwrap_or_else(|| task_id.to_owned()),
            _ => task_id.to_owned(),
        }
    }
}
