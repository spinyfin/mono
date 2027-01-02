use super::*;
use crate::event_publish::PendingEvents;

pub const ARCHIVE_MECHANISM_CI_WATCH_SUPERSESSION: &str = "ci_watch_supersession";
pub const ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION: &str = "conflict_watch_supersession";
pub const ARCHIVE_MECHANISM_PARENT_CLOSE_DISPATCH_RECONCILIATION: &str =
    "revision_parent_close_dispatch_reconciliation";
pub const ARCHIVE_MECHANISM_PARENT_CLOSE_SWEEP: &str = "revision_parent_close_sweep";
/// Human `task update --status archived`. Reason is optional.
pub const ARCHIVE_MECHANISM_MANUAL_STATUS_CHANGE: &str = "manual_status_change";
/// Agent / Boss-worker `task update --status archived`. Reason required.
pub const ARCHIVE_MECHANISM_BOSS_STATUS_CHANGE: &str = "boss_status_change";
/// Engine-attributed `update_task` archive that is not one of the dedicated
/// sweep helpers. Reason required.
pub const ARCHIVE_MECHANISM_ENGINE_STATUS_CHANGE: &str = "engine_status_change";
/// A progression run's `archive-revision` verb. Reason required.
pub const ARCHIVE_MECHANISM_PROGRESSION: &str = "progression_archive_revision";

const PARENT_CLOSE_SUPERSEDED_PREFIX: &str = "parent PR merged: superseded by chore ";

pub(crate) fn parent_close_superseded_reason(chore_id: &str) -> String {
    format!("{PARENT_CLOSE_SUPERSEDED_PREFIX}{chore_id}")
}

pub(crate) fn chore_id_from_parent_close_reason(reason: &str) -> Option<&str> {
    reason.strip_prefix(PARENT_CLOSE_SUPERSEDED_PREFIX)
}

/// Required provenance for an automated archival write. Its private fields
/// and required constructor make it impossible for an archive helper caller
/// to omit either the stable mechanism or the actionable reason.
pub struct ArchiveProvenance<'a> {
    mechanism: &'static str,
    reason: &'a str,
}

impl<'a> ArchiveProvenance<'a> {
    pub fn new(mechanism: &'static str, reason: &'a str) -> Self {
        Self { mechanism, reason }
    }
}

/// `true` when `created_via` identifies the revision as an engine-managed
/// kind that is automatically resolved when the parent PR merges: a
/// merge-conflict-resolution revision or a CI-fix revision.
///
/// A conflicting PR cannot merge while still conflicted; a CI-failing PR
/// cannot merge while CI is failing — so by the time the parent PR merges,
/// those issues were already resolved.  Archiving the revision silently
/// avoids a dangling attention item or a spurious follow-up chore.
pub fn is_moot_revision_kind(created_via: &str) -> bool {
    created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX) || created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX)
}

/// Walk bound used by [`chain_root`]: 64 iterations visit depths 0..=63.
pub const MAX_CHAIN_DEPTH: usize = 64;

/// SQLite recursive-term bound matching [`MAX_CHAIN_DEPTH`]. The recursive
/// arm extends the current row (`depth + 1`), so `depth < 63` emits at most
/// depth 63 — one hop past that would overshoot the Rust walk. A previous
/// copy of this CTE in `list_tasks_awaiting_pre_merge_review_admission` used
/// `depth < 64` and could visit depth 64.
pub const CYCLE_ROOT_WALK_SQL_DEPTH_BOUND: usize = MAX_CHAIN_DEPTH - 1;

/// SQL `WITH RECURSIVE` fragment that resolves each matching task's
/// review-cycle root the same way [`chain_root`] /
/// [`WorkDb::review_cycle_root_id`] do: walk `parent_task_id` while
/// `kind = 'revision'`, then pick the deepest visited row.
///
/// `base_filter_sql` is the base-case `WHERE` on `tasks t` (a caller-supplied
/// SQL literal, never user input). Admission uses this walk to resolve cycle
/// roots with the same depth bound as the Rust traversal.
///
/// The fragment defines `walk` and `roots` (`roots.task_id`,
/// `roots.cycle_root_id`). Callers append their `SELECT`.
pub(crate) fn cycle_root_walk_cte(base_filter_sql: &str) -> String {
    format!(
        "WITH RECURSIVE walk(task_id, current_id, kind, parent_task_id, depth) AS (
             SELECT t.id, t.id, t.kind, t.parent_task_id, 0
             FROM tasks t
             WHERE {base_filter_sql}
             UNION ALL
             SELECT walk.task_id, parent.id, parent.kind, parent.parent_task_id, walk.depth + 1
             FROM walk
             JOIN tasks parent ON parent.id = walk.parent_task_id
             WHERE walk.kind = 'revision' AND walk.depth < {bound}
         ),
         roots AS (
             SELECT w.task_id, w.current_id AS cycle_root_id
             FROM walk w
             WHERE w.depth = (
                 SELECT MAX(w2.depth) FROM walk w2 WHERE w2.task_id = w.task_id
             )
         )",
        bound = CYCLE_ROOT_WALK_SQL_DEPTH_BOUND,
    )
}

