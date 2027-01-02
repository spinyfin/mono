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
        self.query_vec(
            "SELECT id, merge_queue_detail
             FROM tasks
             WHERE product_id = ?1
               AND merge_queue_state = 'queued'
               AND status NOT IN ('done', 'archived')
               AND deleted_at IS NULL",
            params![product_id],
            |row| {
                Ok(QueuedMergeQueueMember {
                    task_id: row.get(0)?,
                    merge_queue_detail: row.get(1)?,
                })
            },
        )
    }

    /// Live work items whose durable merge-queue projection is set (queued,
    /// auto-merge armed, or resolving a queue conflict). The merge poller
    /// probes these PRs in full every pass, including after an engine restart
    /// when in-memory queue memory is empty.
    ///
    /// Cost follows the live queue, not the history of `tasks`: the partial
    /// index `tasks_merge_queue_live_idx` holds only those rows.
    pub fn list_work_item_ids_in_merge_queue(&self) -> Result<HashSet<String>> {
        Ok(self
            .query_vec(
                "SELECT id FROM tasks INDEXED BY tasks_merge_queue_live_idx
              WHERE merge_queue_state IS NOT NULL
                AND status NOT IN ('done', 'archived')
                AND deleted_at IS NULL",
                [],
                |row| row.get::<_, String>(0),
            )?
            .into_iter()
            .collect())
    }

    /// Live queue members whose standing request is automatic-origin.
    /// Restart reconciliation uses the origin index rather than scanning
    /// decision history.
    pub fn list_automatic_origin_merge_queue_work_item_ids(&self) -> Result<HashSet<String>> {
        Ok(self
            .query_vec(
                "SELECT t.id FROM tasks t
              JOIN merge_intents mi ON mi.work_item_id = t.id
             WHERE t.merge_queue_state IS NOT NULL
               AND t.status NOT IN ('done', 'archived')
               AND t.deleted_at IS NULL
               AND mi.status = 'active'
               AND mi.origin = 'automatic'",
                [],
                |row| row.get::<_, String>(0),
            )?
            .into_iter()
            .collect())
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

    /// Cache the observed Trunk merge-queue URL (`https://app.trunk.io/<org>/merge-queue/<uuid>`)
    /// for `(repo, target_branch)`, where `repo` is the GitHub `owner/name` slug.
    /// Newly submitted or queued Trunk PRs reuse this URL before their own
    /// `"Trunk Merge Queue (<branch>)"` check run appears. There is no
    /// product-level fallback: a miss for this repo/branch stays a miss.
    pub fn record_trunk_queue_url(&self, repo: &str, target_branch: &str, queue_url: &str) -> Result<()> {
        let url = queue_url.trim();
        let repo = repo.trim();
        let branch = target_branch.trim();
        if url.is_empty() || repo.is_empty() || branch.is_empty() {
            return Ok(());
        }
        let conn = self.connect()?;
        let key = trunk_queue_url_key(repo, branch);
        conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE value != excluded.value",
            params![key, url],
        )?;
        Ok(())
    }

    /// Look up the cached Trunk merge-queue URL for `(repo, target_branch)`.
    /// Returns `None` when that exact queue has never been observed.
    pub fn get_trunk_queue_url(&self, repo: &str, target_branch: &str) -> Result<Option<String>> {
        let repo = repo.trim();
        let branch = target_branch.trim();
        if repo.is_empty() || branch.is_empty() {
            return Ok(None);
        }
        let key = trunk_queue_url_key(repo, branch);
        Ok(self
            .query_opt("SELECT value FROM metadata WHERE key = ?1", params![key], |row| {
                row.get::<_, String>(0)
            })?
            .filter(|s| !s.is_empty()))
    }

    /// Clear a locally-pending Trunk `merge_queue_detail` (`source=trunk`,
    /// no `state`/`position`/`section_order`) when `merge_queue_state` is
    /// already NULL. Used after a waiting merge request on a Trunk product
    /// ends before any Trunk submit, so the leftover blob does not keep the
    /// card looking like a merge was requested.
    pub fn clear_minimal_trunk_pending_merge_queue_detail(&self, task_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE tasks
             SET merge_queue_detail = NULL
             WHERE id = ?1
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived')
               AND merge_queue_state IS NULL
               AND merge_queue_detail IS NOT NULL
               AND json_extract(merge_queue_detail, '$.source') = 'trunk'
               AND json_extract(merge_queue_detail, '$.state') IS NULL
               AND json_extract(merge_queue_detail, '$.position') IS NULL
               AND json_extract(merge_queue_detail, '$.section_order') IS NULL",
            params![task_id],
        )?;
        Ok(changed > 0)
    }

    /// Write the Merging-UI columns for `work_item_id` directly — the
    /// Trunk-owned counterpart to [`Self::update_task_pr_poll_state`],
    /// whose `preserve_merge_queue_state` gate deliberately keeps the
    /// GitHub probe off these two columns for a `trunk_queue` product.
    ///
    /// Two callers: `app::review::handle_trunk_queue_merge`'s optimistic
    /// write right after a successful `submitPullRequest`, and the Trunk
    /// queue poller on every observation (including the `NULL, NULL`
    /// Review snap-back when an entry leaves the queue).
    ///
    /// Returns whether the stored pair actually moved. The poller re-derives
    /// identical JSON on most sweeps, and the macOS app is push-only — so
    /// without this the poller would either publish a `work_item_changed`
    /// per PR per 15 s regardless of news, or have to re-read the row
    /// itself to tell. Does not stamp `updated_at`, consistent with
    /// `update_task_pr_poll_state` also leaving it alone.
    pub fn set_task_merge_queue_state(
        &self,
        work_item_id: &str,
        merge_queue_state: Option<&str>,
        merge_queue_detail: Option<&str>,
    ) -> Result<bool> {
        let conn = self.connect()?;
        // `IS NOT` (not `<>`) so a NULL on either side compares as a value:
        // `NULL <> 'queued'` is NULL, i.e. not true, which would silently
        // swallow the very first write and the snap-back back to NULL.
        let changed = conn.execute(
            "UPDATE tasks SET merge_queue_state = ?2, merge_queue_detail = ?3 \
             WHERE id = ?1 AND deleted_at IS NULL \
               AND (merge_queue_state IS NOT ?2 OR merge_queue_detail IS NOT ?3)",
            params![work_item_id, merge_queue_state, merge_queue_detail],
        )?;
        Ok(changed > 0)
    }

    /// The currently stored `merge_queue_detail` blob for `work_item_id`,
    /// if any.
    ///
    /// Used by the Trunk queue poller to seed a fresh write's
    /// `section_order` from the value the last renumbering pass settled
    /// on, rather than a provisional one derived fresh from this probe's
    /// raw queue position — which, whenever the real Trunk queue has any
    /// non-Boss-tracked member ahead of a tracked one, differs from the
    /// renumbered value and would otherwise be immediately overwritten
    /// (and republished) again every single pass.
    pub fn get_task_merge_queue_detail(&self, work_item_id: &str) -> Result<Option<String>> {
        let detail = self
            .query_opt(
                "SELECT merge_queue_detail FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get::<_, Option<String>>(0),
            )?
            .flatten();
        Ok(detail)
    }
}

