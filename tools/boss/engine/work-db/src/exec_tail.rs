use sha2::{Digest, Sha256};

use super::*;

/// Compute a SHA-256 checksum over a canonical combination of title and body.
///
/// Canonicalization: `title + "\n\n" + body`, no normalization. This is
/// deterministic across runs and platforms — no trailing-newline stripping,
/// no locale-sensitive transforms.
pub fn content_checksum(title: &str, body: &str) -> String {
    let mut h = Sha256::new();
    h.update(title.as_bytes());
    h.update(b"\n\n");
    h.update(body.as_bytes());
    format!("{:x}", h.finalize())
}

/// What [`WorkDb::clear_execution_workspace`] cleared, returned so the
/// caller can both release the cube lease and (separately) tear down any
/// driver-owned state that lived outside the workspace.
pub struct ClearedExecutionWorkspace {
    /// The lease id the caller must release via the cube CLI.
    pub lease_id: String,
    /// `workspace_path` as it stood immediately before being nulled, for
    /// driver-workspace teardown. `None` if the row never recorded one.
    pub workspace_path: Option<String>,
}

/// What a `cancel_running_execution*` call does to the owning task besides
/// terminalizing the execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelTaskEffect {
    /// Park the row on the halt surface when this was its governing
    /// execution (`park_work_item_after_cancel`).
    Park,
    /// Demote an `active` row to `todo` first, then park as above.
    DemoteAndPark,
    /// Touch nothing on the task: the caller replaces the execution itself.
    LeaveSchedulable,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Cancel a non-terminal execution without demoting its task. Returns
    /// `false` (no error) when the row was already terminal, so teardown
    /// cascades stay idempotent. When this was the row's governing
    /// execution the row is parked on the halt surface
    /// (`park_work_item_after_cancel`) so the board shows the stop instead
    /// of a phantom "Queued" card.
    pub fn cancel_running_execution(&self, execution_id: &str) -> Result<bool> {
        self.cancel_running_execution_with_reason(execution_id, StatusActor::Engine, "cancelled by an engine teardown")
            .map(|(cancelled, _)| cancelled)
    }

    /// [`Self::cancel_running_execution`] with the caller's own actor and
    /// reason, which the park stamp renders on the card and in `boss task
    /// show`. Returns `(execution_cancelled, work_item_parked)` so the
    /// caller can put the same facts on the dispatch timeline.
    pub fn cancel_running_execution_with_reason(
        &self,
        execution_id: &str,
        actor: StatusActor,
        reason: &str,
    ) -> Result<(bool, bool)> {
        self.cancel_running_execution_inner(execution_id, actor, reason, CancelTaskEffect::Park)
    }

    /// Cancel an execution the caller is about to replace in the same
    /// breath (scheduler preemption re-queues the victim as a fresh
    /// execution). The row's dispatch state is left untouched: parking it
    /// would flip `autostart` off and show a Stopped banner on a card that
    /// the scheduler is simply requeueing.
    pub fn cancel_running_execution_for_requeue(&self, execution_id: &str) -> Result<bool> {
        self.cancel_running_execution_inner(
            execution_id,
            StatusActor::Engine,
            "preempted; requeued as a fresh execution",
            CancelTaskEffect::LeaveSchedulable,
        )
        .map(|(cancelled, _)| cancelled)
    }

    /// Like [`Self::cancel_running_execution`], and stamps cancellation source,
    /// actor, and reason on the same `UPDATE`. Existing callers keep writing
    /// unattributed rows until they migrate.
    pub fn cancel_running_execution_with_provenance(
        &self,
        execution_id: &str,
        provenance: boss_protocol::CancelProvenance,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let mut pending = PendingEvents::new();
        let cancelled = cancel_non_terminal_in_tx(&tx, &mut pending, &execution, Some(&provenance), None)?;
        self.commit_pending(tx, pending)?;
        Ok(cancelled)
    }

    /// Explicit stop (`bossctl agents stop`, the app's stop action, the
    /// merge poller's stop-on-review): atomically cancel a non-terminal
    /// execution and demote the owning task from `active` back to `todo`,
    /// then park it on the halt surface when this was its governing
    /// execution (an `in_review` task is left alone — a stop does not
    /// retract a PR). Called from the `StopRun` / `force_stop_execution_as`
    /// path so an explicitly stopped worker does not leave an `active` task
    /// or a `running` execution behind — both of which would make the orphan
    /// sweep or `reconcile_active_dispatch` re-dispatch the work item
    /// immediately. Recorded as an explicit stop by a human;
    /// [`Self::cancel_running_execution_and_demote_task_as`] takes the
    /// caller's own actor and reason.
    ///
    /// Idempotent: if the execution is already terminal the `UPDATE` is a
    /// no-op; if the task is already out of `active` (e.g. moved to
    /// `in_review` by `on_stop` in a concurrent path) the demote is a no-op.
    ///
    /// The demote is also a no-op when `execution_id` is not the work item's
    /// current (latest) execution — i.e. it has been superseded by a
    /// redispatch. Stopping a superseded execution must never drag the row
    /// (and its live replacement worker) back to `todo`.
    ///
    /// Returns `(execution_cancelled, task_moved)`, where `task_moved`
    /// covers both the demote and the park.
    pub fn cancel_running_execution_and_demote_task(&self, execution_id: &str) -> Result<(bool, bool)> {
        self.cancel_running_execution_and_demote_task_as(execution_id, StatusActor::Human, "explicit stop")
    }

    /// [`Self::cancel_running_execution_and_demote_task`] with the caller's
    /// own actor and reason, rendered verbatim in the park text.
    pub fn cancel_running_execution_and_demote_task_as(
        &self,
        execution_id: &str,
        actor: StatusActor,
        reason: &str,
    ) -> Result<(bool, bool)> {
        self.cancel_running_execution_inner(execution_id, actor, reason, CancelTaskEffect::DemoteAndPark)
    }

    fn cancel_running_execution_inner(
        &self,
        execution_id: &str,
        actor: StatusActor,
        reason: &str,
        effect: CancelTaskEffect,
    ) -> Result<(bool, bool)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let now = now_string();
        // Cancel the execution only if it is still non-terminal.
        let mut pending = PendingEvents::new();
        let exec_cancelled = cancel_non_terminal_in_tx(&tx, &mut pending, &execution, None, Some("explicit stop"))?;
        // Demote the task only if it is still `active` AND this execution
        // is still the work item's CURRENT (latest) execution.
        //
        // Defect 4 — superseded-stop must be a no-op for row status.
        // After a false-positive stale-reconcile cancel, the row gets
        // redispatched to a NEW execution while the OLD one's process may
        // still be alive. An operator (or a teardown path) then stops the
        // OLD execution. Unconditionally demoting the row to `todo` here
        // yanks the actively-working REPLACEMENT worker's row out from
        // under it: its eventual Stop never reconciles (pr_url stays null,
        // the card sits in backlog at risk of a THIRD dispatch). Key the
        // row's lifecycle to its current execution: the "latest execution"
        // subquery is the row's implicit current-execution pointer, and a
        // redispatch INSERT moves that pointer atomically by virtue of a
        // newer created_at. A stop targeting a superseded execution finds
        // the subquery no longer equal to `execution_id` and leaves the
        // row (and the live replacement) untouched.
        //
        // Shared with `cancel_execution_with`'s live path so the guard
        // and `last_status_actor = 'engine'` stamp cannot drift. The park
        // below carries the same latest-execution guard plus a
        // no-other-live-execution guard.
        let task_demoted = if effect == CancelTaskEffect::DemoteAndPark {
            demote_active_if_latest_execution(&tx, &execution.work_item_id, execution_id, &now)?
        } else {
            false
        };
        let mut work_item_parked = false;
        if exec_cancelled {
            if effect != CancelTaskEffect::LeaveSchedulable {
                work_item_parked =
                    park_work_item_after_cancel(&tx, &execution.work_item_id, execution_id, Some(actor), reason, &now)?;
            }
            stage_cancel_provenance(
                &tx,
                &mut pending,
                CancelProvenance {
                    execution_id,
                    work_item_id: &execution.work_item_id,
                    from_status: execution.status.clone(),
                    actor,
                    reason,
                    work_item_moved: task_demoted || work_item_parked,
                    queued_only: false,
                    peer_pid: None,
                    // Every caller (`cancel_and_release`, `force_stop_execution_as`,
                    // the preemption requeue) writes the timeline event itself.
                    caller_records_timeline: true,
                },
            )?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        if exec_cancelled {
            tracing::warn!(
                execution_id = %execution.id,
                work_item_id = %execution.work_item_id,
                from_status = %execution.status,
                to_status = "cancelled",
                actor = actor.as_str(),
                reason = %reason,
                work_item_parked,
                "execution terminalized: cancel",
            );
        }
        Ok((exec_cancelled, task_demoted || work_item_parked))
    }

    /// Atomically null out `cube_lease_id`, `cube_workspace_id`, and
    /// `workspace_path` on `execution_id`. Returns the prior lease id
    /// (and the workspace path as it stood before clearing) — `Some`
    /// means the caller is responsible for issuing the cube `workspace
    /// release`, `None` means there was nothing to release (already
    /// cleared by an earlier path or never leased).
    ///
    /// Used by the engine-side release path (manual chore-done update,
    /// `bossctl agents stop`) to claim ownership of the cube release
    /// before calling out to the cube CLI, so two concurrent callers
    /// don't issue duplicate releases against the same lease.
    pub fn clear_execution_workspace(&self, execution_id: &str) -> Result<Option<ClearedExecutionWorkspace>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = query_execution(&tx, execution_id).require("execution", execution_id)?;
        let prior = execution.cube_lease_id.clone();
        // Workspace handback follows verified worker cleanup, including runs
        // that never acquired an in-memory slot. Preserve the historical name.
        tx.execute(
            "UPDATE work_runs SET persona_lease_active = 0 WHERE execution_id = ?1",
            [execution_id],
        )?;
        if let Some(lease_id) = prior {
            // The legacy destination's hold ends with its lease.
            tx.execute(
                "DELETE FROM legacy_destinations WHERE execution_id = ?1",
                [execution_id],
            )?;
            tx.execute(
                "UPDATE work_executions
                 SET cube_lease_id = NULL,
                     cube_workspace_id = NULL,
                     workspace_path = NULL
                 WHERE id = ?1",
                params![execution_id],
            )?;
            tx.commit()?;
            Ok(Some(ClearedExecutionWorkspace {
                lease_id,
                workspace_path: execution.workspace_path,
            }))
        } else {
            tx.commit()?;
            Ok(None)
        }
    }

    /// Only one releaser may call cube for an execution's expected lease.
    pub fn claim_execution_workspace_release(&self, execution_id: &str, lease_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let claimed = tx.execute(
            "UPDATE work_executions SET cube_lease_id = NULL
             WHERE id = ?1 AND cube_lease_id = ?2",
            params![execution_id, lease_id],
        )? == 1;
        if claimed {
            // The legacy destination's hold ends with its lease.
            tx.execute(
                "DELETE FROM legacy_destinations WHERE execution_id = ?1",
                [execution_id],
            )?;
        }
        tx.commit()?;
        Ok(claimed)
    }

    pub fn finish_execution_workspace_release(&self, execution: &WorkExecution) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE work_executions SET cube_workspace_id = NULL, workspace_path = NULL
            WHERE id = ?1 AND cube_lease_id IS NULL AND cube_workspace_id IS ?2 AND workspace_path IS ?3",
            params![execution.id, execution.cube_workspace_id, execution.workspace_path],
        )?;
        if changed > 0 {
            tx.execute(
                "UPDATE work_runs SET persona_lease_active = 0 WHERE execution_id = ?1",
                [&execution.id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Record a newly acquired lease without overwriting a different lease.
    pub fn restore_execution_workspace(
        &self,
        execution_id: &str,
        lease_id: &str,
        workspace_id: Option<&str>,
        workspace_path: Option<&str>,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_executions
             SET cube_lease_id = ?2,
                 cube_workspace_id = ?3,
                 workspace_path = ?4
             WHERE id = ?1 AND (cube_lease_id IS NULL OR cube_lease_id = ?2)",
            params![execution_id, lease_id, workspace_id, workspace_path],
        )?;
        Ok(())
    }

    /// Restore a failed release only while its claimed workspace identity is
    /// still present and no subsequent acquisition has installed a lease.
    pub fn restore_claimed_execution_workspace(
        &self,
        execution_id: &str,
        lease_id: &str,
        workspace_id: Option<&str>,
        workspace_path: Option<&str>,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE work_executions
             SET cube_lease_id = COALESCE(cube_lease_id, ?2),
                 cube_workspace_id = COALESCE(cube_workspace_id, ?3),
                 workspace_path = COALESCE(workspace_path, ?4)
             WHERE id = ?1 AND cube_lease_id IS NULL AND cube_workspace_id IS ?3 AND workspace_path IS ?4",
            params![execution_id, lease_id, workspace_id, workspace_path],
        )?;
        Ok(())
    }

    /// Preserve the workspace the engine assigned to an execution as its
    /// durable recovery preference before teardown clears the live lease
    /// columns. Used when a parent-PR merge converts a live review revision
    /// into a followup: the replacement execution can then reclaim the exact
    /// dirty working copy without guessing from a name.
    pub fn preserve_execution_workspace_preference(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        preserve_execution_workspace_preference(&conn, execution_id)
    }

    /// Append an `effort_escalations` row recording a worker's
    /// `[effort-escalation]` Stop-boundary signal (design §Q5). The
    /// engine assigns `id` (prefix `esc_…`) and `created_at`.
    /// `markers` is stored as a JSON array; the audit report
    /// re-parses on read. Returns the inserted row wire-shape so
    /// the RPC caller can echo it back without a re-query.
    ///
    /// Validates that `work_item_id` refers to a known leaf row
    /// (chore / project_task / design) and resolves `product_id`
    /// from it; the denormalised `product_id` column avoids a join
    /// on every audit-report read.
    pub fn record_effort_escalation(
        &self,
        work_item_id: &str,
        original_level: boss_protocol::EffortLevel,
        new_level: boss_protocol::EffortLevel,
        markers: &[String],
        rule_id: Option<&str>,
    ) -> Result<boss_protocol::EffortEscalation> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let product_id = product_id_for_work_item(&tx, work_item_id)
            .with_context(|| format!("unknown work item: {work_item_id}"))?;
        let id = next_id("esc");
        let now = now_string();
        let markers_json = serde_json::to_string(markers).context("serialise effort escalation markers")?;
        tx.execute(
            "INSERT INTO effort_escalations
                 (id, product_id, work_item_id, original_level, new_level, markers, rule_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                product_id,
                work_item_id,
                original_level.as_str(),
                new_level.as_str(),
                markers_json,
                rule_id,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(boss_protocol::EffortEscalation {
            id,
            product_id,
            work_item_id: work_item_id.to_owned(),
            original_level,
            new_level,
            markers: markers.to_vec(),
            rule_id: rule_id.map(|s| s.to_owned()),
            created_at: now,
        })
    }

    /// Load every `effort_escalations` row for `product_id`,
    /// optionally filtered to events with `created_at >=
    /// since_epoch_secs`. Order is newest-first by `created_at`.
    /// Used by the audit report (design §Q4 follow-up).
    pub fn list_effort_escalations_for_product(
        &self,
        product_id: &str,
        since_epoch_secs: Option<i64>,
    ) -> Result<Vec<boss_protocol::EffortEscalation>> {
        let conn = self.connect()?;
        let mut sql = String::from(
            "SELECT id, product_id, work_item_id, original_level, new_level, markers, rule_id, created_at
             FROM effort_escalations
             WHERE product_id = ?1",
        );
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(product_id.to_owned())];
        if let Some(since) = since_epoch_secs {
            sql.push_str(" AND CAST(created_at AS INTEGER) >= ?");
            params_vec.push(Box::new(since));
        }
        sql.push_str(" ORDER BY created_at DESC, id DESC");
        let mut stmt = conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> = params_vec.iter().map(|b| b.as_ref() as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(refs.as_slice(), map_effort_escalation)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Project `(name, description)` for every active chore on
    /// `product_id`. Used by the audit report to compute the
    /// per-marker `matches` denominator. Excludes deleted rows and
    /// non-chore kinds — the audit is a per-product chore-corpus
    /// snapshot, not a cross-kind scan.
    pub fn list_chores_for_audit(&self, product_id: &str) -> Result<Vec<boss_engine_storage_values::ChoreForAudit>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT name, description
             FROM tasks
             WHERE product_id = ?1
               AND kind = 'chore'
               AND deleted_at IS NULL",
        )?;
        let rows = stmt.query_map([product_id], |row| {
            Ok(boss_engine_storage_values::ChoreForAudit {
                name: row.get(0)?,
                description: row.get(1)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Most-recent execution doing `work_item_id`'s own work: every kind
    /// except `progression`, which is keyed by the stuck item it examines
    /// but never owns that item's dispatch slot. The same row an explicit
    /// start weighs when it decides between reusing an execution and
    /// creating one. `Ok(None)` when the item has never had such an execution.
    pub fn latest_dispatch_execution_for_work_item(&self, work_item_id: &str) -> Result<Option<WorkExecution>> {
        let conn = self.connect()?;
        query_latest_execution_for_work_item(&conn, work_item_id)
    }

    /// Most-recent execution for `work_item_id`, ordered by creation.
    /// `Ok(None)` when the work item has never had an execution.
    pub fn latest_execution_for_work_item(&self, work_item_id: &str) -> Result<Option<WorkExecution>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
                    cube_workspace_id, workspace_path, priority, preferred_workspace_id,
                    created_at, started_at, finished_at,
                    pre_start_failure_count, dispatch_not_before, pr_url, pr_head_before, prefer_is_soft, worker_branch_prefix, transient_failure_count, allow_dirty, branch_naming, dispatch_wait_reason, dispatch_wait_since, driver_runtime_state, driver, model, effort_level, pr_head_after, last_error, superseded_by_pr, host_id, dispatch_wait_blocker_id, created_via, launch_failed, force_launched, operator_forced_admission, progression_disposition
             FROM work_executions
             WHERE work_item_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query_map([work_item_id], map_execution)?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    // ── External-ref methods ────────────────────────────────────────────
    // Design: tools/boss/docs/designs/external-issue-tracker-sync-github-projects.md
    // §"Design Question 4" and §"Lookup methods on WorkDb".

    /// Bind `work_item_id` to the upstream issue identified by `(kind,
    /// canonical_id)`. Stores the tracker-specific `raw` blob (e.g.
    /// `{"issue_number": 560, "project_item_id": "..."}` for GitHub).
    /// Clears any prior `external_ref_unbound_at` marker so the row is
    /// treated as actively bound. Replaces an existing binding silently.
    ///
    /// Returns an error if the work item does not exist or is soft-deleted.
    pub fn set_external_ref(
        &self,
        work_item_id: &str,
        kind: &str,
        canonical_id: &str,
        raw: &serde_json::Value,
    ) -> Result<()> {
        let conn = self.connect()?;
        let raw_json =
            serde_json::to_string(raw).with_context(|| format!("failed to serialise raw blob for {work_item_id}"))?;
        let n = conn.execute(
            "UPDATE tasks
             SET external_ref_kind         = ?2,
                 external_ref_canonical_id = ?3,
                 external_ref_raw          = ?4,
                 external_ref_unbound_at   = NULL,
                 updated_at                = ?5
             WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id, kind, canonical_id, raw_json, now_string()],
        )?;
        if n == 0 {
            bail!("work item not found or soft-deleted: {work_item_id}");
        }
        Ok(())
    }

    /// Mark the external-ref binding on `work_item_id` as unbound.
    /// Retains `external_ref_kind` and `external_ref_canonical_id` so
    /// [`find_by_external_ref`][Self::find_by_external_ref] can
    /// re-bind automatically when the upstream item reappears. Sets
    /// `external_ref_unbound_at` to now and clears `external_ref_synced_at`.
    ///
    /// Returns an error if the work item does not exist or is soft-deleted.
    pub fn clear_external_ref(&self, work_item_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let now = now_string();
        let n = conn.execute(
            "UPDATE tasks
             SET external_ref_synced_at  = NULL,
                 external_ref_unbound_at = ?2,
                 updated_at              = ?2
             WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        if n == 0 {
            bail!("work item not found or soft-deleted: {work_item_id}");
        }
        Ok(())
    }

    /// Fetch a single task/chore by primary id, including the
    /// `external_ref_*` columns. Used by the `LinkWorkItemExternalRef` /
    /// `UnlinkWorkItemExternalRef` handlers so the `WorkItemUpdated`
    /// response carries the live `external_ref` snapshot — and, because the
    /// app replaces its cached card with that response, every derived
    /// projection too (`project_for_work_item_updated`).
    ///
    /// Returns an error if the work item does not exist or is soft-deleted.
    pub fn get_task_with_external_ref(&self, id: &str) -> Result<WorkItem> {
        let conn = self.connect()?;
        let mut task = conn.query_row(
            "SELECT id, product_id, project_id, kind, name, description, status, ordinal,
                    pr_url, deleted_at, created_at, updated_at, autostart, last_status_actor,
                    priority, created_via, blocked_reason, blocked_attempt_id, repo_remote_url,
                    effort_level, model_override, ci_attempt_budget, ci_attempts_used, short_id,
                    ci_required_state, review_required_state, ci_required_detail,
                    review_required_detail, pr_state_polled_at, merge_queue_state, merge_queue_detail, driver, pr_mergeable_state, reasoning, review_cycle, last_reviewed_sha,
                    external_ref_kind, external_ref_canonical_id, external_ref_raw,
                    external_ref_synced_at, external_ref_unbound_at,
                    (SELECT view_json FROM open_operator_questions WHERE work_item_id = tasks.id) AS operator_question
             FROM tasks
             WHERE id = ?1 AND deleted_at IS NULL",
            [id],
            map_task_with_external_ref,
        )
        .optional()
        .map_err(anyhow::Error::from)?
        .with_context(|| format!("work item not found or soft-deleted: {id}"))?;
        project_for_work_item_updated(&conn, &mut task, "get_task_with_external_ref");
        Ok(task_to_item(task))
    }

    /// Find the work item actively bound to `(kind, canonical_id)`.
    /// Returns `None` when no matching active binding exists. Rows where
    /// `external_ref_unbound_at IS NOT NULL` are excluded (they retain
    /// their `canonical_id` for automatic re-binding, but are not
    /// considered "found" by this query). Soft-deleted tasks are always
    /// excluded.
    ///
    /// The returned `Task.external_ref` is populated, including a derived
    /// `web_url` (see [`derive_external_ref_web_url`]).
    pub fn find_by_external_ref(&self, kind: &str, canonical_id: &str) -> Result<Option<Task>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT id, product_id, project_id, kind, name, description, status, ordinal,
                    pr_url, deleted_at, created_at, updated_at, autostart, last_status_actor,
                    priority, created_via, blocked_reason, blocked_attempt_id, repo_remote_url,
                    effort_level, model_override, ci_attempt_budget, ci_attempts_used, short_id,
                    ci_required_state, review_required_state, ci_required_detail,
                    review_required_detail, pr_state_polled_at, merge_queue_state, merge_queue_detail, driver, pr_mergeable_state, reasoning, review_cycle, last_reviewed_sha,
                    external_ref_kind, external_ref_canonical_id, external_ref_raw,
                    external_ref_synced_at, external_ref_unbound_at,
                    (SELECT view_json FROM open_operator_questions WHERE work_item_id = tasks.id) AS operator_question
             FROM tasks
             WHERE external_ref_kind          = ?1
               AND external_ref_canonical_id  = ?2
               AND external_ref_unbound_at   IS NULL
               AND deleted_at               IS NULL",
            params![kind, canonical_id],
            map_task_with_external_ref,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Return every task under `product_id` that has a non-null
    /// `external_ref_canonical_id`, including previously-unbound rows
    /// (where `external_ref_unbound_at IS NOT NULL`). The reconciler
    /// uses this list to detect reappearing items (and re-bind them via
    /// [`set_external_ref`][Self::set_external_ref]) as well as to build
    /// the canonical-id → work-item map for each reconcile pass.
    ///
    /// Soft-deleted tasks are excluded.
    pub fn list_external_refs_for_product(&self, product_id: &str) -> Result<Vec<(String, StoredExternalRef)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, external_ref_kind, external_ref_canonical_id,
                    external_ref_raw, external_ref_synced_at, external_ref_unbound_at
             FROM tasks
             WHERE product_id                = ?1
               AND external_ref_canonical_id IS NOT NULL
               AND deleted_at               IS NULL",
        )?;
        let rows = stmt.query_map([product_id], |row| {
            let raw_json: Option<String> = row.get(3)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                raw_json,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut result = Vec::new();
        for row in rows {
            let (id, kind, canonical_id, raw_json, synced_at, unbound_at) = row?;
            let raw: serde_json::Value = deserialize_json_or_default(raw_json.as_deref());
            result.push((
                id,
                StoredExternalRef {
                    kind,
                    canonical_id,
                    raw,
                    synced_at,
                    unbound_at,
                },
            ));
        }
        Ok(result)
    }

    /// Bump `external_ref_synced_at` to the current time for a work item.
    /// Called by the reconciler on every successful tick regardless of whether
    /// any other column changed. Does NOT update `updated_at` (keeping the
    /// reconciler tick invisible in the general-purpose "last modified" timeline).
    pub fn touch_external_ref_synced_at(&self, work_item_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let now = now_string();
        conn.execute(
            "UPDATE tasks SET external_ref_synced_at = ?2
             WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        Ok(())
    }

    /// Move `work_item_id` to `status = 'done'`, clearing any block reason.
    /// No-op (returns `false`) when already terminal/deleted, or an owned PR
    /// lacks matching merge evidence in `merged_pr_urls`.
    /// Used by the external-tracker reconciler for close-mirror (Behavior 2) and
    /// PR-merge-close (Behavior 5). Cascades the dep-unblock sweep after commit.
    pub fn reconciler_close_work_item(&self, work_item_id: &str, merged_pr_urls: &[&str]) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(task) = query_task(&tx, work_item_id)? else {
            return Ok(false);
        };
        if task.deleted_at.is_some() || task.status == TaskStatus::Done || task.status == TaskStatus::Archived {
            return Ok(false);
        }
        // Read the binding inside the closing transaction: tracker associations
        // may refer to another PR, or a PR attached earlier in this same pass.
        if task.kind != TaskKind::Revision
            && let Some(pr_url) = task.pr_url.as_deref().filter(|url| !url.trim().is_empty())
            && !merged_pr_urls.contains(&pr_url)
        {
            return Ok(false);
        }
        let now = now_string();
        let n = crate::task_status_audit::execute(
            &tx,
            "reconciler_close_work_item",
            "engine",
            "UPDATE tasks
             SET status             = 'done',
                 updated_at         = ?2,
                 last_status_actor  = 'engine',
                 blocked_reason     = NULL,
                 blocked_attempt_id = NULL,
                 completed_at       = COALESCE(completed_at, ?2),
                 merge_queue_state  = NULL,
                 merge_queue_detail = NULL
             WHERE id = ?1
               AND status NOT IN ('done', 'archived')
               AND deleted_at IS NULL",
            params![work_item_id, now],
        )?;
        let mut pending = PendingEvents::new();
        if n > 0 {
            cascade_dependents_after_prereq_status_change(&mut pending, &tx, work_item_id, "done", &now)?;
            attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
                &tx,
                work_item_id,
                attentions::lifecycle::REASON_SOURCE_TASK_DONE,
                &now,
            )?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(n > 0)
    }

    /// Set `pr_url` on a work item if it is currently `NULL` or empty.
    /// Returns `true` when the column was written, `false` when it was
    /// already set (preserving the existing URL, which may come from a
    /// more-trusted source like the `pr_url_capture` pipeline).
    pub fn reconciler_attach_pr_url(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let now = now_string();
        let n = conn.execute(
            "UPDATE tasks
             SET pr_url = ?2, updated_at = ?3
             WHERE id = ?1
               AND deleted_at IS NULL
               AND (pr_url IS NULL OR pr_url = '')",
            params![work_item_id, pr_url, now],
        )?;
        Ok(n > 0)
    }

    /// Return the stored Behavior 8 drift-detection checksums.
    ///
    /// Returns `Ok(None)` when either checksum column is `NULL` — this happens
    /// for items imported before the checksum migration. The reconciler
    /// establishes the baseline on the next pass without auto-syncing.
    ///
    /// The tuple is `(upstream_checksum, boss_checksum)` where each is a
    /// SHA-256 hex string computed by [`content_checksum`].
    pub fn reconciler_get_content_checksums(&self, work_item_id: &str) -> Result<Option<(String, String)>> {
        let conn = self.connect()?;
        let result = conn
            .query_row(
                "SELECT external_ref_upstream_checksum, external_ref_boss_checksum
                 FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| {
                    let upstream: Option<String> = row.get(0)?;
                    let boss: Option<String> = row.get(1)?;
                    Ok(upstream.zip(boss))
                },
            )
            .optional()?;
        Ok(result.flatten())
    }

    /// Persist the drift-detection checksums without modifying the task name
    /// or description.
    ///
    /// Called on the first reconcile tick for items imported before the
    /// checksum migration (`external_ref_upstream_checksum IS NULL`).
    pub fn reconciler_set_content_checksums_baseline(
        &self,
        work_item_id: &str,
        upstream_title: &str,
        upstream_body: &str,
        boss_name: &str,
        boss_description: &str,
    ) -> Result<()> {
        let upstream_checksum = content_checksum(upstream_title, upstream_body);
        let boss_checksum = content_checksum(boss_name, boss_description);
        let conn = self.connect()?;
        conn.execute(
            "UPDATE tasks
             SET external_ref_upstream_checksum = ?2,
                 external_ref_boss_checksum     = ?3
             WHERE id = ?1
               AND deleted_at IS NULL",
            params![work_item_id, upstream_checksum, boss_checksum],
        )?;
        Ok(())
    }

    /// Update a work item's `name` and `description` from upstream and record
    /// fresh checksums as the Behavior 8 sync baseline.
    ///
    /// Returns `true` if the row was found and updated, `false` if soft-deleted
    /// or not found (idempotent-safe).
    pub fn reconciler_update_name_and_description(
        &self,
        work_item_id: &str,
        new_name: &str,
        new_description: &str,
        upstream_title: &str,
        upstream_body: &str,
    ) -> Result<bool> {
        let upstream_checksum = content_checksum(upstream_title, upstream_body);
        let boss_checksum = content_checksum(new_name, new_description);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(task) = query_task(&tx, work_item_id)?.filter(|task| task.deleted_at.is_none()) else {
            return Ok(false);
        };
        super::description_guard::validate_description_update(&task.description, new_description, false)?;
        let now = now_string();
        let n = tx.execute(
            "UPDATE tasks
             SET name                               = ?2,
                 description                        = ?3,
                 external_ref_upstream_checksum     = ?4,
                 external_ref_boss_checksum         = ?5,
                 updated_at                         = ?6
             WHERE id = ?1
               AND deleted_at IS NULL",
            params![
                work_item_id,
                new_name,
                new_description,
                upstream_checksum,
                boss_checksum,
                now
            ],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }
}

/// Move `execution` to `cancelled` when it is still non-terminal. When
/// `provenance` is `Some`, the same `UPDATE` stamps the cancel columns and
/// stages a decision-terminal audit; when `None`, `cancel_source` and
/// `cancel_actor` stay NULL and `cancel_reason` uses `default_reason`.
fn cancel_non_terminal_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    execution: &WorkExecution,
    provenance: Option<&boss_protocol::CancelProvenance>,
    default_reason: Option<&str>,
) -> Result<bool> {
    if execution.status.is_terminal() {
        return Ok(false);
    }
    let affected = tx.execute(
        "UPDATE work_executions
         SET status        = 'cancelled',
             finished_at   = COALESCE(finished_at, ?2),
             cancel_source = ?3,
             cancel_actor  = ?4,
             cancel_reason = ?5
         WHERE id = ?1",
        params![
            execution.id,
            now_string(),
            provenance.map(|p| p.source.as_str()),
            provenance.map(|p| p.actor.as_str()),
            provenance.map(|p| p.reason.as_str()).or(default_reason),
        ],
    )?;
    if affected == 0 {
        return Ok(false);
    }
    if let Some(provenance) = provenance {
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            from_status = %execution.status,
            to_status = "cancelled",
            source = %provenance.source,
            actor = %provenance.actor,
            reason = %provenance.reason,
            "execution terminalized: cancel running",
        );
        stage_decision_terminal(
            pending,
            tx,
            &DoomedExecution::new(&execution.id, &execution.work_item_id, execution.status.as_str()),
            &ExecutionStatus::Cancelled,
            provenance,
            &DecisionAuditContext::default(),
        )?;
    } else {
        stage_execution_terminal(pending, tx, &execution.id, &execution.work_item_id)?;
    }
    Ok(true)
}

/// Snapshot inside the caller's transaction before teardown clears the live pointer.
pub(super) fn preserve_execution_workspace_preference(conn: &Connection, execution_id: &str) -> Result<Option<String>> {
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    let preferred = execution.cube_workspace_id.or(execution.preferred_workspace_id);
    if let Some(workspace_id) = preferred.as_deref() {
        conn.execute(
            "UPDATE work_executions SET preferred_workspace_id = ?2 WHERE id = ?1",
            params![execution_id, workspace_id],
        )?;
    }
    Ok(preferred)
}

#[cfg(test)]
#[path = "exec_tail_tests.rs"]
mod tests;