/// Walk `tasks.parent_task_id` from `task_id` to find the originating
/// non-revision task (the "chain root") — the task that owns the PR.
///
/// All revisions in a chain share the chain root's PR. New revisions always
/// store `parent_task_id = chain root`; this walk still handles legacy
/// nested rows (revision parented to a revision) so pre-migration data and
/// mid-upgrade open DBs keep resolving correctly.
///
/// **Broken-parent handling**: if a row's `parent_task_id` points to a
/// task that no longer exists (soft-deleted or missing), walking stops at
/// the deepest reachable ancestor rather than returning an error. The
/// caller receives the last successfully-resolved ID, which is the closest
/// meaningful root we have. This matches the design doc (R8 mitigation).
///
/// **Cycle guard**: the walk is bounded by [`MAX_CHAIN_DEPTH`] to prevent an
/// infinite loop if the data is corrupt. Hitting the cap is treated as a
/// broken-parent condition — the deepest reached ID is returned.
pub fn chain_root(conn: &Connection, task_id: &str) -> Result<String> {
    // `last_resolved` tracks the most recent ID that was successfully found
    // in the DB. We advance it only after a successful lookup so that if the
    // next candidate is missing we can return the last good one.
    let mut last_resolved = task_id.to_owned();
    let mut next = Some(task_id.to_owned());
    for _ in 0..MAX_CHAIN_DEPTH {
        let candidate = match next.take() {
            Some(id) => id,
            None => break,
        };
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT kind, parent_task_id FROM tasks WHERE id = ?1",
                params![candidate],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match row {
            None => break, // candidate not found; return last_resolved
            Some((kind, parent_id)) => {
                last_resolved = candidate;
                if kind != "revision" || parent_id.is_none() {
                    break; // reached a non-revision or a revision with no parent
                }
                next = parent_id;
            }
        }
    }
    Ok(last_resolved)
}

/// [`chain_root`] for every id in `ids`, read with one statement. The walk is
/// [`cycle_root_walk_cte`]'s, which follows the same parent links to the same
/// depth; an id with no task row resolves to itself, as [`chain_root`] does.
pub(crate) fn chain_roots<S: AsRef<str>>(conn: &Connection, ids: &[S]) -> Result<HashMap<String, String>> {
    let mut roots: HashMap<String, String> = ids
        .iter()
        .map(|id| (id.as_ref().to_owned(), id.as_ref().to_owned()))
        .collect();
    if ids.is_empty() {
        return Ok(roots);
    }
    let sql = format!(
        "{} SELECT task_id, cycle_root_id FROM roots",
        cycle_root_walk_cte("t.id IN (SELECT value FROM json_each(?1))")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([id_array(ids)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, root) = row?;
        roots.insert(id, root);
    }
    Ok(roots)
}

/// The PR family an execution belongs to for experiment assignment: the chain
/// root work item, so a work item and all of its revisions, reviews and CI or
/// conflict fixes draw the same arm. This is the root the review cycle already
/// counts on ([`chain_root`]) and the family `boss cost sol` enrols.
///
/// A work item with no task row (an answer agent's comment, an automation) is
/// its own family, which [`chain_root`] already returns. A review guide's work
/// item is its source comparison, so it takes the family of the PR it explains
/// when that resolves, and is its own family when it does not.
pub(crate) fn experiment_family_root(conn: &Connection, kind: &ExecutionKind, work_item_id: &str) -> Result<String> {
    if *kind == ExecutionKind::PrReviewGuide {
        return match crate::review_guide_sources::comparison_root_and_head_on(conn, work_item_id)? {
            Some(comparison) => chain_root(conn, &comparison.root_task_id),
            None => Ok(work_item_id.to_owned()),
        };
    }
    chain_root(conn, work_item_id)
}

/// Batched [`experiment_family_root`]: resolves every `(kind, work_item_id)` in
/// at most two statements (one comparison lookup for any `PrReviewGuide` rows,
/// plus one [`chain_roots`] walk). Returned roots are positionally aligned with
/// `items`.
pub(crate) fn experiment_family_roots(conn: &Connection, items: &[(ExecutionKind, &str)]) -> Result<Vec<String>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let guide_ids: Vec<&str> = items
        .iter()
        .filter(|(kind, _)| *kind == ExecutionKind::PrReviewGuide)
        .map(|(_, id)| *id)
        .collect();
    let mut comparison_roots: HashMap<String, String> = HashMap::new();
    if !guide_ids.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT c.id, s.root_task_id
             FROM pr_review_guide_source_comparisons c
             JOIN pr_review_guide_source_series s ON s.id = c.series_id
             WHERE c.id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = stmt.query_map([id_array(&guide_ids)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (comparison_id, root_task_id) = row?;
            comparison_roots.insert(comparison_id, root_task_id);
        }
    }
    let start_ids: Vec<String> = items
        .iter()
        .map(|(kind, work_item_id)| {
            if *kind == ExecutionKind::PrReviewGuide {
                comparison_roots
                    .get(*work_item_id)
                    .cloned()
                    .unwrap_or_else(|| (*work_item_id).to_owned())
            } else {
                (*work_item_id).to_owned()
            }
        })
        .collect();
    let roots = chain_roots(conn, &start_ids)?;
    Ok(start_ids
        .into_iter()
        .map(|id| roots.get(&id).cloned().unwrap_or(id))
        .collect())
}