fn trunk_queue_url_key(repo: &str, branch: &str) -> String {
    format!("trunk_queue_url:repo:{repo}:branch:{branch}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::create_test_product_named;

    fn test_db() -> WorkDb {
        crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap()
    }

    #[test]
    fn trunk_queue_url_cache_is_scoped_to_repo_and_branch() {
        let db = test_db();
        let main_url = "https://app.trunk.io/acme/merge-queue/main-uuid";
        let release_url = "https://app.trunk.io/acme/merge-queue/release-uuid";
        let other_repo_url = "https://app.trunk.io/other/merge-queue/other-uuid";
        db.record_trunk_queue_url("acme/widgets", "main", main_url).unwrap();
        db.record_trunk_queue_url("acme/widgets", "release/v2", release_url)
            .unwrap();
        db.record_trunk_queue_url("other/repo", "main", other_repo_url).unwrap();

        assert_eq!(
            db.get_trunk_queue_url("acme/widgets", "main").unwrap().as_deref(),
            Some(main_url)
        );
        assert_eq!(
            db.get_trunk_queue_url("acme/widgets", "release/v2").unwrap().as_deref(),
            Some(release_url)
        );
        assert_eq!(
            db.get_trunk_queue_url("other/repo", "main").unwrap().as_deref(),
            Some(other_repo_url)
        );
        assert!(
            db.get_trunk_queue_url("acme/widgets", "staging").unwrap().is_none(),
            "a branch miss must not borrow another queue's URL"
        );
        assert!(
            db.get_trunk_queue_url("acme/other", "main").unwrap().is_none(),
            "a repo miss must not borrow another queue's URL"
        );
    }

    #[test]
    fn trunk_queue_url_cache_does_not_use_a_product_fallback() {
        let db = test_db();
        let _product = create_test_product_named(&db, "No fallback");
        db.record_trunk_queue_url(
            "acme/widgets",
            "main",
            "https://app.trunk.io/acme/merge-queue/main-uuid",
        )
        .unwrap();
        assert!(db.get_trunk_queue_url("acme/widgets", "").unwrap().is_none());
        assert!(db.get_trunk_queue_url("", "main").unwrap().is_none());
    }

    #[test]
    fn clear_minimal_trunk_pending_removes_source_and_url_only_blobs() {
        let db = test_db();
        let product = create_test_product_named(&db, "Clear pending");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Pending trunk");
        let pending = r#"{"source":"trunk","queue_url":"https://app.trunk.io/acme/merge-queue/main-uuid"}"#;
        db.update_task_pending_merge_queue_detail(&task.id, pending).unwrap();
        assert!(db.clear_minimal_trunk_pending_merge_queue_detail(&task.id).unwrap());
        assert!(db.get_task_merge_queue_detail(&task.id).unwrap().is_none());

        let live =
            r#"{"source":"trunk","state":"pending","queue_url":"https://app.trunk.io/acme/merge-queue/main-uuid"}"#;
        db.update_task_pending_merge_queue_detail(&task.id, live).unwrap();
        assert!(
            !db.clear_minimal_trunk_pending_merge_queue_detail(&task.id).unwrap(),
            "a blob with state=pending is a live optimistic write, not the local-wait shape"
        );
        assert_eq!(db.get_task_merge_queue_detail(&task.id).unwrap().as_deref(), Some(live));
    }
}