/// Flip every `in_review` revision whose chain root is `chain_root_id`
/// to `done`.  Called from `mark_chore_pr_merged` so that when the
/// parent PR merges all in-review revisions finish in the same
/// transaction (per OQ7: done == parent PR merged or closed).
///
/// The revision's own `pr_url` is intentionally left `NULL` — the chain
/// root's `pr_url` is the source of truth for the PR that delivered the
/// revision's commit.
pub fn flip_in_review_revisions_to_done(conn: &Connection, chain_root_id: &str, now: &str) -> Result<()> {
    // Find all revisions whose immediate `parent_task_id` chain leads to
    // `chain_root_id`.  Because chains are short (typically 1-3 deep) and
    // bounded by `MAX_CHAIN_DEPTH = 64`, we collect all revision IDs
    // belonging to this chain root and bulk-update them.
    let revision_ids = collect_chain_revision_ids(conn, chain_root_id)?;
    if revision_ids.is_empty() {
        return Ok(());
    }
    for rev_id in &revision_ids {
        let flipped = crate::task_status_audit::execute(
            conn,
            "flip_in_review_revisions_to_done",
            "engine",
            "UPDATE tasks
             SET status            = 'done',
                 updated_at        = ?2,
                 last_status_actor = 'engine',
                 blocked_reason    = NULL,
                 blocked_detail    = NULL,
                 blocked_attempt_id = NULL,
                 completed_at      = COALESCE(completed_at, ?2)
             WHERE id = ?1
               AND kind = 'revision'
               AND status = 'in_review'
               AND deleted_at IS NULL",
            params![rev_id, now],
        )?;
        if flipped > 0 {
            attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
                conn,
                rev_id,
                attentions::lifecycle::REASON_SOURCE_TASK_DONE,
                now,
            )?;
        }
        // Comment-intent-classification design §"Reconciliation" (task
        // 2c): resolve any comments whose `[Revise]` batch was dispatched
        // to this revision — the PR-open vehicle of the revision-vs-chore
        // decision table, whose comments carry `revise_task_id = rev_id`,
        // not the chain root's id. Guarded on `status = 'in_revision'`
        // inside `reconcile_comments_for_task`, so calling this for every
        // revision in the chain (not just ones this call just flipped) is
        // a harmless no-op for the rest.
        comments::reconcile_comments_for_task(conn, rev_id, comments::CommentReconcileOutcome::Resolved, now)?;
        resolve_attention_kind_in_tx(conn, rev_id, WORKSPACE_POSITIONING_REFUSED)?;
    }
    Ok(())
}

/// Collect the ids of every revision task in the chain rooted at
/// `chain_root_id`, using BFS over `parent_task_id`.
pub fn collect_chain_revision_ids(conn: &Connection, chain_root_id: &str) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    let mut frontier = vec![chain_root_id.to_owned()];
    for _ in 0..64 {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier = Vec::new();
        for parent_id in &frontier {
            let mut stmt = conn.prepare_cached(
                "SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision' AND deleted_at IS NULL",
            )?;
            let children: Vec<String> = stmt
                .query_map([parent_id], |row| row.get(0))?
                .filter_map(|r| r.ok())
                .collect();
            for child in children {
                ids.push(child.clone());
                next_frontier.push(child);
            }
        }
        frontier = next_frontier;
    }
    Ok(ids)
}

/// Same BFS as [`collect_chain_revision_ids`] but does not filter on
/// `deleted_at` — it also walks through revisions that are already
/// tombstoned.
///
/// Needed by callers that must still find a revision immediately after
/// [`block_pending_revisions_on_parent_close`] archived-and-tombstoned it
/// in the same reconciliation pass — e.g. the merge poller's
/// `stop_active_revision_executions`, which force-releases the cube lease
/// of a WIP revision's in-flight execution right after that revision was
/// just archived. Using the tombstone-filtered walk there would silently
/// stop finding the row and leak the lease.
pub(crate) fn collect_chain_revision_ids_including_deleted(
    conn: &Connection,
    chain_root_id: &str,
) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    let mut frontier = vec![chain_root_id.to_owned()];
    for _ in 0..64 {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier = Vec::new();
        for parent_id in &frontier {
            let mut stmt =
                conn.prepare_cached("SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'")?;
            let children: Vec<String> = stmt
                .query_map([parent_id], |row| row.get(0))?
                .filter_map(|r| r.ok())
                .collect();
            for child in children {
                ids.push(child.clone());
                next_frontier.push(child);
            }
        }
        frontier = next_frontier;
    }
    Ok(ids)
}

/// Abandon every not-yet-live execution row belonging to `work_item_id`.
///
/// Without this a `ready` / `queued` / `waiting_dependency` row (e.g. minted
/// by the dependency-unblock cascade, which is not chain-root-aware) is
/// stranded on a work item that is about to be archived or settled — it can
/// never be dispatched, and `bossctl work start` on the row just mints
/// another orphan. A live (`running` / `waiting_human`) execution is left
/// alone; it self-retires when its worker stops.
///
/// `cause` is recorded in the audit ledger; every caller passes its own so the
/// history names the caller, not this helper.
///
/// Returns the number of execution rows abandoned.
pub(crate) fn abandon_pending_executions(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now: &str,
    cause: crate::task_status_audit::AbandonCause<'_>,
) -> Result<usize> {
    abandon_pending_executions_filtered(pending, conn, work_item_id, now, true, cause)
}

/// Like [`abandon_pending_executions`] but leaves queued `progression` runs
/// alone. Gates about the item's *own* work (a retired spawning attempt) must
/// not withdraw the run the sweep minted to unstick that very item: the run is
/// not an attempt at the item's work, and abandoning it would feed the
/// progression infrastructure-failure cap without an agent ever running.
pub(crate) fn abandon_pending_item_work_executions(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now: &str,
    cause: crate::task_status_audit::AbandonCause<'_>,
) -> Result<usize> {
    abandon_pending_executions_filtered(pending, conn, work_item_id, now, false, cause)
}

fn abandon_pending_executions_filtered(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now: &str,
    include_progression: bool,
    cause: crate::task_status_audit::AbandonCause<'_>,
) -> Result<usize> {
    let kind_filter = if include_progression {
        ""
    } else {
        " AND kind <> 'progression'"
    };
    // Capture the ids/statuses of the rows about to be abandoned so the
    // canonical terminalization trace (see `WorkDb::mark_execution_orphaned`
    // in executions_runs.rs) can name each one individually, rather than
    // leaving this bulk transition untraced.
    let mut stmt = conn.prepare(&format!(
        "SELECT id, status FROM work_executions
         WHERE work_item_id = ?1
           AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed'){kind_filter}"
    ))?;
    let doomed: Vec<(String, String)> = stmt
        .query_map(params![work_item_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let abandoned = crate::task_status_audit::abandon(
        conn,
        cause,
        &format!(
            "UPDATE work_executions
             SET status = 'abandoned',
                 finished_at = COALESCE(finished_at, ?2)
             WHERE work_item_id = ?1
               AND status IN ('queued', 'ready', 'waiting_dependency', 'claimed'){kind_filter}"
        ),
        params![work_item_id, now],
    )?;
    for (execution_id, from_status) in &doomed {
        stage_execution_terminal(pending, conn, execution_id, work_item_id)?;
        tracing::warn!(
            execution_id = %execution_id,
            work_item_id = %work_item_id,
            from_status = %from_status,
            to_status = "abandoned",
            reason = "pending execution abandoned (work item archived/settled)",
            "execution terminalized: abandon pending",
        );
    }
    Ok(abandoned)
}

/// Archive-and-tombstone the revision `rev_id` with required provenance.
///
/// Archiving a revision always tombstones it (`deleted_at`): the kanban /
/// `get_work_tree` contract is that `archived` rows are hidden by the
/// `deleted_at` filter (see `WorkTask.boardColumn` in the macOS client), not
/// by their `status` value — `archived` is otherwise a legitimate,
/// query-visible terminal status (dependency-satisfaction checks, `boss task
/// get`, etc.). A revision archived without a tombstone would linger,
/// misclassified, on the board.
///
/// `merge_queue_state` / `merge_queue_detail` are cleared because the row is
/// terminal and can no longer be in any merge queue.
///
/// The `kind = 'revision' AND deleted_at IS NULL` guard makes this idempotent:
/// a second call for an already-archived revision reports 0 rows changed, so
/// callers can use the return value to suppress duplicate logging / attention
/// items.
/// Stages events in the caller's buffer, which must be committed and published
/// with the transaction so dropping a findings revision wakes its merge request.
/// A progression run that retires a dead revision passes `"progression"`.
pub fn archive_revision_task_as_actor(
    conn: &Connection,
    pending: &mut PendingEvents,
    rev_id: &str,
    now: &str,
    provenance: ArchiveProvenance<'_>,
    actor: &str,
) -> Result<usize> {
    let rows_changed = crate::task_status_audit::execute(
        conn,
        "archive_revision_task",
        actor,
        "UPDATE tasks
         SET status            = 'archived',
             archived_by       = ?3,
             archived_at       = ?2,
             archived_reason   = ?4,
             last_status_actor = ?5,
             updated_at        = ?2,
             completed_at      = COALESCE(completed_at, ?2),
             deleted_at        = ?2,
             merge_queue_state  = NULL,
             merge_queue_detail = NULL
         WHERE id = ?1
           AND kind = 'revision'
           AND deleted_at IS NULL",
        params![rev_id, now, provenance.mechanism, provenance.reason, actor],
    )?;
    if rows_changed > 0 {
        resolve_attention_kind_in_tx(conn, rev_id, WORKSPACE_POSITIONING_REFUSED)?;
        attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
            conn,
            rev_id,
            attentions::lifecycle::REASON_SOURCE_TASK_ARCHIVED,
            now,
        )?;
        crate::merge_intent::stage_findings_revision_dropped_if_active_in_tx(conn, pending, rev_id)?;
    }
    Ok(rows_changed)
}

/// Resolve a single pending revision whose chain root's PR has merged or
/// closed: archive it as moot, convert a human-filed revision to a standalone
/// chore, or convert a PR-review revision to a followup in place. A PR-review
/// revision whose implementation already completed is settled as done.
///
/// This is the single point of truth for the moot-vs-convert decision. Two
/// call sites reach it:
///
/// * [`block_pending_revisions_on_parent_close`] — the merge-poller sweep,
///   which walks the whole chain when the parent PR merges.
/// * `reconcile_revision_execution` — the dispatch-time catch-up gate, for
///   revisions that slipped past the sweep (engine restart, creation-after-
///   merge edge cases).
///
/// Both observe the same state and must reach the same conclusion, so the
/// decision — including the PR-review followup path and the moot-archival
/// attention text — lives here rather than being copied per call site.
/// `log_prefix` distinguishes the two in the logs (`block_pending_revisions`
/// vs `reconcile_revision`); everything else is identical by construction.
///
/// The caller is responsible for the skip conditions (terminal status,
/// already `parent_pr_closed`) and for abandoning pending executions via
/// [`abandon_pending_executions`] beforehand.
pub fn resolve_revision_on_parent_close(
    pending: &mut PendingEvents,
    conn: &Connection,
    rev: &Task,
    chain_root_id: &str,
    now: &str,
    log_prefix: &str,
    archive_mechanism: &'static str,
) -> Result<()> {
    if is_moot_revision_kind(&rev.created_via) {
        let archived_reason = format!(
            "parent PR merged or closed for chain root {chain_root_id}: revision moot (created_via={})",
            rev.created_via
        );
        let rows_changed = archive_revision_task_as_actor(
            conn,
            pending,
            &rev.id,
            now,
            ArchiveProvenance::new(archive_mechanism, &archived_reason),
            "engine",
        )?;
        if rows_changed > 0 {
            cascade_dependents_after_prereq_status_change(pending, conn, &rev.id, "archived", now)?;
            tracing::info!(
                revision_id = %rev.id,
                chain_root_id,
                created_via = %rev.created_via,
                "{log_prefix}: moot revision archived (merge-conflict/CI-fix; parent PR merged)",
            );
            record_revision_archived_attention(
                conn,
                &rev.id,
                "parent PR merged, revision moot",
                &format!(
                    "The parent PR for chain root `{chain_root_id}` merged or closed. \
                     This revision (`created_via={}`) could not have merged unresolved \
                     (a conflicting/CI-failing PR can't merge), so the engine archived it \
                     silently rather than leaving a dangling task. No action needed unless \
                     the underlying work is still outstanding.",
                    rev.created_via,
                ),
            )?;
        }
        return Ok(());
    }

    let is_wip = rev.status == TaskStatus::Active;
    let held_by_positioning_refusal =
        rev.status == TaskStatus::Blocked && rev.blocked_reason.as_deref() == Some(WORKSPACE_POSITIONING_REFUSED);
    let is_pr_review = rev.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX);

    // A revision implementation that already completed has delivered its
    // findings fix to the chain root's PR. While its re-review runs the task
    // deliberately remains `active` (or could have been parked in
    // `blocked: workspace_positioning_refused` by a late pre-merge review); if
    // the PR merges in that window, the
    // generic WIP conversion below would mistake the reviewer for unfinished
    // implementation work and mint the same findings again as a followup.
    // Treat completed implementation evidence exactly like `in_review`: the
    // commit rode the parent PR to merge, so the existing row is done.
    //
    // This must be scoped tightly to the exact state it documents — `active`
    // (or `blocked: workspace_positioning_refused`)
    // with a completed implementation as its latest implementation. A
    // revision can be redispatched after its first implementation completed
    // (retry, recheck, stale-worker redispatch); a later implementation means
    // this branch must NOT fire, even if the parent-close sweep just abandoned
    // it. The generic WIP conversion below then carries the findings forward
    // as a followup instead of silently dropping them.
    if is_pr_review && (is_wip || held_by_positioning_refusal) {
        let latest_implementation_completed: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1
                 FROM work_executions
                 WHERE work_item_id = ?1
                   AND kind = 'revision_implementation'
                   AND status = 'completed'
                   AND id = (
                       SELECT id
                       FROM work_executions
                       WHERE work_item_id = ?1
                         AND kind = 'revision_implementation'
                       ORDER BY created_at DESC, id DESC
                       LIMIT 1
                   )
             )",
            params![rev.id],
            |row| row.get(0),
        )?;
        if latest_implementation_completed {
            crate::task_status_audit::execute(
                conn,
                "resolve_revision_on_parent_close",
                "engine",
                "UPDATE tasks
                 SET status             = 'done',
                     updated_at         = ?2,
                     last_status_actor  = 'engine',
                     blocked_reason     = NULL,
                     blocked_detail     = NULL,
                     blocked_attempt_id = NULL,
                     merge_queue_state  = NULL,
                     merge_queue_detail = NULL,
                     completed_at       = COALESCE(completed_at, ?2)
                 WHERE id = ?1
                   AND kind = 'revision'
                   AND deleted_at IS NULL",
                params![rev.id, now],
            )?;
            resolve_attention_kind_in_tx(conn, &rev.id, WORKSPACE_POSITIONING_REFUSED)?;
            attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
                conn,
                &rev.id,
                attentions::lifecycle::REASON_SOURCE_TASK_DONE,
                now,
            )?;
            comments::reconcile_comments_for_task(conn, &rev.id, comments::CommentReconcileOutcome::Resolved, now)?;
            tracing::info!(
                revision_id = %rev.id,
                chain_root_id,
                created_via = %rev.created_via,
                "{log_prefix}: pr_review revision already delivered by a completed implementation; marked done without minting a followup",
            );
            return Ok(());
        }
    }

    if is_pr_review {
        // The revision row is already the one work item materialised from
        // this review execution. Re-keying it into a standalone
        // followup/chore keeps that identity and provenance intact;
        // inserting a second row here was the duplicate-mint path that raced
        // a re-review after the first worker had finished. The dispatcher
        // will use the new kind on its next pass. Construction is shared
        // with the verdict applier's merged-origin insert so both producers
        // write the same kind/provenance/description rewrite.
        let (rows_changed, new_kind) =
            convert_revision_to_review_findings_followup(conn, rev, chain_root_id, now, is_wip)?;
        let new_kind = new_kind.as_str();
        // Not a duplicate-mint avoidance — this IS the single mint for this
        // review execution, so the ordinary path logs at info. Zero rows
        // changed means the guard didn't match (row already tombstoned, or
        // already converted by a concurrent sweep) — that is distinct from
        // an ordinary conversion and must not claim one happened.
        if rows_changed > 0 {
            tracing::info!(
                review_execution = %rev.created_via,
                task_id = %rev.id,
                new_kind,
                chain_root_id,
                is_wip,
                "{log_prefix}: pr_review revision converted in place to {new_kind} (parent PR merged/closed); \
                 one work item preserved per review execution",
            );
        } else {
            tracing::info!(
                review_execution = %rev.created_via,
                task_id = %rev.id,
                new_kind,
                chain_root_id,
                is_wip,
                "{log_prefix}: pr_review revision conversion skipped; row already resolved (tombstoned or \
                 converted by a concurrent pass)",
            );
        }
        return Ok(());
    }

    // Human-filed and engine-auto revisions: convert to a standalone chore.
    // Only non-moot, non-pr_review revisions reach here — the pr_review case
    // always returns above. A pre-resume split continuation also carries its
    // wait, remaining scope, project membership, and parking onto that chore
    // so the replacement starts when the prerequisite completes. That transfer
    // is the `split_prerequisite_resume` flag: off keeps the previous
    // conversion (standalone non-autostart chore, wait dropped, no project,
    // not parked).
    let waiting_split = crate::split_prerequisite_resume::enabled(conn)?
        && crate::split_prerequisite_resume::is_waiting_split_continuation(rev);
    let split_wait =
        waiting_split && !crate::split_prerequisite_resume::split_wait_prerequisites(conn, rev)?.is_empty();
    let root = query_task(conn, chain_root_id)?;
    let description = if waiting_split {
        root.as_ref()
            .map(|root| crate::split_prerequisite_resume::successor_description(rev, root))
            .unwrap_or_else(|| rev.description.clone())
    } else {
        rev.description.clone()
    };
    let project_id = if waiting_split {
        rev.project_id
            .as_deref()
            .or(root.as_ref().and_then(|root| root.project_id.as_deref()))
    } else {
        None
    };
    let new_chore = insert_chore_with_project_in_tx(
        conn,
        CreateChoreInput::builder()
            .product_id(rev.product_id.clone())
            .autostart(is_wip || waiting_split)
            .force_duplicate(true)
            .name(rev.name.clone())
            .created_via(CREATED_VIA_ENGINE_AUTO)
            .maybe_description(Some(description))
            .maybe_effort_level(rev.effort_level)
            .maybe_model_override(rev.model_override.clone())
            // Never `critical`: the escape hatch is human-granted per row.
            .maybe_priority(Some(super::critical_priority::inherited_priority(&rev.priority)))
            .maybe_repo_remote_url(rev.repo_remote_url.clone())
            .build(),
        project_id,
        boss_protocol::CreationTrigger::PreservedRevision {
            revision_id: rev.id.clone(),
            chain_root_id: chain_root_id.to_owned(),
        },
    )?;
    if waiting_split {
        crate::parking::copy_effective_parking(conn, &rev.id, &new_chore.id, now)?;
        crate::split_prerequisite_resume::transfer_split_wait(pending, conn, &rev.id, &new_chore.id, now, false)?;
        if split_wait && crate::parking::upkeep_eligible(conn, &new_chore.id)? {
            crate::prerequisite_question::queue_continuation_for_execution(
                conn,
                &new_chore,
                "",
                ExecutionStatus::WaitingDependency,
            )?;
        }
    }

    let archived_reason = parent_close_superseded_reason(&new_chore.id);
    if archive_revision_task_as_actor(
        conn,
        pending,
        &rev.id,
        now,
        ArchiveProvenance::new(archive_mechanism, &archived_reason),
        "engine",
    )? > 0
    {
        cascade_dependents_after_prereq_status_change(pending, conn, &rev.id, "archived", now)?;
    }
    tracing::info!(
        revision_id = %rev.id,
        new_chore_id = %new_chore.id,
        new_chore_kind = %new_chore.kind,
        chain_root_id,
        is_wip,
        split_wait,
        "{log_prefix}: revision converted to standalone chore (parent PR merged; will {})",
        if is_wip {
            "auto-dispatch"
        } else if split_wait {
            "wait for the split prerequisite"
        } else {
            "stay in backlog"
        },
    );
    Ok(())
}

/// Reconcile every pending revision in the chain when the parent PR merges
/// or closes externally.  The three cases handled here mirror the design doc:
///
/// 1. **Moot kinds** (`merge-conflict:*` / `ci-fix:*`) — the PR could not have
///    merged without those issues being resolved.  Archive silently; no
///    follow-up is needed.
///
/// 2. **Non-moot, active (WIP)** — the worker was mid-flight but the PR target
///    is gone. Human-filed revisions become standalone autostart chores;
///    PR-review revisions become followups in place so the review execution
///    still owns exactly one work item. The in-flight execution is stopped by
///    the merge-poller's `stop_active_revision_executions` call that runs
///    immediately after this function returns.
///
/// 3. **Non-moot, in backlog** (`todo` / `blocked` for another reason) — the
///    work hasn't started yet. Human-filed revisions become standalone
///    non-autostart chores; PR-review revisions become non-autostart
///    followups in place. When `split_prerequisite_resume` is on, an
///    engine-auto split continuation still waiting on its prerequisite
///    becomes an autostart chore that keeps that wait and the saved
///    remaining scope. Off restores the previous conversion.
///
/// `in_review` revisions are handled by [`flip_in_review_revisions_to_done`]
/// (their commit rode the PR to merge).  `done`/`archived` revisions and
/// revisions already blocked with `parent_pr_closed` are skipped outright.
/// The moot-vs-convert decision itself lives in
/// [`resolve_revision_on_parent_close`], shared with the dispatch-time
/// catch-up gate in `reconcile_revision_execution` so both paths always
/// reach the same conclusion.
///
/// Archiving a revision here also tombstones it (`deleted_at`, see
/// [`archive_revision_task_as_actor`]). Because the tombstone lands in the same
/// UPDATE as the archive, [`collect_chain_revision_ids`]'s
/// `deleted_at IS NULL` filter can no longer find these rows after this
/// function returns — callers that must still locate a just-archived
/// revision (e.g. the merge poller stopping its in-flight execution) use
/// [`collect_chain_revision_ids_including_deleted`] instead.
pub fn block_pending_revisions_on_parent_close(
    pending: &mut PendingEvents,
    conn: &Connection,
    chain_root_id: &str,
    now: &str,
) -> Result<()> {
    let revision_ids = collect_chain_revision_ids(conn, chain_root_id)?;
    if revision_ids.is_empty() {
        return Ok(());
    }
    for rev_id in &revision_ids {
        let Some(rev) = query_task(conn, rev_id)? else {
            continue;
        };
        if matches!(
            rev.status,
            TaskStatus::Done | TaskStatus::Archived | TaskStatus::InReview
        ) {
            continue;
        }
        if rev.status == TaskStatus::Blocked && rev.blocked_reason.as_deref() == Some("parent_pr_closed") {
            continue;
        }

        // Drop any not-yet-live execution row before archiving the task.
        // One operation so the archive/status row is listed with the abandonment.
        let operation = crate::task_status_audit::begin_operation_on(conn)?;
        abandon_pending_executions(
            pending,
            conn,
            rev_id,
            now,
            crate::task_status_audit::abandon_cause::PARENT_CLOSE_SWEEP,
        )?;

        resolve_revision_on_parent_close(
            pending,
            conn,
            &rev,
            chain_root_id,
            now,
            "block_pending_revisions",
            ARCHIVE_MECHANISM_PARENT_CLOSE_SWEEP,
        )?;
        operation.end()?;
    }
    Ok(())
}

/// Raise (or reuse, if one is already open) an attention item flagging
/// that the engine auto-archived `revision_id` as moot rather than
/// leaving the operator to discover the silent state change on their own.
/// Idempotent per open item: a revision is only archived once per chain
/// event, so this simply avoids piling up duplicates if the archival path
/// is re-entered (e.g. a retried transaction after a crash).
///
/// Binds [`REVISION_ARCHIVED_ATTENTION_KIND`] rather than re-spelling the
/// kind string, so the registry and the producer cannot drift apart.
///
/// [`REVISION_ARCHIVED_ATTENTION_KIND`]: boss_engine_storage_values::attention_kinds::REVISION_ARCHIVED_ATTENTION_KIND
pub fn record_revision_archived_attention(
    conn: &Connection,
    revision_id: &str,
    title_suffix: &str,
    body: &str,
) -> Result<()> {
    let kind = boss_engine_storage_values::attention_kinds::REVISION_ARCHIVED_ATTENTION_KIND;
    require_registered_attention_kind(kind)?;
    if reraise_open_work_item_attention(conn, revision_id, kind)?.is_some() {
        return Ok(());
    }
    let id = next_id("attn");
    let now = now_string();
    let title = format!("Revision {revision_id} auto-archived: {title_suffix}");
    conn.execute(
        "INSERT INTO work_attention_items (
            id, execution_id, work_item_id, kind, status, title, body_markdown, created_at, resolved_at,
            last_raised_at
         ) VALUES (?1, NULL, ?2, ?3, 'open', ?4, ?5, ?6, NULL, ?6)",
        params![id, revision_id, kind, title, body, now],
    )?;
    Ok(())
}

/// Cascade a parent chore/project_task's `project_id` onto every revision in
/// its chain, transitively. A revision's project membership is derived from
/// its parent at mint time (see `insert_revision_in_tx`) and it has no
/// independent project identity — the CLI refuses to reassign a revision's
/// `project_id` directly (see `is_movable_project_membership_kind`). Moving
/// the parent's project must keep that invariant true for every revision
/// already minted against it, or the direct-reassignment refusal makes the
/// resulting divergence permanently unfixable through the CLI.
///
/// `project_id` is the parent's new value (`None` clears membership). Called
/// unconditionally whenever a `project_id` patch is present — including a
/// no-op re-application of the parent's current value — so re-running
/// `--set-project` with the project it already has is the repair path for
/// any revision that drifted out of sync before this cascade existed.
///
/// Must run in the same transaction as the parent's own `project_id` write:
/// a cascade that only partially lands would recreate exactly the
/// divergence this closes.
pub(crate) fn cascade_project_id_to_revisions(
    conn: &Connection,
    root_id: &str,
    project_id: Option<&str>,
    now: &str,
) -> Result<()> {
    // Tombstoned revisions still inherit their parent's project membership:
    // an independently deleted revision may later be restored, and must not
    // come back carrying a stale project_id.
    let revision_ids = collect_chain_revision_ids_including_deleted(conn, root_id)?;
    for rev_id in &revision_ids {
        conn.execute(
            "UPDATE tasks SET project_id = ?2, updated_at = ?3 WHERE id = ?1 AND kind = 'revision'",
            params![rev_id, project_id, now],
        )?;
    }
    // Membership triggers may have stamped `parked_at` on the cascaded
    // revisions; flush so the ledger matches the row in this transaction.
    crate::parking::flush_parked_at_ledger(conn)?;
    Ok(())
}

/// Whether any revision that [`cascade_priority_to_open_revisions`] would
/// overwrite is currently `critical`.
pub(crate) fn has_open_critical_revision(conn: &Connection, root_id: &str) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT priority FROM tasks
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
    )?;
    for rev_id in collect_chain_revision_ids(conn, root_id)? {
        let priority: Option<String> = stmt.query_row([&rev_id], |row| row.get(0)).optional()?;
        if priority.is_some_and(|p| crate::critical_priority::is_critical(&p)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Propagate a chain root's priority to every open (non-deleted, non-terminal)
/// revision in its chain.
///
/// Rule: when a parent (chain root) changes priority, every open revision in the
/// chain (`deleted_at IS NULL` and `status NOT IN ('done', 'archived')`)
/// follows it, including `critical` and its provenance (`critical_set_by`,
/// `critical_set_at`). Terminal (`done`, `archived`) and soft-deleted revisions
/// retain their historical priority.
pub(crate) fn cascade_priority_to_open_revisions(
    conn: &Connection,
    root_id: &str,
    priority: &str,
    critical_set_by: Option<&str>,
    critical_set_at: Option<&str>,
    now: &str,
) -> Result<Vec<String>> {
    let revision_ids = collect_chain_revision_ids(conn, root_id)?;
    let mut updated = Vec::new();
    for rev_id in revision_ids {
        let rows = conn.execute(
            "UPDATE tasks
             SET priority = ?2,
                 critical_set_by = ?3,
                 critical_set_at = ?4,
                 updated_at = ?5
             WHERE id = ?1
               AND kind = 'revision'
               AND deleted_at IS NULL
               AND status NOT IN ('done', 'archived')",
            params![rev_id, priority, critical_set_by, critical_set_at, now],
        )?;
        if rows > 0 {
            updated.push(rev_id);
        }
    }
    Ok(updated)
}

/// Refuse a manual status change that the engine would immediately revert:
/// moving a `revision` task off `archived` when its chain root's PR has
/// already merged or closed. `reconcile_revision_execution`'s dispatch-time
/// catch-up gate re-evaluates every non-terminal revision against its chain
/// root on the very next reconcile tick and snaps a moot one straight back
/// to `archived` — so accepting the move here would report "Moved task"
/// success and then silently undo it (see proj_18be59fc8d8b2440_363's
/// incident writeup). Refusing up front makes the futility visible instead
/// of discoverable only after the fact.
///
/// Scoped to `revision` tasks only: chores/tasks archived by a human (or by
/// any path other than the chain-root reconciler) do not have this
/// "the engine will re-decide the status on the next tick" property, so a
/// manual reopen of those rows sticks and must not be blocked here.
pub(crate) fn refuse_manual_move_off_archived_moot_revision(
    conn: &Connection,
    task_id: &str,
    kind: &TaskKind,
    previous_status: &TaskStatus,
    new_status: &TaskStatus,
) -> Result<()> {
    if *kind != TaskKind::Revision || *previous_status != TaskStatus::Archived || *new_status == TaskStatus::Archived {
        return Ok(());
    }
    let Some(chain_root) = get_chain_root_task(conn, task_id)? else {
        return Ok(());
    };
    if matches!(chain_root.status, TaskStatus::Done | TaskStatus::Archived) {
        bail!(
            "cannot move {task_id} to {}: its parent PR (chain root {}, now `{}`) already merged or \
             closed, which makes this revision moot — the engine will archive it again on the next \
             reconcile tick. Create a new chore for the outstanding work instead.",
            new_status.as_str(),
            chain_root.id,
            chain_root.status.as_str(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::create_test_product;
    use std::path::PathBuf;

    // ── is_moot_revision_kind ───────────────────────────────────────────
    // Only the two engine-managed prefixes that self-resolve before a
    // merge are moot; everything else is not.

    #[test]
    fn is_moot_true_for_merge_conflict_and_ci_fix() {
        assert!(
            is_moot_revision_kind(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}att_123")),
            "merge-conflict revisions are moot once the parent PR merges"
        );
        assert!(
            is_moot_revision_kind(&format!("{CREATED_VIA_CI_FIX_PREFIX}att_456")),
            "ci-fix revisions are moot once the parent PR merges"
        );
    }

    #[test]
    fn is_moot_false_for_non_moot_kinds() {
        assert!(!is_moot_revision_kind(CREATED_VIA_ATTENTION));
        assert!(!is_moot_revision_kind(CREATED_VIA_ENGINE_AUTO));
        assert!(!is_moot_revision_kind(&format!(
            "{CREATED_VIA_DOC_COMMENT_PREFIX}c_789"
        )));
        assert!(!is_moot_revision_kind("something-unrelated"));
    }

    // ── chain_root cycle guard ──────────────────────────────────────────

    /// A genuine parent-pointer cycle (A→B→A) would loop forever without
    /// the `MAX_CHAIN_DEPTH` cap. Assert that the walk terminates and
    /// returns one of the reachable ids rather than hanging — resilience
    /// behavior observed only through the returned value.
    #[test]
    fn chain_root_terminates_on_parent_pointer_cycle() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        let product = create_test_product(&db);
        let conn = db.connect().unwrap();

        // Two revision rows whose parent pointers loop back on each other.
        // `parent_task_id` carries no enforced FK (see the orphan case in
        // work/tests/t06.rs), so we can insert the mutual references directly.
        let a = next_id("task");
        let b = next_id("task");
        let now = now_string();
        for (id, parent) in [(&a, &b), (&b, &a)] {
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
                     VALUES (?1, ?2, 'revision', 'cycle', '', 'todo', ?3, ?3, ?4)",
                params![id, product.id, now, parent],
            )
            .unwrap();
        }

        let root = chain_root(&conn, &a).unwrap();
        assert!(
            root == a || root == b,
            "a corrupt parent cycle must terminate at a reachable id, got {root}"
        );
    }

    #[test]
    fn cycle_root_walk_cte_uses_the_shared_depth_bound() {
        let sql = cycle_root_walk_cte("t.status = 'active'");
        assert!(
            sql.contains(&format!("walk.depth < {CYCLE_ROOT_WALK_SQL_DEPTH_BOUND}")),
            "shared CTE must splice CYCLE_ROOT_WALK_SQL_DEPTH_BOUND, got {sql}"
        );
        assert!(
            !sql.contains("walk.depth < 64"),
            "the SQL bound is MAX_CHAIN_DEPTH-1 so the walk cannot emit depth 64"
        );
        assert!(sql.contains("WHERE t.status = 'active'"));
        assert!(sql.contains("w.current_id AS cycle_root_id"));
    }
}
