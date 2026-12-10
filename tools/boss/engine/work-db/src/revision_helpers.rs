use super::board_review_cache::BoardReviewCache;
use super::*;
use boss_protocol::ReviewStage;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Last diagnosed conflict paths on the PR owned by this revision's root.
    /// These are context, not a substitute for a fresh mergeability probe.
    pub fn revision_conflicting_files(&self, task_id: &str) -> Result<Vec<String>> {
        let root = self
            .get_revision_chain_root_task_id(task_id)
            .unwrap_or_else(|| task_id.to_owned());
        let Some(attempt) = self.latest_conflict_resolution_for_work_item(&root)? else {
            return Ok(Vec::new());
        };
        let diagnosis = attempt
            .conflict_diagnosis
            .as_deref()
            .and_then(|json| serde_json::from_str::<boss_conflict_diagnosis::ConflictDiagnosis>(json).ok());
        Ok(diagnosis
            .map(|diagnosis| diagnosis.files.into_iter().map(|file| file.path).collect())
            .unwrap_or_default())
    }

    /// Resolve review context without binding a revision to a PR of its own.
    pub fn pr_url_for_review(&self, item: &WorkItem) -> Option<String> {
        match item {
            WorkItem::Task(task) | WorkItem::Chore(task) => task
                .pr_url
                .as_deref()
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    (task.kind == TaskKind::Revision)
                        .then(|| self.get_revision_chain_root_pr_url(&task.id))
                        .flatten()
                }),
            _ => None,
        }
    }

    /// For a `revision` task, walk the parent chain to the chain root and
    /// return the chain root's bound `pr_url`, or `None` if the chain root
    /// cannot be resolved or has no bound PR yet.
    ///
    /// This is the authoritative fallback for completion-handler code that
    /// needs the bound PR URL but cannot rely on `execution.pr_url` (e.g.
    /// executions created before `pr_url` was reliably stamped at dispatch
    /// time). It mirrors the lookup performed by `reconcile_revision_execution`
    /// so the completion handler and the dispatcher always agree on which PR
    /// the revision belongs to.
    pub fn get_revision_chain_root_pr_url(&self, task_id: &str) -> Option<String> {
        let conn = self.connect().ok()?;
        get_chain_root_task(&conn, task_id)
            .ok()
            .flatten()
            .and_then(|t| t.pr_url)
            .filter(|u| !u.is_empty())
    }

    /// For a `revision` task, walk the parent chain to the chain root and
    /// return the chain root task's id — the row the merge poller actually
    /// reads/writes `pr_mergeable_state` / `pr_merge_state_status` /
    /// `pr_head_sha` / `pr_state_polled_at` for, since only the chain root
    /// carries a bound `pr_url`. Used by `app::pr_status` so a revision
    /// worker's `boss pr status`/`--refresh` reads and persists against the
    /// same row the poller sweeps, instead of the revision task's own row
    /// (which never has PR-state columns populated).
    pub fn get_revision_chain_root_task_id(&self, task_id: &str) -> Option<String> {
        let conn = self.connect().ok()?;
        get_chain_root_task(&conn, task_id).ok().flatten().map(|t| t.id)
    }
}

/// Return the id of the last unfinished revision in dependency order that is a
/// descendant of `root_id`, or `None` when the chain has no prior live
/// revision.
///
/// This is used by [`assert_parent_revisable_and_insert_as_actor`] to find the
/// "tail" of the revision chain so the new revision can be automatically
/// gated on it, serialising back-to-back revisions targeting the same PR.
///
/// Live writer = [`live_chain_writer_sql`]: `todo` / `active`, or `blocked`
/// waiting on a prerequisite or other recoverable halt, including a
/// terminal halt (`worker_failed`, `spawning_attempt_retired_unsuccessfully`)
/// that still has a non-terminal execution. A halted revision with no live
/// execution is skipped — gating a later revision on it queues forever.
/// Parent PR CI is not part of the predicate; a dead halt holds no branch
/// state whether the head is green, red, or unknown.
/// `in_review` without a pending or live implementation is **not** live:
/// that worker already pushed and stopped. Gating a new fix on it waits for the parent PR to
/// merge, which a conflicting PR cannot do. `done` / `archived` are finished.
///
/// The recursive CTE walks `parent_task_id` links one level at a time,
/// starting from direct children of `root_id`.  Depth is capped at 64 by
/// the CTE's `UNION ALL` termination condition (no infinite loop in
/// well-formed data; the engine never creates cycles).
pub(crate) fn find_latest_active_revision_in_chain(conn: &Connection, root_id: &str) -> Result<Option<String>> {
    let live = live_chain_writer_sql("t");
    let live_successor = live_chain_writer_sql("next");
    let id: Option<String> = conn
        .query_row(
            &format!(
                "WITH RECURSIVE chain(id) AS (
                SELECT id
                FROM tasks
                WHERE parent_task_id = ?1
                  AND kind = 'revision'
                  AND deleted_at IS NULL
              UNION ALL
                SELECT t.id
                FROM tasks t
                JOIN chain c ON t.parent_task_id = c.id
                WHERE t.kind = 'revision'
                  AND t.deleted_at IS NULL
            )
            SELECT c.id
            FROM chain c
            JOIN tasks t ON t.id = c.id
            WHERE {live}
              AND NOT EXISTS (
                  SELECT 1 FROM work_item_dependencies d
                  JOIN chain successor ON successor.id = d.dependent_id
                  JOIN tasks next ON next.id = successor.id
                  WHERE d.prerequisite_id = c.id AND d.relation = 'blocks'
                    AND {live_successor}
              )
            ORDER BY c.id DESC
            LIMIT 1"
            ),
            params![root_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(id)
}

/// Run the create-time gate and, on success, insert a `kind = 'revision'`
/// task row atomically. This is the single point of truth for the invariant
/// "kind = revision ⇒ parent_task_id IS the chain root (non-revision) AND
/// that root has an open PR".
///
/// Gate order (per revision-tasks.md §Q4):
/// 1. Resolve `input.parent_task_id` to a real task; walk to chain root.
///    Callers may pass a revision (manual `create-revision --parent <rev>`,
///    PR-review / CI / conflict producers against a revision work item);
///    the stored `parent_task_id` is always the chain root so revision
///    chains stay flat. Sequencing of back-to-back revisions is
///    via dependency edges on the chain tail, not nested parents.
/// 2. If chain root has no `pr_url` → [`RevisionGateError::NoPr`].
/// 3. If chain root `status == "done"` → [`RevisionGateError::Merged`] (PR merged = task done).
/// 4. Otherwise call `pr_checker.check(pr_url)` for the live state:
///    `Merged` → merged error; `ClosedUnmerged` → closed error; `Open` → insert.
pub(crate) fn assert_parent_revisable_and_insert_as_actor(
    pending: &mut PendingEvents,
    conn: &Connection,
    input: CreateRevisionInput,
    pr_checker: &dyn PrStateChecker,
    actor: &str,
) -> Result<Task> {
    assert_parent_revisable_and_insert_as_actor_with_provenance(pending, conn, input, pr_checker, actor, None)
}

pub(crate) struct RevisionInsertOptions<'a> {
    pub(crate) actor: &'a str,
    pub(crate) provenance: Option<&'a str>,
    pub(crate) creation_provenance: Option<&'a crate::work_provenance::CreationProvenance>,
    pub(crate) hold_merge_intent_for_review_fix: bool,
}

pub(crate) fn assert_parent_revisable_and_insert_as_actor_with_provenance(
    pending: &mut PendingEvents,
    conn: &Connection,
    input: CreateRevisionInput,
    pr_checker: &dyn PrStateChecker,
    actor: &str,
    provenance: Option<&str>,
) -> Result<Task> {
    assert_parent_revisable_and_insert_inner(
        pending,
        conn,
        input,
        pr_checker,
        RevisionInsertOptions {
            actor,
            provenance,
            creation_provenance: None,
            hold_merge_intent_for_review_fix: false,
        },
    )
}

pub(crate) fn assert_parent_revisable_and_insert_with_creation_provenance(
    pending: &mut PendingEvents,
    conn: &Connection,
    input: CreateRevisionInput,
    pr_checker: &dyn PrStateChecker,
    actor: &str,
    provenance: Option<&str>,
    creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
) -> Result<Task> {
    assert_parent_revisable_and_insert_inner(
        pending,
        conn,
        input,
        pr_checker,
        RevisionInsertOptions {
            actor,
            provenance,
            creation_provenance,
            hold_merge_intent_for_review_fix: false,
        },
    )
}

pub(crate) fn assert_parent_revisable_and_insert_inner(
    pending: &mut PendingEvents,
    conn: &Connection,
    input: CreateRevisionInput,
    pr_checker: &dyn PrStateChecker,
    options: RevisionInsertOptions<'_>,
) -> Result<Task> {
    let RevisionInsertOptions {
        actor,
        provenance,
        creation_provenance,
        hold_merge_intent_for_review_fix,
    } = options;
    // A review execution (legacy) or review-verdict proposal (batch) is the
    // idempotency key for materialising its findings. The finalizer / applier
    // normally reaches this function once, but a repeated Stop/reconciliation
    // or apply path must not mint another work item from the same result.
    // Check before the parent/PR gate so a retry remains a no-op even when
    // the original materialisation has since been completed, converted to a
    // followup, or its parent PR has merged.
    if let Some(created_via) = input
        .created_via
        .as_deref()
        .map(str::trim)
        .filter(|value| value.starts_with(CREATED_VIA_PR_REVIEW_PREFIX))
        && let Some(existing) = existing_review_findings_work_item(conn, created_via)?
    {
        tracing::warn!(
            created_via,
            existing_task_id = %existing.id,
            existing_kind = %existing.kind,
            existing_status = %existing.status,
            existing_deleted = existing.deleted_at.is_some(),
            "pr_review findings materialisation already exists; duplicate mint is a no-op",
        );
        return Ok(existing);
    }

    // ── 1. Resolve parent and chain root ────────────────────────────────────
    let parent_id = resolve_task_id_from_selector(conn, &input.parent_task_id)?;
    let root_id = chain_root(conn, &parent_id)?;
    let root = query_task(conn, &root_id)?.with_context(|| format!("chain root {root_id} not found"))?;

    // ── 2. No PR → reject ───────────────────────────────────────────────────
    let pr_url = match &root.pr_url {
        None => return Err(anyhow::Error::new(RevisionGateError::no_pr(&root))),
        Some(url) => url.clone(),
    };

    // ── 3. Cached: task done → PR merged ────────────────────────────────────
    if root.status == TaskStatus::Done {
        return Err(anyhow::Error::new(RevisionGateError::merged(&root, &pr_url)));
    }

    // ── 4. Live probe for Open vs ClosedUnmerged ────────────────────────────
    match pr_checker.check(&pr_url)? {
        PrOpenState::Merged => {
            return Err(anyhow::Error::new(RevisionGateError::merged(&root, &pr_url)));
        }
        PrOpenState::ClosedUnmerged => {
            return Err(anyhow::Error::new(RevisionGateError::closed(&root, &pr_url)));
        }
        PrOpenState::Open => {}
    }

    // ── 5. Find chain tail for auto-sequencing ──────────────────────────────
    // Snapshot the latest non-done revision for this chain root *before*
    // inserting the new one. The new revision will be gated on this tail
    // so that back-to-back revisions targeting the same PR — including
    // merge-conflict revisions — always execute in FIFO order rather than
    // jumping ahead of existing revisions or racing as concurrent workers.
    // Only an explicit progression `supersede-revision` rebase replacement
    // (`progression:rebase:*`) reorders stuck automatic work.
    let is_progression_rebase = input.created_via.as_deref().is_some_and(|source| {
        source
            .trim()
            .starts_with(boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX)
    });
    let chain_tail_id = if is_progression_rebase {
        None
    } else {
        find_latest_active_revision_in_chain(conn, &root_id)?
    };

    // ── 6. Insert revision ──────────────────────────────────────────────────
    // Always parent to the chain root (never to another revision). Callers
    // may have passed a revision as `--parent`; reparenting here is what
    // keeps every automatic and manual producer flat under the original
    // work item so the UI's direct-child rollup sees the whole chain.
    let now = now_string();
    let depends_on = input.depends_on.clone();
    crate::merge_intent::prepare_merge_intent_for_review_revision_in_tx(
        conn,
        &root_id,
        &pr_url,
        input.created_via.as_deref().unwrap_or(""),
        hold_merge_intent_for_review_fix,
    )?;
    let new_revision = insert_revision_in_tx_with_creation_provenance(
        conn,
        input,
        &root_id,
        &root,
        actor,
        provenance,
        creation_provenance,
    )?;

    // ── 7. Caller-supplied `--depends-on` gate ──────────────────────────────
    // Declared atomically with the row insert, same as `task create` /
    // `chore create` — this also performs the engine auto-block, so a
    // caller-supplied prerequisite gates the revision immediately.
    // `new_revision` was just inserted in this same transaction, so it can't
    // yet have a live execution attached — `add_dependency_edge_in_tx`'s
    // cancelled-execution channel is guaranteed empty here (mirrors the
    // create-time-dependency invariant documented on `insert_helpers::
    // apply_create_time_dependencies`).
    apply_create_time_dependencies(conn, &new_revision.id, &depends_on, &now)?;

    // ── 8. Auto-gate: block new revision on chain tail ───────────────────────
    // When a prior unfinished revision exists, the new one must wait for it
    // before the dispatcher can run it. This prevents two workers from
    // committing to the same PR branch simultaneously and ensures a later
    // revision never jumps ahead of an existing one.
    let has_root_writer_gate = new_revision.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX)
        && super::revision_sequencing::has_writer(conn, &root_id)?;
    if has_root_writer_gate {
        // FIFO orders revisions, but a root writer also owns the same branch.
        // Preserve its exclusion gate without reordering any queued revision.
        deps::insert_edge(conn, &new_revision.id, &root_id, RELATION_BLOCKS, &now)?;
        maybe_engine_block_dependent(pending, conn, &new_revision.id, &now)?;
    }
    let has_chain_tail_gate = chain_tail_id.is_some() || is_progression_rebase || has_root_writer_gate;
    if is_progression_rebase {
        super::revision_sequencing::prioritize_progression_rebase(pending, conn, &new_revision.id, &root_id, &now)?;
    }
    if let Some(tail_id) = chain_tail_id {
        deps::insert_edge(conn, &new_revision.id, &tail_id, RELATION_BLOCKS, &now)?;
        // `new_revision` was just inserted in this same transaction, so it
        // can't yet have a live execution attached — the cancelled-execution
        // channel here is guaranteed empty (same invariant as above).
        maybe_engine_block_dependent(pending, conn, &new_revision.id, &now)?;
    }

    // ── 9. Create the initial execution row now ─────────────────────────────
    // Every other creation path (`task create`, `chore create`, …) gets its
    // first execution from the caller's immediate follow-up `RequestExecution`
    // call (the macOS app and CLI both fire it right after the create RPC
    // returns). `create_revision` has no such follow-up for its engine-
    // triggered callers (conflict_watch, ci_watch): those spawn a revision
    // from a background sweep with no client on the other end to issue the
    // follow-up. Without this, the row sat in `todo` (or `blocked`) with zero
    // `work_executions` rows until the periodic dep-unblock sweep's stuck-
    // execution rescue happened to notice it on its next ≤30s pass — see
    // `dep_unblock_sweep.rs`'s Part B, which was never meant to be the
    // primary dispatch path. Reconciling here, inside the same transaction as
    // the insert and the gates above, closes that gap for every caller
    // (engine-triggered and human/CLI alike) instead of just the reported one.
    //
    // `reconcile_revision_execution` runs its own gating check
    // (`deps::gating_prereqs_for`), so this is safe to call unconditionally
    // once the gates above have been applied: a gated revision (chain-tail or
    // caller `--depends-on`) is born with a `waiting_dependency` execution —
    // promoted the normal way once its prerequisite clears — while an
    // ungated one is born `ready` immediately. `task_accepts_execution` keeps
    // this in step with `autostart = false`: that flag means "create the row
    // but do not auto-dispatch," so no execution is created here and the
    // caller must explicitly start it later, exactly as today.
    if task_accepts_execution(&new_revision) {
        let mut result = ExecutionReconcileResult::default();
        reconcile_revision_execution(pending, conn, &mut result, &new_revision)?;
    }

    if has_chain_tail_gate || !depends_on.is_empty() {
        // Re-read the row so the caller sees the updated status.
        let mut refreshed = query_task(conn, &new_revision.id)?
            .with_context(|| format!("missing revision after auto-block: {}", new_revision.id))?;
        crate::work_provenance::attach_single(conn, &mut refreshed, "assert_parent_revisable_and_insert");
        return Ok(refreshed);
    }

    Ok(new_revision)
}

/// Resolve a caller-supplied task selector (full `task_<hex>` id, `T<n>`
/// short id, or bare primary id) to the primary `tasks.id`. For now only
/// full ids are supported; short-id resolution requires the product scope
/// which the engine RPC can carry. Extended when needed.
pub(crate) fn resolve_task_id_from_selector(conn: &Connection, selector: &str) -> Result<String> {
    let trimmed = selector.trim();
    // Full typed id
    if trimmed.starts_with("task_") {
        if !row_exists(
            conn,
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND deleted_at IS NULL)",
            &[&trimmed],
        )? {
            bail!("unknown task: {trimmed}");
        }
        return Ok(trimmed.to_owned());
    }
    bail!(
        "unsupported selector {trimmed:?}; pass the full task id (task_<hex>). \
         Short-id (T<n>) resolution is done by the CLI before sending the RPC."
    )
}

// ── Revision projection helpers ─────────────────────────────────────────────

/// Derive `revision_seq` and `revision_parent_pr_url` for every revision task
/// in `tasks` and return the annotated list.
///
/// Algorithm:
/// 1. Build a lookup of all task IDs → (kind, parent_task_id, pr_url) from
///    both `tasks` and `chores` (the chain root can be a chore).
/// 2. For each revision, walk `parent_task_id` links until a non-revision
///    ancestor is reached — that is the chain root.
/// 3. Group revisions by chain-root ID; sort each group by `created_at ASC`
///    (creation order = R<n> order).
/// 4. Assign 1-based sequence numbers within each group and set
///    `revision_parent_pr_url` from the chain root's `pr_url`.
///
/// Capped at a chain depth of 20 to protect against cycles in corrupt data.
/// Minimal chain-root and sibling metadata needed by
/// [`attach_revision_projections_with_context`] when deriving `revision_seq`
/// and `revision_parent_pr_url` for a subset of board cards whose chain root
/// or folded predecessor revisions are omitted (e.g. in a collapsed Done
/// bucket).
#[derive(Debug, Clone)]
pub(crate) struct RevisionChainRow {
    pub(crate) id: String,
    pub(crate) kind: TaskKind,
    pub(crate) parent_task_id: Option<String>,
    pub(crate) pr_url: Option<String>,
    pub(crate) created_at: String,
}

// Probe the requested IDs and each descendant's parent, not the product's
// rows. Without statistics SQLite can prefer tasks_product_idx for every
// family member, following large description overflow pages on every probe.
// Keep the final family IDs outside the task lookup for the same reason.
pub(crate) const REVISION_CHAIN_CONTEXT_SQL: &str = "WITH RECURSIVE
           ancestors(id, parent_task_id, depth) AS (
             SELECT id, parent_task_id, 0 FROM tasks INDEXED BY sqlite_autoindex_tasks_1
              WHERE product_id = ?1 AND deleted_at IS NULL AND status != 'archived'
                AND id IN (SELECT value FROM json_each(?2))
             UNION
             SELECT t.id, t.parent_task_id, a.depth + 1
               FROM tasks t
               JOIN ancestors a ON t.id = a.parent_task_id
              WHERE t.product_id = ?1 AND t.deleted_at IS NULL AND t.status != 'archived'
                AND a.depth < 20
           ),
           family(id, depth) AS (
             SELECT id, 0 FROM ancestors
             UNION
             SELECT t.id, f.depth + 1
               FROM tasks t INDEXED BY idx_tasks_parent_kind_id
               JOIN family f ON t.parent_task_id = f.id
              WHERE t.product_id = ?1 AND t.deleted_at IS NULL AND t.status != 'archived'
                AND f.depth < 20
           )
         SELECT t.id, t.kind, t.parent_task_id, t.pr_url, t.created_at
           FROM (SELECT DISTINCT id FROM family) f
           CROSS JOIN tasks t ON t.id = f.id
          WHERE t.product_id = ?1 AND t.deleted_at IS NULL AND t.status != 'archived'";

/// Load compact ancestor and sibling rows for every revision in `tasks` whose
/// chain may extend outside `tasks`/`chores`. Returns immediately with zero
/// SQL queries when `tasks` contains no revisions.
pub(crate) fn load_revision_chain_context(
    conn: &Connection,
    product_id: &str,
    tasks: &[Task],
    chores: &[Task],
) -> Result<Vec<RevisionChainRow>> {
    let rev_ids: Vec<&str> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Revision)
        .map(|t| t.id.as_str())
        .collect();
    if rev_ids.is_empty() {
        return Ok(Vec::new());
    }
    let present: HashSet<&str> = tasks.iter().chain(chores.iter()).map(|t| t.id.as_str()).collect();
    let rev_ids_json = serde_json::to_string(&rev_ids)?;
    let mut stmt = conn.prepare(REVISION_CHAIN_CONTEXT_SQL)?;
    let rows = collect_rows(stmt.query_map(params![product_id, rev_ids_json], |row| {
        let kind_raw: String = row.get(1)?;
        Ok(RevisionChainRow {
            id: row.get(0)?,
            kind: parse_text_column::<TaskKind>(1, &kind_raw)?,
            parent_task_id: row.get(2)?,
            pr_url: row.get(3)?,
            created_at: row.get(4)?,
        })
    })?)?;
    Ok(rows
        .into_iter()
        .filter(|row| !present.contains(row.id.as_str()))
        .collect())
}

pub(crate) fn attach_revision_projections(tasks: Vec<Task>, chores: &[Task]) -> Vec<Task> {
    attach_revision_projections_with_context(tasks, chores, &[])
}

pub(crate) fn attach_revision_projections_with_context(
    mut tasks: Vec<Task>,
    chores: &[Task],
    extra_context: &[RevisionChainRow],
) -> Vec<Task> {
    // Compact lookup: id → (kind, parent_task_id, pr_url)
    type Entry = (TaskKind, Option<String>, Option<String>);
    let mut lookup: std::collections::HashMap<String, Entry> = std::collections::HashMap::new();
    let mut visible_task_ids: std::collections::HashSet<String> = std::collections::HashSet::with_capacity(tasks.len());
    for t in tasks.iter() {
        visible_task_ids.insert(t.id.clone());
        lookup.insert(
            t.id.clone(),
            (t.kind.clone(), t.parent_task_id.clone(), t.pr_url.clone()),
        );
    }
    for t in chores.iter() {
        lookup.insert(
            t.id.clone(),
            (t.kind.clone(), t.parent_task_id.clone(), t.pr_url.clone()),
        );
    }
    for row in extra_context {
        lookup
            .entry(row.id.clone())
            .or_insert_with(|| (row.kind.clone(), row.parent_task_id.clone(), row.pr_url.clone()));
    }

    /// Walk parent_task_id links to the first non-revision ancestor.
    /// Returns `(root_id, root_pr_url)` or `None` when the chain is broken.
    fn chain_root(
        start: &str,
        lookup: &std::collections::HashMap<String, (TaskKind, Option<String>, Option<String>)>,
    ) -> Option<(String, Option<String>)> {
        let mut cur = start.to_owned();
        for _ in 0..20 {
            let (kind, parent_id, pr_url) = lookup.get(&cur)?;
            if *kind != TaskKind::Revision {
                return Some((cur, pr_url.clone()));
            }
            cur = parent_id.clone()?;
        }
        None // cycle or unexpectedly deep chain
    }

    // Find chain root for every revision, then group and sequence.
    // We work with indices into `tasks` so we can mutate them afterwards.
    let mut root_info: Vec<Option<(String, Option<String>)>> = tasks
        .iter()
        .map(|t| {
            if t.kind == TaskKind::Revision {
                chain_root(&t.id, &lookup)
            } else {
                None
            }
        })
        .collect();

    // Group revision indices by root_id, sorted by created_at.
    // Key: root_id → Vec<(created_at, Option<index into tasks>)> sorted by created_at.
    // `None` entries represent hidden sibling revisions from `extra_context` so
    // visible revisions retain the exact same 1-based `revision_seq` as the full tree.
    let mut by_root: std::collections::HashMap<String, Vec<(String, Option<usize>)>> = std::collections::HashMap::new();
    for (idx, t) in tasks.iter().enumerate() {
        if t.kind == TaskKind::Revision
            && let Some((root_id, _)) = &root_info[idx]
        {
            by_root
                .entry(root_id.clone())
                .or_default()
                .push((t.created_at.clone(), Some(idx)));
        }
    }
    for row in extra_context {
        if row.kind == TaskKind::Revision
            && !visible_task_ids.contains(&row.id)
            && let Some((root_id, _)) = chain_root(&row.id, &lookup)
        {
            by_root.entry(root_id).or_default().push((row.created_at.clone(), None));
        }
    }
    for entries in by_root.values_mut() {
        entries.sort_by(|a, b| a.0.cmp(&b.0)); // stable sort by created_at
    }

    // Build seq map: task index → 1-based sequence number.
    let mut seq_map: std::collections::HashMap<usize, i64> = std::collections::HashMap::new();
    for entries in by_root.values() {
        for (seq_0, (_, maybe_idx)) in entries.iter().enumerate() {
            if let Some(idx) = maybe_idx {
                seq_map.insert(*idx, (seq_0 + 1) as i64);
            }
        }
    }

    // Apply projections to the task list.
    for (idx, task) in tasks.iter_mut().enumerate() {
        if task.kind != TaskKind::Revision {
            continue;
        }
        if let Some((_, pr_url)) = root_info[idx].take() {
            task.revision_parent_pr_url = pr_url;
        }
        if let Some(seq) = seq_map.get(&idx) {
            task.revision_seq = Some(*seq);
        }
    }

    tasks
}

/// Set `has_in_progress_revision = true` on every chain-root task that has
/// at least one descendant revision that can still change the PR.
///
/// Called by `get_work_tree` after [`attach_revision_projections`]. Only
/// revisions in the `tasks` slice are inspected (revisions can only be
/// `kind = "revision"` tasks, never chores). The chain root can live in
/// either `tasks` or `chores`, so both slices are mutated.
///
/// Status rule: a revision counts when [`TaskStatus::can_still_change_pr`]
/// holds (`todo`, `active`, `blocked`) — the same predicate the
/// merge-when-ready gate (`open_merge_revisions`) uses, so the badge shows
/// exactly when merging would warn. `in_review` means the revision's commit
/// has already landed on the PR branch — NOT a merge blocker. `done`,
/// `archived` and deleted revisions likewise don't trigger the flag.
///
/// Also sets `in_revision_blocked_only` when every counted revision for a
/// root is `blocked`, so the card can show the badge as blocked rather than
/// as running work. `has_in_progress_ci_fix_revision` is populated separately
/// by [`crate::github_dequeue_identity::attach_in_progress_ci_fix_revision_flag`]
/// using structured CI-fix intent and target head/attempt matching.
pub(crate) fn attach_in_progress_revision_flag(tasks: &mut [Task], chores: &mut [Task]) {
    attach_revision_flags(tasks, chores, &Default::default());
}

/// Restarted revisions can keep their published status until dispatch. Include
/// their pending/live writers, but never read-only review or guide executions.
pub(crate) fn attach_revision_writer_flags(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) -> Result<()> {
    let ids: std::collections::HashSet<&str> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Revision)
        .map(|t| t.id.as_str())
        .collect();
    if ids.is_empty() {
        attach_in_progress_revision_flag(tasks, chores);
        return Ok(());
    }
    // Status-first lookup so a large board does not bind every revision id
    // (including completed historical revisions) through json_each. Active
    // revision writers are few; intersect with the loaded set so other
    // products in the same database cannot leak in.
    let mut stmt = conn.prepare(
        "SELECT DISTINCT work_item_id FROM work_executions
         WHERE status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')
           AND kind = 'revision_implementation'",
    )?;
    let mut writers = std::collections::HashSet::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if ids.contains(id.as_str()) {
            writers.insert(id);
        }
    }
    attach_revision_flags(tasks, chores, &writers);
    Ok(())
}

fn attach_revision_flags(tasks: &mut [Task], chores: &mut [Task], writers: &std::collections::HashSet<String>) {
    for item in tasks.iter_mut().chain(chores.iter_mut()) {
        item.has_in_progress_revision = false;
        item.in_revision_blocked_only = false;
    }

    // Build a compact lookup: id → (kind, parent_task_id) for chain walking.
    let mut lookup: std::collections::HashMap<String, (TaskKind, Option<String>)> = std::collections::HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
        lookup.insert(t.id.clone(), (t.kind.clone(), t.parent_task_id.clone()));
    }

    /// Walk parent_task_id links to the first non-revision ancestor.
    /// Returns the root id or `None` when the chain is broken or cycles.
    fn walk_to_root(
        start: &str,
        lookup: &std::collections::HashMap<String, (TaskKind, Option<String>)>,
    ) -> Option<String> {
        let mut cur = start.to_owned();
        for _ in 0..20 {
            let (kind, parent_id) = lookup.get(&cur)?;
            if *kind != TaskKind::Revision {
                return Some(cur);
            }
            cur = parent_id.clone()?;
        }
        None
    }

    // root id → whether any open revision is not blocked.
    let mut open_roots: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for t in tasks.iter() {
        if t.kind == TaskKind::Revision
            && t.deleted_at.is_none()
            && t.archived_at.is_none()
            && t.archived_by.is_none()
            && !t.status.is_terminal()
            && (t.status.can_still_change_pr() || writers.contains(&t.id))
            && let Some(root_id) = walk_to_root(&t.id, &lookup)
        {
            let running = t.status != TaskStatus::Blocked || writers.contains(&t.id);
            let entry = open_roots.entry(root_id).or_insert(false);
            *entry |= running;
        }
    }

    if open_roots.is_empty() {
        return;
    }

    for task in tasks.iter_mut() {
        if task.kind != TaskKind::Revision
            && let Some(&running) = open_roots.get(&task.id)
        {
            task.has_in_progress_revision = true;
            task.in_revision_blocked_only = !running;
        }
    }
    for chore in chores.iter_mut() {
        if let Some(&running) = open_roots.get(&chore.id) {
            chore.has_in_progress_revision = true;
            chore.in_revision_blocked_only = !running;
        }
    }
}

// ── Ready-for-review flag ────────────────────────────────────────────────────

/// Set `ready_for_review = true` on every Review-lane task that is waiting
/// on the operator and nothing else: an open PR (`status = "in_review"`,
/// `pr_url` set) with no active block, no in-progress descendant revision,
/// every required CI check green, no merge conflict with the base
/// branch, and no merge-queue rejection (`MergeBlockingState` kinds that
/// [`MergeBlockingState::blocks_review_progress`]). Ended merge-request
/// labels (`needs_review` / `lapsed` / `invalidated`) do not clear this
/// flag.
///
/// Called by `get_work_tree` after [`attach_in_progress_revision_flag`], so
/// `has_in_progress_revision` is already populated. Reads only fields
/// already loaded onto `Task` by the `get_work_tree` SQL — no extra query.
///
/// Deliberately keyed on the *raw* polled facts (`ci_required_state`,
/// `pr_mergeable_state`) rather than only on `blocked_reason`/`status`,
/// which reflect the last reconciliation pass over those facts and can lag
/// a fresher merge-poller sweep — a task can still read `status =
/// "in_review"` with `blocked_reason = None` while `pr_mergeable_state`
/// already reads `"conflicting"` from the most recent poll. Reading the
/// raw fact directly means this flag doesn't have to wait for the
/// reconciliation step to catch up before it stops calling a conflicted PR
/// ready. A still-running (`"in_progress"`) or not-yet-polled (`None`/
/// `"unknown"`) CI state is treated as NOT ready — there's nothing to
/// merge yet.
pub(crate) fn attach_ready_for_review_flag(tasks: &mut [Task], chores: &mut [Task]) {
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        task.ready_for_review = super::review_section::is_ready_ignoring_mergeability(task)
            && task.pr_mergeable_state.as_deref() == Some("mergeable")
            && !task
                .merge_blocking_state
                .as_ref()
                .is_some_and(|s| s.blocks_review_progress());
    }
}

// ── AI reviewing flag ────────────────────────────────────────────────────────

/// Resolve each rendered row's review-execution target once per projection
/// pass: the work-item ids whose `pr_review` execution state is attributed
/// to the row for the "AI reviewing" / "review queued" badges.
///
/// For a non-revision row this is its own id. A `revision` task held
/// `active` pending a review pass checks its own id (legacy reviewers are
/// created there) and the review cycle root (fan-out leaves are created
/// against `pr_review_batches.cycle_root_id`), resolved by walking the full
/// parent chain rather than trusting a single hop: most revisions parent
/// directly to the chain root, but residual pre-flatten-migration rows can
/// still nest a revision under another revision, and a single
/// `parent_task_id` read would attribute the badge to that intermediate row
/// instead of the actual review cycle root. Without this attribution a held
/// revision derives `ai_reviewing = false` / `ai_review_state = None` even
/// while the root has reviewer workers actively running against it.
///
/// A revision not currently `active` (`todo`, or already `in_review`/`done`,
/// which roll up into the parent's card — see `revision-tasks.md`) has no
/// entry. A broken chain fails closed to own-id attribution.
fn review_execution_target_ids(
    conn: &Connection,
    tasks: &[Task],
    chores: &[Task],
) -> std::collections::HashMap<String, Vec<String>> {
    let chains = BoardChains::index(tasks, chores);
    review_execution_target_ids_with(conn, tasks, chores, &chains, &mut 0)
}

/// [`review_execution_target_ids`] resolving a held revision's cycle root
/// from the board rows in `chains` first, so the `chain_root` query runs
/// only for a chain that leaves the board. Every query is counted in
/// `queries`.
fn review_execution_target_ids_with(
    conn: &Connection,
    tasks: &[Task],
    chores: &[Task],
    chains: &BoardChains,
    queries: &mut u64,
) -> std::collections::HashMap<String, Vec<String>> {
    tasks
        .iter()
        .chain(chores.iter())
        .filter_map(|row| {
            let targets = if row.kind == TaskKind::Revision {
                if row.status != TaskStatus::Active {
                    return None;
                }
                // Same answer `chain_root` gives for a chain that is wholly
                // on the board: the first non-revision ancestor, or the last
                // revision when the chain ends without one.
                let root = match chains.walk(&row.id) {
                    ChainWalk::Owner(root) | ChainWalk::Headless(root) => Some(root.to_owned()),
                    ChainWalk::Unknown => {
                        *queries += 1;
                        chain_root(conn, &row.id).ok()
                    }
                };
                let mut ids = vec![row.id.clone()];
                if let Some(root) = root.filter(|root| root != &row.id) {
                    ids.push(root);
                }
                ids
            } else {
                vec![row.id.clone()]
            };
            Some((row.id.clone(), targets))
        })
        .collect()
}

/// Attach live reviewer stages and the shared held-revision review-cycle stage.
/// A held revision keeps its caption across consolidation, apply and re-admission
/// waits after the cycle starts; first admission to a review pool remains queued.
pub(crate) fn attach_ai_reviewing_flag(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
) -> rusqlite::Result<()> {
    // Collect the target ids for every row that can possibly show the
    // badge: a non-revision row in `active`/`in_review` with a `pr_url`
    // targets itself; a revision held `active` targets itself and its review cycle root,
    // resolved by a full parent-chain walk (see `review_execution_target_id`).
    // If there are none we can skip the DB
    // query entirely.
    let target_ids = review_execution_target_ids(conn, tasks, chores);
    let candidate_ids: Vec<String> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|t| {
            matches!(t.status, TaskStatus::Active | TaskStatus::InReview)
                && (t.kind == TaskKind::Revision || t.pr_url.is_some())
        })
        .flat_map(|t| target_ids.get(&t.id).into_iter().flatten().cloned())
        .collect();
    if candidate_ids.is_empty() {
        return Ok(());
    }

    // Find which of those candidates have a `pr_review` execution that is
    // actually `running` — i.e. a reviewer agent is in flight. We deliberately
    // do NOT count a merely-`ready` execution: a `pr_review` exec sits in
    // `ready` while queued for a review-pool slot AND while bouncing through the
    // pre-start retry loop after a dispatch failure (e.g. the jj-immutable-head
    // bug this badge was lying about). In neither case is anything reviewing,
    // so showing "AI reviewing" would be dishonest. Terminal states
    // (completed/failed/…) are likewise not in flight. Only `running` means an
    // agent is reviewing right now.
    let placeholders = candidate_ids
        .iter()
        .enumerate()
        .map(|(i, _)| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT we.work_item_id,
                EXISTS(SELECT 1 FROM pr_review_batch_members m
                       WHERE m.execution_id = we.id AND m.role = ?{supervisor_param})
         FROM work_executions we
         WHERE we.work_item_id IN ({})
           AND we.kind = 'pr_review'
           AND we.status = 'running'",
        placeholders,
        supervisor_param = candidate_ids.len() + 1,
    );
    let mut stmt = conn.prepare(&sql)?;
    let supervisor_role = ReviewBatchMemberRole::Supervisor.as_str();
    let mut params: Vec<&dyn rusqlite::ToSql> = candidate_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
    params.push(&supervisor_role);
    // Stage per target: consolidation as soon as any running review for it is
    // the batch's supervisor, otherwise the parallel reviewers.
    let mut reviewing: std::collections::HashMap<String, ReviewStage> = std::collections::HashMap::new();
    for row in stmt.query_map(params.as_slice(), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
    })? {
        let Ok((work_item_id, is_supervisor)) = row else {
            continue;
        };
        let stage = if is_supervisor {
            ReviewStage::Consolidation
        } else {
            ReviewStage::Reviewers
        };
        reviewing
            .entry(work_item_id)
            .and_modify(|current| {
                if stage == ReviewStage::Consolidation {
                    *current = stage;
                }
            })
            .or_insert(stage);
    }

    let held_stages = super::revision_ai_review::held_review_stages(conn)?;
    let running_stage = |id: &str| {
        let stages = target_ids.get(id)?.iter().filter_map(|target| reviewing.get(target));
        stages.copied().reduce(|a, b| {
            if a == ReviewStage::Consolidation || b == ReviewStage::Consolidation {
                ReviewStage::Consolidation
            } else {
                ReviewStage::Reviewers
            }
        })
    };
    for row in tasks.iter_mut().chain(chores.iter_mut()) {
        if let Some(stage) = held_stages.get(&row.id) {
            row.ai_reviewing = true;
            row.ai_review_stage = Some(stage.clone());
        } else if let Some(stage) = running_stage(&row.id) {
            row.ai_reviewing = true;
            row.ai_review_stage = Some(stage.as_str().to_owned());
        }
    }
    Ok(())
}

// ── Attachments (screenshot evidence) presence flag ─────────────────────────

/// Set `has_attachments = true` on every task/chore whose own
/// `work_attachments` are non-empty, and additionally on a chain-root task
/// whose direct revision child has attachments of its own — the kanban
/// card affordance to open the screenshot viewer.
///
/// Every task/chore id is a candidate — unlike [`attach_ai_reviewing_flag`],
/// there is no cheaper status-based pre-filter (any row could have evidence
/// attached). Rather than binding one placeholder per candidate id, this
/// runs an unparameterized `SELECT DISTINCT work_item_id FROM
/// work_attachments` (a covering index scan against
/// `work_attachments_work_item_idx`) and intersects it against the
/// in-memory candidate set — the `work_attachments` table is small relative
/// to the board, so scanning it is cheaper than an `IN (...)` list and
/// avoids `SQLITE_MAX_VARIABLE_NUMBER` at large board sizes.
///
/// The root/child roll-up exists because an `in_review`/`done` revision
/// never gets a standalone kanban card (it rolls up into its parent's card
/// instead — see `ChatViewModel.revealCardTarget`), so a chain root whose
/// own row has no attachments must still show the affordance when a
/// revision under it does, or that revision's evidence would be
/// unreachable from the board. A revision's own row reflects only its own
/// attachments: revisions never have revisions of their own to roll up
/// (`insert_revision_in_tx` always parents directly to the chain root).
pub(crate) fn attach_has_attachments_flag(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
) -> rusqlite::Result<()> {
    let candidate_ids: std::collections::HashSet<&str> =
        tasks.iter().chain(chores.iter()).map(|t| t.id.as_str()).collect();
    if candidate_ids.is_empty() {
        return Ok(());
    }

    // `work_attachments_work_item_idx` covers `(work_item_id, created_at)`,
    // so this is a covering index scan with zero bound parameters — cheaper
    // than an `IN (...)` built from every board id, and not exposed to
    // SQLITE_MAX_VARIABLE_NUMBER at large board sizes. Intersect against the
    // in-memory candidate set for the identical result.
    let mut stmt = conn.prepare("SELECT DISTINCT work_item_id FROM work_attachments")?;
    let own_attachments: std::collections::HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .filter_map(|r| r.ok())
        .filter(|id| candidate_ids.contains(id.as_str()))
        .collect();

    apply_has_attachments_flag(tasks, chores, &own_attachments);
    Ok(())
}

/// Like [`attach_has_attachments_flag`], but queries only the supplied
/// candidate rows. This is for single-row projections, whose revision-chain
/// slices are small enough that keyed lookups beat a board-wide index scan.
pub(crate) fn attach_has_attachments_flag_for_ids(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
) -> rusqlite::Result<()> {
    let candidate_ids: Vec<&str> = tasks.iter().chain(chores.iter()).map(|task| task.id.as_str()).collect();
    if candidate_ids.is_empty() {
        return Ok(());
    }

    let placeholders = candidate_ids
        .iter()
        .enumerate()
        .map(|(index, _)| format!("?{}", index + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT DISTINCT work_item_id FROM work_attachments WHERE work_item_id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql)?;
    let params: Vec<&dyn rusqlite::ToSql> = candidate_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
    let own_attachments: std::collections::HashSet<String> = stmt
        .query_map(params.as_slice(), |row| row.get::<_, String>(0))?
        .filter_map(|row| row.ok())
        .collect();

    apply_has_attachments_flag(tasks, chores, &own_attachments);
    Ok(())
}

fn apply_has_attachments_flag(
    tasks: &mut [Task],
    chores: &mut [Task],
    own_attachments: &std::collections::HashSet<String>,
) {
    let mut roots_with_child_attachments: std::collections::HashSet<String> = std::collections::HashSet::new();
    for task in tasks.iter() {
        if task.kind == TaskKind::Revision
            && own_attachments.contains(&task.id)
            && let Some(parent_id) = &task.parent_task_id
        {
            roots_with_child_attachments.insert(parent_id.clone());
        }
    }

    for task in tasks.iter_mut() {
        task.has_attachments = own_attachments.contains(&task.id) || roots_with_child_attachments.contains(&task.id);
    }
    for chore in chores.iter_mut() {
        chore.has_attachments = own_attachments.contains(&chore.id) || roots_with_child_attachments.contains(&chore.id);
    }
}

// ── AI review state ──────────────────────────────────────────────────────────

/// Wire values for `Task.ai_review_state`. Plain string constants — not a
/// dedicated protocol enum — matching the existing convention for polled
/// PR-state fields (`ci_required_state`, `pr_mergeable_state`, ...).
pub const AI_REVIEW_STATE_REVIEWING: &str = "reviewing";
pub const AI_REVIEW_STATE_REVIEW_QUEUED: &str = "review_queued";
pub const AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS: &str = "reviewed_with_findings";
pub const AI_REVIEW_STATE_REVIEWED_ALL_CLEAR: &str = "reviewed_all_clear";
pub const AI_REVIEW_STATE_REVIEW_NOT_REQUIRED: &str = "review_not_required";
pub const AI_REVIEW_STATE_NOT_REVIEWED: &str = "not_reviewed";
pub const AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING: &str = "reviewed_clean_pending";

/// Statements and cardinality of one [`attach_ai_review_state_with`] pass,
/// for the population trace's `db.ai_review_state` segment and the scale
/// regression that pins the per-assembly query count.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReviewAttachStats {
    /// Cards whose verdict-derived state was resolved (the lookup set).
    pub cards: usize,
    /// SQL statements the pass ran, counting a chain-root walk as one.
    pub queries: u64,
    /// PR owners whose projection the review cache served.
    pub cache_hits: u64,
    /// PR owners recomputed from the database (every owner when uncached).
    pub cache_misses: u64,
    /// Distinct on-board PR owners whose projection was resolved.
    pub owners: usize,
}

/// Wall-clock of the three DB calls inside one review-state attach. Absent
/// when that call was skipped (empty id list, or a cache hit covering it).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ReviewAttachTimings {
    pub family_keys_ms: Option<f64>,
    pub current_heads_ms: Option<f64>,
    pub badge_histories_ms: Option<f64>,
}

/// Resolve the card's AI review from the PR owner's observed head and the
/// verdict ledger across its revision chain. Revision status never proves
/// that a head was reviewed. Live review executions take precedence.
///
/// Uncached: every owner is recomputed from the database (single-item
/// projections, runtime patches, tests). The board assembly passes its
/// [`BoardReviewCache`] through [`attach_ai_review_state_with`] instead.
pub(crate) fn attach_ai_review_state(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
) -> Result<ReviewAttachStats> {
    attach_ai_review_state_with(conn, tasks, chores, None).map(|(stats, _)| stats)
}

/// [`attach_ai_review_state`] with an optional engine-wide review cache for
/// `product_id`, returning what the pass cost.
///
/// The verdict-derived part of a card's review (current-head state, findings
/// revision, badge evidence) belongs to its PR owner — the chain root — and
/// is identical for every card of that family, so it is resolved per owner:
///
/// 1. Each card's owner is found in memory by walking `parent_task_id`
///    through the board rows (`tasks` and `chores` carry whole revision
///    chains). A card whose chain leaves the board (an archived or deleted
///    ancestor) falls back to the card-keyed SQL ancestor walk
///    (`ReviewKey::Card`).
/// 2. With a cache, owners are probed by their family key: sorted member
///    IDs and epochs from the full SQL family, including any findings
///    revision a family verdict still names. Only misses are queried;
///    without a cache, every owner is queried, but still by owner, so
///    the queries read one `tasks` row per family rather than per card.
/// 3. Running and queued reviews are read per pass from live executions and
///    layered on top, so no cached value depends on execution liveness.
pub(crate) fn attach_ai_review_state_with(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    cache: Option<(&BoardReviewCache, &str)>,
) -> Result<(ReviewAttachStats, ReviewAttachTimings)> {
    use super::review_badge::{
        OwnerReview, ReviewKey, fetch_badge_histories, fetch_current_heads, fetch_review_due, fetch_verdict_heads,
    };
    use std::time::Instant;

    let mut stats = ReviewAttachStats::default();
    let mut timings = ReviewAttachTimings::default();
    let chains = BoardChains::index(tasks, chores);
    let review_targets = review_execution_target_ids_with(conn, tasks, chores, &chains, &mut stats.queries);

    // Only rows that can display a verdict badge need the batched lookup;
    // a revision carries no `pr_url` of its own (its chain root does).
    let lookup_ids: Vec<String> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|row| {
            !task_kind_excluded_from_ai_review(&row.kind)
                && matches!(row.status, TaskStatus::Active | TaskStatus::InReview | TaskStatus::Done)
                && (row.kind == TaskKind::Revision || row.pr_url.as_deref().is_some_and(|u| !u.is_empty()))
        })
        .map(|row| row.id.clone())
        .collect();
    stats.cards = lookup_ids.len();

    // card -> owner for chains that resolve on the board; `headless` cards
    // have no owner at all (a chain of revisions with no root); `fallback`
    // cards need the SQL walk.
    let mut owner_of: HashMap<String, String> = HashMap::new();
    let mut fallback: Vec<String> = Vec::new();
    for id in &lookup_ids {
        match chains.walk(id) {
            ChainWalk::Owner(owner) => {
                owner_of.insert(id.clone(), owner.to_owned());
            }
            ChainWalk::Headless(_) => {}
            ChainWalk::Unknown => fallback.push(id.clone()),
        }
    }
    let owner_ids: Vec<String> = {
        let mut ids: Vec<String> = owner_of.values().cloned().collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    stats.owners = owner_ids.len();

    let mut owner_reviews: HashMap<String, std::sync::Arc<OwnerReview>> = HashMap::new();
    if let Some((cache, product_id)) = cache {
        let keys = if owner_ids.is_empty() {
            HashMap::new()
        } else {
            let started = Instant::now();
            let keys = super::board_review_cache::read_family_keys(conn, &owner_ids)?;
            add_timing(&mut timings.family_keys_ms, started);
            keys
        };
        stats.queries += u64::from(!owner_ids.is_empty());
        let probe: Vec<_> = owner_ids
            .iter()
            .map(|id| {
                (
                    id.as_str(),
                    keys.get(id).cloned().unwrap_or_else(|| vec![(id.clone(), 0)]),
                )
            })
            .collect();
        let lookup = cache.lookup(product_id, &probe);
        let misses: Vec<String> = probe
            .iter()
            .zip(&lookup.hits)
            .filter(|(_, hit)| hit.is_none())
            .map(|((id, _), _)| (*id).to_owned())
            .collect();
        stats.cache_hits = (probe.len() - misses.len()) as u64;
        stats.cache_misses = misses.len() as u64;
        for ((id, _), hit) in probe.iter().zip(lookup.hits) {
            if let Some(review) = hit {
                owner_reviews.insert((*id).to_owned(), review);
            }
        }
        let mut fresh = Vec::with_capacity(misses.len());
        if !misses.is_empty() {
            let started = Instant::now();
            let mut heads = fetch_verdict_heads(conn, &misses, ReviewKey::Owner)?;
            add_timing(&mut timings.current_heads_ms, started);
            let started = Instant::now();
            let mut histories = fetch_badge_histories(conn, &misses, ReviewKey::Owner)?;
            add_timing(&mut timings.badge_histories_ms, started);
            stats.queries += 2;
            for id in misses {
                let current_head = heads.remove(&id);
                let history = histories
                    .remove(&id)
                    .map(|history| history.trimmed_for(current_head.as_ref().map(|head| head.state)));
                let review = std::sync::Arc::new(OwnerReview { current_head, history });
                owner_reviews.insert(id.clone(), std::sync::Arc::clone(&review));
                let key = keys.get(&id).cloned().unwrap_or_else(|| vec![(id.clone(), 0)]);
                fresh.push((id.clone(), key, review));
            }
        }
        cache.complete(product_id, lookup.pass, fresh);
    } else {
        stats.cache_misses = owner_ids.len() as u64;
        if !owner_ids.is_empty() {
            let started = Instant::now();
            let mut heads = fetch_current_heads(conn, &owner_ids, ReviewKey::Owner)?;
            add_timing(&mut timings.current_heads_ms, started);
            stats.queries += 1;
            for id in &owner_ids {
                let review = OwnerReview {
                    current_head: heads.remove(id),
                    history: None,
                };
                owner_reviews.insert(id.clone(), std::sync::Arc::new(review));
            }
        }
    }
    // Whether a review is still due is volatile (attention items, batches,
    // parking, a time window) and not versioned by the board review cache, so
    // it is read live for every owner whose cached head depends on it. Done
    // cards never show "not reviewed"/"not required", so owners with only
    // Done cards are skipped.
    let live_owners: std::collections::HashSet<&str> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|row| row.status != TaskStatus::Done)
        .filter_map(|row| owner_of.get(&row.id).map(String::as_str))
        .collect();
    let due_ids: Vec<String> = owner_reviews
        .iter()
        .filter(|(id, review)| {
            live_owners.contains(id.as_str()) && review.current_head.as_ref().is_some_and(|head| head.due_dependent)
        })
        .map(|(id, _)| id.clone())
        .collect();
    let due_owners = if due_ids.is_empty() {
        std::collections::HashSet::new()
    } else {
        let started = Instant::now();
        let due = fetch_review_due(conn, &due_ids, ReviewKey::Owner)?;
        add_timing(&mut timings.current_heads_ms, started);
        stats.queries += 1;
        due
    };
    let fallback_heads = if fallback.is_empty() {
        HashMap::new()
    } else {
        let started = Instant::now();
        let heads = fetch_current_heads(conn, &fallback, ReviewKey::Card)?;
        add_timing(&mut timings.current_heads_ms, started);
        heads
    };
    stats.queries += u64::from(!fallback.is_empty());

    // Queue lookup is for Active/InReview cards (`review_queued`), not the
    // verdict `lookup_ids` slice above. Scope to the tree being rendered
    // rather than every ready `pr_review` in the database. InReview is
    // included alongside Active because a row that has already reached
    // `in_review` can still have a freshly-enqueued review pass sitting in
    // `ready` before it starts running (see `request_pr_review_in_tx`). Keyed
    // by [`review_execution_target_ids_with`], so either a legacy reviewer
    // on a held revision or a queued review-cycle-root batch is attributed.
    let mut queued_lookup_ids: Vec<String> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|row| {
            !task_kind_excluded_from_ai_review(&row.kind)
                && matches!(row.status, TaskStatus::Active | TaskStatus::InReview)
        })
        .flat_map(|row| review_targets.get(&row.id).into_iter().flatten().cloned())
        .collect();
    queued_lookup_ids.sort_unstable();
    queued_lookup_ids.dedup();
    let queued_reviews: std::collections::HashSet<String> = if queued_lookup_ids.is_empty() {
        std::collections::HashSet::new()
    } else {
        let placeholders = queued_lookup_ids
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT work_item_id FROM work_executions
             WHERE kind = 'pr_review' AND status = 'ready'
               AND work_item_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = queued_lookup_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        stats.queries += 1;
        stmt.query_map(params.as_slice(), |row| row.get::<_, String>(0))?
            .filter_map(|row| row.ok())
            .collect()
    };

    // The owner's current-head verdict as this card shows it: a revision
    // inherits the owner's verdict, but must not link to itself.
    let current_head = |row: &Task| -> Option<(&'static str, Option<String>)> {
        let (head, review_due) = match owner_of.get(&row.id) {
            Some(owner) => (
                owner_reviews.get(owner)?.current_head.as_ref()?,
                due_owners.contains(owner),
            ),
            None => (fallback_heads.get(&row.id)?, false),
        };
        let revision = head
            .findings_revision_id
            .clone()
            .filter(|revision_id| revision_id != &row.id);
        Some((head.state_when(review_due), revision))
    };
    let resolve = |row: &Task| -> (Option<&'static str>, Option<String>) {
        if task_kind_excluded_from_ai_review(&row.kind) {
            return (Some(AI_REVIEW_STATE_REVIEW_NOT_REQUIRED), None);
        }
        // Queued-review membership checks every review-execution target: a
        // non-revision's own id, or a held revision's own id and cycle root.
        let is_queued = || {
            review_targets
                .get(&row.id)
                .is_some_and(|targets| targets.iter().any(|target| queued_reviews.contains(target)))
        };
        match row.status {
            TaskStatus::Active | TaskStatus::InReview if row.ai_reviewing => (Some(AI_REVIEW_STATE_REVIEWING), None),
            TaskStatus::Active | TaskStatus::InReview if is_queued() => (Some(AI_REVIEW_STATE_REVIEW_QUEUED), None),
            TaskStatus::Active | TaskStatus::InReview => current_head(row)
                .map(|(state, revision)| (Some(state), revision))
                .unwrap_or((None, None)),
            // Closed work shows no badge unless a verdict matches the last
            // observed head; "not reviewed" and "review not required" are
            // only meaningful while the PR is still open (`pr_head_sha` is
            // NULL for legacy merged cards, and a head with no verdict is not
            // a head that needed none).
            TaskStatus::Done => current_head(row)
                .filter(|(state, _)| {
                    !matches!(
                        *state,
                        AI_REVIEW_STATE_NOT_REVIEWED | AI_REVIEW_STATE_REVIEW_NOT_REQUIRED
                    )
                })
                .map(|(state, revision)| (Some(state), revision))
                .unwrap_or((None, None)),
            _ => (None, None),
        }
    };

    for task in tasks.iter_mut() {
        let (state, revision_id) = resolve(task);
        task.ai_review_state = state.map(str::to_owned);
        task.ai_review_findings_revision_id = revision_id;
    }
    for chore in chores.iter_mut() {
        let (state, revision_id) = resolve(chore);
        chore.ai_review_state = state.map(str::to_owned);
        chore.ai_review_findings_revision_id = revision_id;
    }

    // Badge evidence: cached entries already carry their owner's history;
    // the uncached path reads it only for the owners of cards that show a
    // badge, and fallback cards keep the card-keyed query.
    let wanting: Vec<&Task> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|row| super::review_badge::wants_review_badge(row))
        .collect();
    let mut owner_histories: HashMap<String, super::review_badge::ReviewBadgeHistory> = HashMap::new();
    if cache.is_none() {
        let mut ids: Vec<String> = wanting
            .iter()
            .filter_map(|row| owner_of.get(&row.id).cloned())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if !ids.is_empty() {
            let started = Instant::now();
            owner_histories = fetch_badge_histories(conn, &ids, ReviewKey::Owner)?;
            add_timing(&mut timings.badge_histories_ms, started);
            stats.queries += 1;
        }
    }
    let fallback_wanting: Vec<String> = wanting
        .iter()
        .filter(|row| !owner_of.contains_key(&row.id) && fallback.contains(&row.id))
        .map(|row| row.id.clone())
        .collect();
    drop(wanting);
    let fallback_histories = if fallback_wanting.is_empty() {
        HashMap::new()
    } else {
        let started = Instant::now();
        let histories = fetch_badge_histories(conn, &fallback_wanting, ReviewKey::Card)?;
        add_timing(&mut timings.badge_histories_ms, started);
        histories
    };
    stats.queries += u64::from(!fallback_wanting.is_empty());

    super::review_badge::apply_review_badges(tasks, chores, |row| match owner_of.get(&row.id) {
        Some(owner) if cache.is_some() => owner_reviews.get(owner).and_then(|review| review.history.as_ref()),
        Some(owner) => owner_histories.get(owner),
        None => fallback_histories.get(&row.id),
    })?;
    Ok((stats, timings))
}

fn add_timing(slot: &mut Option<f64>, started: std::time::Instant) {
    *slot = Some(slot.unwrap_or(0.0) + boss_metrics::population_timing::elapsed_ms(started));
}

/// Parent `db.ai_review_state` segment plus the three DB sub-segments.
pub fn record_ai_review_state(
    trace: &mut boss_metrics::population_timing::PopulationTrace,
    duration_ms: f64,
    stats: ReviewAttachStats,
    timings: ReviewAttachTimings,
) {
    use boss_metrics::population_timing::segment;
    trace.record_ai_review_state(
        duration_ms,
        stats.cards,
        stats.queries,
        stats.cache_hits,
        stats.cache_misses,
        stats.owners,
    );
    if let Some(ms) = timings.family_keys_ms {
        trace.record_plain(segment::DB_AI_REVIEW_STATE_FAMILY_KEYS, ms);
    }
    if let Some(ms) = timings.current_heads_ms {
        trace.record_plain(segment::DB_AI_REVIEW_STATE_CURRENT_HEADS, ms);
    }
    if let Some(ms) = timings.badge_histories_ms {
        trace.record_plain(segment::DB_AI_REVIEW_STATE_BADGE_HISTORIES, ms);
    }
}

/// The revision-chain shape of the rows on a board, for walking a card to
/// its PR owner without a query per card.
pub struct BoardChains {
    rows: HashMap<String, (bool, Option<String>)>,
}

/// Where an in-memory chain walk from a card ends.
pub enum ChainWalk<'a> {
    /// The first non-revision ancestor (the card itself when it is one).
    Owner(&'a str),
    /// A revision with no parent: the chain has no owner at all.
    Headless(&'a str),
    /// A parent is not on the board, or the walk hit the depth cap; only the
    /// database can say what the chain root is.
    Unknown,
}

impl BoardChains {
    pub fn index(tasks: &[Task], chores: &[Task]) -> Self {
        let rows = tasks
            .iter()
            .chain(chores.iter())
            .map(|row| {
                (
                    row.id.clone(),
                    (row.kind == TaskKind::Revision, row.parent_task_id.clone()),
                )
            })
            .collect();
        Self { rows }
    }

    /// Walk `id` up `parent_task_id` through revisions, with the same depth
    /// cap as the SQL ancestor walk and `chain_root`.
    pub fn walk<'s>(&'s self, id: &str) -> ChainWalk<'s> {
        let Some((mut current, mut row)) = self.rows.get_key_value(id) else {
            return ChainWalk::Unknown;
        };
        for _ in 0..=MAX_CHAIN_DEPTH {
            let (is_revision, parent) = row;
            if !is_revision {
                return ChainWalk::Owner(current);
            }
            let Some(parent) = parent else {
                return ChainWalk::Headless(current);
            };
            match self.rows.get_key_value(parent.as_str()) {
                Some((next, next_row)) => {
                    current = next;
                    row = next_row;
                }
                None => return ChainWalk::Unknown,
            }
        }
        ChainWalk::Unknown
    }
}

/// Resolve every derived `Task::review_guide_*` projection (`lifecycle`,
/// `readable_version_id`, `selected_comparison_id`, `stale_source`, `error`) for
/// every task/chore that carries a `pr_url`. Only a PR-bearing row can
/// own a `pr_review_guide_source_series`, and the series is the one whose
/// `canonical_pr_url` matches that row's current `pr_url` (see
/// `tools/boss/docs/designs/automatic-pr-review-guides.md`, "Ownership and
/// invariants"). Replacing the card's PR attaches a different series and
/// preserves the previous one, so a root-id-only lookup would bind the
/// retired PR's guide; until the current PR has a series the fields stay
/// `None`. A revision row's own id is never a series key (the series
/// belongs to the chain root), so this leaves a revision's fields `None`
/// even when its root has a guide — matching the design's card placement
/// (the affordance lives on the root's card, not a revision's). One scan of
/// the series table intersected with the board in memory (see
/// [`query_review_guide_card_states`]).
pub(crate) fn attach_review_guide_eligibility(tasks: &mut [Task], chores: &mut [Task]) {
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        task.review_guide_eligible = Some(super::review_guide_sources::review_guide_card_eligible(&task.kind));
        task.review_guide_skip_reason = super::review_guide_sources::review_guide_kind_is_doc_only(&task.kind)
            .then(|| "Automatic guides are skipped for design and investigation documents.".to_owned());
    }
}

pub(crate) fn attach_review_guide_state(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) -> Result<()> {
    // Engine-owned eligibility, set on every row (including rows with no PR
    // or series) so the app never needs a kind/status rule of its own. This
    // composes the automatic scheduler's doc-only predicate with the same
    // root-only card placement the guide fields below already use; see
    // `review_guide_card_eligible`.
    attach_review_guide_eligibility(tasks, chores);
    let roots: HashMap<&str, &str> = tasks
        .iter()
        .chain(chores.iter())
        .filter_map(|task| task.pr_url.as_deref().map(|url| (task.id.as_str(), url)))
        .collect();
    if roots.is_empty() {
        return Ok(());
    }
    let states = query_review_guide_card_states(conn, &roots)?;
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if let Some(state) = states.get(&task.id) {
            task.review_guide_lifecycle = Some(state.lifecycle.clone());
            task.review_guide_readable_version_id = state.readable_version_id.clone();
            task.review_guide_selected_comparison_id = state.selected_comparison_id.clone();
            task.review_guide_stale_source = state.stale_source;
            task.review_guide_error = state.error.clone();
            if let Some(pr) = &task.pr_url {
                task.review_guide_update_status = super::review_guide_jobs::guide_updates::status(conn, &task.id, pr)?;
            }
        }
    }
    Ok(())
}

/// One series' derived card state, as returned by
/// [`query_review_guide_card_states`].
struct ReviewGuideCardState {
    lifecycle: String,
    readable_version_id: Option<String>,
    /// Series' current comparison — the viewer's displayed version may lag
    /// the readable pointer, so the client needs this to derive *displayed*
    /// staleness rather than reusing `stale_source` (which is about the
    /// current readable version only).
    selected_comparison_id: Option<String>,
    /// `true` when the readable version's own `comparison_id` no longer
    /// matches the series' current `selected_comparison_id` — i.e. the PR's
    /// source has actually moved since that version was generated, as
    /// opposed to a same-comparison retry failure. `None` when there is no
    /// readable version to compare.
    stale_source: Option<bool>,
    /// Most recent terminal (`failed` or `cancelled`) attempt's stored error
    /// when `lifecycle` is `"failed"`.
    error: Option<String>,
}

/// Raw `pr_review_guide_source_series` row, see [`review_guide_card_states_sql`].
type ReviewGuideCardRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

fn map_review_guide_card_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReviewGuideCardRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

/// Constant SQL text for [`query_review_guide_card_states`]: root ids arrive
/// as a JSON array bound to `?1`.
pub(crate) fn review_guide_card_states_sql() -> String {
    format!(
        "SELECT s.root_task_id, s.guide_lifecycle, s.readable_version_id,
                s.selected_comparison_id, v.comparison_id,
                {REVIEW_GUIDE_LATEST_TERMINAL_ERROR_SQL}, s.canonical_pr_url
         FROM pr_review_guide_source_series s
         LEFT JOIN pr_review_guide_versions v ON v.id = s.readable_version_id
         WHERE s.root_task_id IN (SELECT value FROM json_each(?1))
         ORDER BY s.latest_observation_sequence DESC, s.id DESC"
    )
}

/// `root_task_id -> ReviewGuideCardState` for every board root in `roots`,
/// for [`attach_review_guide_state`]. A free function (not a `WorkDb`
/// method) so a board/work-tree read can call it on its own already-open
/// connection rather than opening a second one — matches
/// `review_badge::fetch_current_heads`. The `LEFT JOIN` against
/// `pr_review_guide_versions` resolves the readable version's own
/// `comparison_id` so staleness can be derived without a second round trip.
///
/// `roots` maps `root_task_id -> current_pr_url` — the series must match
/// both. One series per canonical PR (UNIQUE on `canonical_pr_url`), but
/// one root may own several series after a PR replacement, so a root-id
/// match without the URL would pick a sibling. Ordering matches
/// `get_latest_pr_review_guide_source_capture` (`latest_observation_sequence
/// DESC, id DESC`) so the two resolvers cannot disagree; first matching row
/// per root wins.
///
/// The root ids are bound as one JSON array and probed through
/// `pr_review_guide_source_series_observation_idx`, once per board root.
/// The statement text is constant (cached across assemblies) and never
/// touches `tasks`, so the cost follows the board rather than the product's
/// history. The URL comparison stays in memory so replaced PRs cannot
/// select a sibling series.
fn query_review_guide_card_states(
    conn: &Connection,
    roots: &HashMap<&str, &str>,
) -> Result<std::collections::HashMap<String, ReviewGuideCardState>> {
    if roots.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::to_string(&roots.keys().collect::<Vec<_>>())?;
    let mut stmt = conn.prepare_cached(&review_guide_card_states_sql())?;
    let rows = stmt
        .query_map([ids], map_review_guide_card_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = std::collections::HashMap::new();
    for (root_task_id, lifecycle, readable_version_id, selected_comparison_id, version_comparison_id, error, pr_url) in
        rows
    {
        if roots.get(root_task_id.as_str()).copied() != Some(pr_url.as_str()) {
            continue;
        }
        let stale_source = readable_version_id
            .is_some()
            .then(|| selected_comparison_id != version_comparison_id);
        // DESC order: first row for this root is the active series.
        result.entry(root_task_id).or_insert(ReviewGuideCardState {
            lifecycle,
            readable_version_id,
            selected_comparison_id,
            stale_source,
            error,
        });
    }
    Ok(result)
}

/// Populate engine-derived `Task` projection fields for a single row so
/// `WorkItemUpdated` payloads are complete rather than carrying mapper
/// defaults. Mirrors the attach_* pipeline `get_work_tree` runs over the
/// full product, loading just this row's revision chain.
///
/// `attach_ai_reviewing_flag` / `attach_ai_review_state` /
/// `attach_has_attachments_flag_for_ids` stay non-fatal here the same way they
/// are in `get_work_tree` — a side-query failure must not take down
/// `GetWorkItem`. Chain loading errors (BFS / point reads) propagate:
/// those are the same class of failure as the row read itself.
pub(crate) fn attach_task_derived_projections(conn: &Connection, task: &mut Task, caller: &str) -> Result<()> {
    attach_task_derived_projections_labeled(conn, task, caller).1
}

fn attach_task_derived_projections_labeled(
    conn: &Connection,
    task: &mut Task,
    caller: &str,
) -> (boss_metrics::population_timing::PopulationTrace, Result<()>) {
    use boss_metrics::population_timing::{PopulationTrace, elapsed_ms, global};
    use std::sync::atomic::{AtomicU64, Ordering};
    static INVOCATIONS: AtomicU64 = AtomicU64::new(0);
    let invocation = INVOCATIONS.fetch_add(1, Ordering::Relaxed) + 1;
    let started = std::time::Instant::now();
    let mut trace = PopulationTrace::new(
        &task.product_id,
        format!("single-item:{invocation}:{caller}"),
        None,
        started,
    );
    let result = attach_task_derived_projections_traced(conn, task, &mut trace);
    trace.record_plain("single_item.total", elapsed_ms(started));
    if let Some(log) = global() {
        trace.flush(log);
    }
    (trace, result)
}

#[cfg(test)]
pub(crate) fn attach_task_derived_projections_for_test(
    conn: &Connection,
    task: &mut Task,
    caller: &str,
) -> Result<boss_metrics::population_timing::PopulationTrace> {
    let (trace, result) = attach_task_derived_projections_labeled(conn, task, caller);
    result?;
    Ok(trace)
}

/// Records one single-item derivation, including the loaded chain's size
/// and the review stage's actual card and SQL statement counts.
pub(crate) fn attach_task_derived_projections_traced(
    conn: &Connection,
    task: &mut Task,
    trace: &mut boss_metrics::population_timing::PopulationTrace,
) -> Result<()> {
    attach_task_projections_with_merge_presentation(conn, task, trace, true)
}

pub(crate) fn attach_task_merge_readiness(
    conn: &Connection,
    task: &mut Task,
    trace: &mut boss_metrics::population_timing::PopulationTrace,
) -> Result<()> {
    attach_task_projections_with_merge_presentation(conn, task, trace, false)
}

fn attach_task_projections_with_merge_presentation(
    conn: &Connection,
    task: &mut Task,
    trace: &mut boss_metrics::population_timing::PopulationTrace,
    present_merging: bool,
) -> Result<()> {
    let (mut tasks, mut chores) = load_chain_slices_for_projection(conn, task)?;
    trace.set_items(tasks.len() + chores.len());
    tasks = attach_revision_projections(tasks, &chores);
    attach_revision_writer_flags(conn, &mut tasks, &mut chores)?;
    let mut open_rev_ids: Vec<String> = tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Revision && t.status.can_still_change_pr() && t.status != TaskStatus::Blocked)
        .map(|t| t.id.clone())
        .collect();
    // The parent review can itself be held by dispatch; single-item reads
    // need the same hold label as board snapshots.
    for card in tasks.iter().chain(chores.iter()) {
        if card.pr_url.is_some() && !card.status.is_terminal() && !open_rev_ids.contains(&card.id) {
            open_rev_ids.push(card.id.clone());
        }
    }
    let mut rev_runtimes = Vec::with_capacity(open_rev_ids.len());
    if !open_rev_ids.is_empty() {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut queries = 0u64;
        for rev_id in &open_rev_ids {
            if let Ok(computed) = super::dispatch_helpers::compute_task_runtime(
                conn,
                rev_id,
                &mut queries,
                now,
                super::queued_wait::ReviewNaming::Inline,
            ) {
                rev_runtimes.push(computed.runtime);
            }
        }
    }
    let rev_runtime_index: std::collections::HashMap<&str, &TaskRuntime> =
        rev_runtimes.iter().map(|r| (r.work_item_id.as_str(), r)).collect();
    if let Err(err) = super::status_reason::attach(conn, &mut tasks, &mut chores, &rev_runtime_index, Some(trace)) {
        tracing::warn!(
            ?err,
            task_id = %task.id,
            "attach_task_derived_projections: status_reason failed; ignoring"
        );
    }
    super::board_patch::attach_conflict_deferral(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    crate::file_count_allowance::attach(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    crate::work_provenance::attach(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    crate::github_dequeue_identity::attach_in_progress_ci_fix_revision_flag(
        conn,
        &mut tasks,
        &mut chores,
        "attach_task_derived_projections",
    );
    super::auto_stop_notice::attach(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    super::ci_failure_classifications::attach(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    attach_task_ci_state(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    if let Err(err) = attach_ai_reviewing_flag(conn, &mut tasks, &mut chores) {
        tracing::warn!(
            ?err,
            task_id = %task.id,
            "attach_task_derived_projections: ai_reviewing failed; ignoring"
        );
    }
    let started = std::time::Instant::now();
    match attach_ai_review_state(conn, &mut tasks, &mut chores) {
        Ok(stats) => trace.record_nplus1(
            "single_item.ai_review_state",
            boss_metrics::population_timing::elapsed_ms(started),
            stats.cards,
            stats.queries,
        ),
        Err(err) => {
            trace.record_plain(
                "single_item.ai_review_state",
                boss_metrics::population_timing::elapsed_ms(started),
            );
            tracing::warn!(?err, task_id = %task.id, "attach_task_derived_projections: ai_review_state failed; ignoring");
        }
    }
    crate::merge_blocking::attach(conn, &mut tasks, &mut chores, "attach_task_derived_projections");
    attach_ready_for_review_flag(&mut tasks, &mut chores);
    // review_section is classified from the projected status and queue state.
    if present_merging {
        crate::merge_conflict_merging::project(conn, &mut tasks, &mut chores);
    }
    crate::merge_popover::attach(conn, &mut tasks, &mut chores, &rev_runtime_index);
    // Reads `ai_review_state`, so it must follow attach_ai_review_state.
    // merge_popover::attach must run first: the card summary reads merge_popover_status.
    attach_review_section(conn, &mut tasks, &mut chores);
    if let Err(err) = attach_pr_updated_at(conn, &mut tasks, &mut chores) {
        tracing::warn!(?err, task_id = %task.id, "attach_task_derived_projections: pr_updated_at failed; ignoring");
    }
    if let Err(err) = attach_has_attachments_flag_for_ids(conn, &mut tasks, &mut chores) {
        tracing::warn!(
            ?err,
            task_id = %task.id,
            "attach_task_derived_projections: has_attachments failed; ignoring"
        );
    }
    if let Err(err) = attach_review_guide_state(conn, &mut tasks, &mut chores) {
        tracing::warn!(
            ?err,
            task_id = %task.id,
            "attach_task_derived_projections: review_guide_state failed; ignoring"
        );
    }
    if let Some(projected) = tasks.iter().chain(chores.iter()).find(|t| t.id == task.id) {
        copy_derived_projection_fields(task, projected);
    }
    // Single-item reads and mutation replies must agree with board snapshots.
    // Applied to the caller's task too, because copy_derived_projection_fields
    // copies only derived flags, not the projected status or queue state.
    if present_merging {
        crate::merge_conflict_merging::project(conn, std::slice::from_mut(task), &mut []);
    }
    Ok(())
}

fn copy_derived_projection_fields(dst: &mut Task, src: &Task) {
    dst.revision_seq = src.revision_seq;
    dst.revision_parent_pr_url = src.revision_parent_pr_url.clone();
    dst.has_in_progress_revision = src.has_in_progress_revision;
    dst.in_revision_blocked_only = src.in_revision_blocked_only;
    dst.in_progress_revision_status = src.in_progress_revision_status.clone();
    dst.blocked_status_summary = src.blocked_status_summary.clone();
    dst.has_in_progress_ci_fix_revision = src.has_in_progress_ci_fix_revision;
    dst.has_attachments = src.has_attachments;
    dst.conflict_resolution_deferred = src.conflict_resolution_deferred;
    dst.merge_intent = src.merge_intent.clone();
    dst.merge_blocking_state = src.merge_blocking_state.clone();
    dst.merge_popover_status = src.merge_popover_status.clone();
    dst.file_count_allowance = src.file_count_allowance.clone();
    dst.provenance = src.provenance.clone();
    dst.auto_stop_notice = src.auto_stop_notice.clone();
    dst.ci_failure_classifications = src.ci_failure_classifications.clone();
    dst.ci_state = src.ci_state.clone();
    dst.ai_reviewing = src.ai_reviewing;
    dst.ai_review_stage = src.ai_review_stage.clone();
    dst.ai_review_state = src.ai_review_state.clone();
    dst.ai_review_badge = src.ai_review_badge.clone();
    dst.ai_review_findings_revision_id = src.ai_review_findings_revision_id.clone();
    dst.ready_for_review = src.ready_for_review;
    dst.review_section = src.review_section;
    dst.review_blocked_reason = src.review_blocked_reason.clone();
    dst.review_card_summary = src.review_card_summary.clone();
    dst.review_guide_lifecycle = src.review_guide_lifecycle.clone();
    dst.review_guide_readable_version_id = src.review_guide_readable_version_id.clone();
    dst.review_guide_selected_comparison_id = src.review_guide_selected_comparison_id.clone();
    dst.review_guide_stale_source = src.review_guide_stale_source;
    dst.review_guide_error = src.review_guide_error.clone();
    dst.review_guide_update_status = src.review_guide_update_status.clone();
    dst.review_guide_eligible = src.review_guide_eligible;
    dst.review_guide_skip_reason = src.review_guide_skip_reason.clone();
}

fn push_projection_row(task: Task, tasks: &mut Vec<Task>, chores: &mut Vec<Task>) {
    if is_chore_like(&task) {
        chores.push(task);
    } else {
        tasks.push(task);
    }
}

#[derive(Debug, Clone, Default)]
struct TaskCiHeadSnapshot {
    pr_head_sha: Option<String>,
    ci_observed_head_sha: Option<String>,
}

/// Populate `Task::ci_state` from stored merge-poller columns without issuing
/// any GitHub calls (`tasks.ci_required_state`, `tasks.ci_required_detail`,
/// `tasks.pr_head_sha`, `tasks.ci_observed_head_sha`, `tasks.pr_state_polled_at`).
fn attach_task_ci_state(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let heads = load_pr_head_shas_for_ci_state(conn, tasks, chores).unwrap_or_else(|error| {
        tracing::warn!(?error, caller, "could not load pr_head_sha for task ci_state");
        HashMap::new()
    });
    for card in tasks.iter_mut().chain(chores.iter_mut()) {
        let head_snapshot = heads.get(card.id.as_str()).cloned();
        card.ci_state = build_task_ci_state(card, head_snapshot);
    }
}

fn has_ci_surface(task: &Task, head_sha: Option<&str>) -> bool {
    task.pr_url.as_deref().is_some_and(|u| !u.trim().is_empty())
        || task.ci_required_state.is_some()
        || task.ci_required_detail.is_some()
        || task.pr_state_polled_at.is_some()
        || head_sha.is_some()
}

fn non_empty_trimmed(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn build_task_ci_state(task: &Task, heads: Option<TaskCiHeadSnapshot>) -> Option<boss_protocol::TaskCiState> {
    let heads = heads.unwrap_or_default();
    let pr_head_sha = non_empty_trimmed(heads.pr_head_sha);
    let ci_observed_head_sha = non_empty_trimmed(heads.ci_observed_head_sha);
    if !has_ci_surface(task, pr_head_sha.as_deref()) {
        return None;
    }
    // Keep state, checks, head_sha, and observed_at bound to one CI poll on
    // the current PR head. Head-moving writers (`set_pr_status_observation`,
    // `record_live_pr_head_in_tx`) advance `tasks.pr_head_sha` without polling
    // CI (and `record_live_pr_head_in_tx` intentionally retains
    // `ci_required_state = 'fail'` for the merge poller's full-probe path), so
    // any mismatch between `ci_observed_head_sha` and `pr_head_sha` — or a
    // cleared `ci_required_state` — means CI for the current head is unknown.
    let ci_matches_current_head = task.ci_required_state.is_some()
        && match (pr_head_sha.as_deref(), ci_observed_head_sha.as_deref()) {
            (Some(current), Some(observed)) => current == observed,
            (None, None) => true,
            _ => false,
        };
    if !ci_matches_current_head {
        return Some(
            boss_protocol::TaskCiState::builder()
                .state(boss_protocol::TaskCiOverallState::Unknown)
                .checks(Vec::new())
                .build(),
        );
    }
    Some(
        boss_protocol::TaskCiState::builder()
            .state(normalize_ci_overall_state(task.ci_required_state.as_deref()))
            .checks(parse_stored_ci_checks(task.ci_required_detail.as_deref()))
            .maybe_head_sha(ci_observed_head_sha)
            .maybe_observed_at(format_ci_observed_at(task.pr_state_polled_at.as_deref()))
            .build(),
    )
}

fn normalize_ci_overall_state(raw: Option<&str>) -> boss_protocol::TaskCiOverallState {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("in_progress" | "pending") => boss_protocol::TaskCiOverallState::Pending,
        Some("success" | "passing" | "pass") => boss_protocol::TaskCiOverallState::Passing,
        Some("fail" | "failing" | "failure") => boss_protocol::TaskCiOverallState::Failing,
        _ => boss_protocol::TaskCiOverallState::Unknown,
    }
}

fn ci_json_non_empty_str(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_stored_ci_checks(detail: Option<&str>) -> Vec<boss_protocol::TaskCiCheck> {
    let Some(raw) = detail.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let name = ci_json_non_empty_str(obj.get("name"))?;
            let status = ci_json_non_empty_str(obj.get("status_label"))
                .or_else(|| ci_json_non_empty_str(obj.get("status")))
                .or_else(|| ci_json_non_empty_str(obj.get("state")));
            let conclusion = ci_json_non_empty_str(obj.get("conclusion"));
            let required = obj
                .get("is_required")
                .and_then(|v| v.as_bool())
                .or_else(|| obj.get("required").and_then(|v| v.as_bool()));
            let target_url =
                ci_json_non_empty_str(obj.get("target_url")).or_else(|| ci_json_non_empty_str(obj.get("details_url")));
            let surface = ci_json_non_empty_str(obj.get("surface"));
            Some(
                boss_protocol::TaskCiCheck::builder()
                    .name(name)
                    .maybe_status(status)
                    .maybe_conclusion(conclusion)
                    .maybe_required(required)
                    .maybe_target_url(target_url)
                    .maybe_surface(surface)
                    .build(),
            )
        })
        .collect()
}

fn format_ci_observed_at(raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    Some(
        boss_engine_utils::iso8601::parse_stored_timestamp(trimmed)
            .map(boss_engine_utils::iso8601::format_epoch_iso8601)
            .unwrap_or_else(|| trimmed.to_owned()),
    )
}

fn load_pr_head_shas_for_ci_state(
    conn: &Connection,
    tasks: &[Task],
    chores: &[Task],
) -> Result<HashMap<String, TaskCiHeadSnapshot>> {
    let ids: Vec<&str> = tasks
        .iter()
        .chain(chores)
        .filter(|t| has_ci_surface(t, None))
        .map(|t| t.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    if !crate::schema_init::table_exists(conn, "tasks")?
        || !crate::schema_init::table_has_column(conn, "tasks", "pr_head_sha")?
    {
        return Ok(HashMap::new());
    }
    let has_ci_observed_head = crate::schema_init::table_has_column(conn, "tasks", "ci_observed_head_sha")?;
    let sql = if has_ci_observed_head {
        "SELECT t.id, NULLIF(TRIM(t.pr_head_sha), ''), NULLIF(TRIM(t.ci_observed_head_sha), '')
         FROM json_each(?1) wanted
         JOIN tasks t ON t.id = wanted.value"
    } else {
        "SELECT t.id, NULLIF(TRIM(t.pr_head_sha), ''), NULL
         FROM json_each(?1) wanted
         JOIN tasks t ON t.id = wanted.value"
    };
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([serde_json::to_string(&ids)?], |row| {
        Ok((
            row.get::<_, String>(0)?,
            TaskCiHeadSnapshot {
                pr_head_sha: row.get(1)?,
                ci_observed_head_sha: row.get(2)?,
            },
        ))
    })?;
    let mut result = HashMap::new();
    for row in rows {
        let (id, snapshot) = row?;
        if snapshot.pr_head_sha.is_some() || snapshot.ci_observed_head_sha.is_some() {
            result.insert(id, snapshot);
        }
    }
    Ok(result)
}

/// Load the requested row plus its revision chain so the in-memory
/// attach_* helpers see the same sibling/root shape `get_work_tree`
/// builds. Chain roots go in `chores` when they are chore-like; every
/// revision lives in `tasks` (revisions are never chores).
fn load_chain_slices_for_projection(conn: &Connection, task: &Task) -> Result<(Vec<Task>, Vec<Task>)> {
    let mut tasks = Vec::new();
    let mut chores = Vec::new();

    let root_id = if task.kind == TaskKind::Revision {
        match get_chain_root_task(conn, &task.id)? {
            Some(root) => {
                let id = root.id.clone();
                if root.id != task.id {
                    push_projection_row(root, &mut tasks, &mut chores);
                }
                id
            }
            None => task.id.clone(),
        }
    } else {
        task.id.clone()
    };

    for rev_id in collect_chain_revision_ids(conn, &root_id)? {
        if rev_id == task.id {
            continue;
        }
        if let Some(rev) = query_task(conn, &rev_id)? {
            push_projection_row(rev, &mut tasks, &mut chores);
        }
    }

    push_projection_row(task.clone(), &mut tasks, &mut chores);
    Ok((tasks, chores))
}

/// Default `effort_level` for a revision the caller didn't supply one for.
///
/// Design-family chain roots (`design`/`investigation`/`design_postmortem`)
/// default to `large` (→ Opus) rather than the ordinary `small` default: a
/// revision to a design or investigation doc is judgment-heavy, low-volume
/// work whose errors compound into every downstream implementation task, so
/// it warrants the higher tier by default rather than only when explicitly
/// requested. Every other chain root keeps the original `small` default
/// (revision-tasks.md §Q7).
fn default_revision_effort_level(root_kind: &TaskKind) -> &'static str {
    match root_kind {
        TaskKind::Design | TaskKind::Investigation | TaskKind::DesignPostmortem => "large",
        _ => "small",
    }
}

// ── revision name helpers ────────────────────────────────────────────────────

/// Extract a short display name from a revision description.
///
/// Returns the first non-empty, non-blank line of `description`, trimmed.
/// If that first line exceeds 120 characters it is hard-truncated at the
/// nearest word boundary below 120 and an ellipsis is appended. The full
/// description is stored separately in `tasks.description`; the `name`
/// column is just the compact card title.
pub(crate) fn revision_name_from_description(description: &str) -> String {
    for line in description.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return if trimmed.len() <= 120 {
            trimmed.to_owned()
        } else {
            // Walk back to the largest char boundary <= 120 so slicing never
            // splits a multi-byte UTF-8 scalar (a naive `&trimmed[..120]` panics
            // when byte 120 lands mid-character).
            let end = boss_engine_utils::string_clip::floor_char_boundary(trimmed, 120);
            let cutoff = &trimmed[..end];
            match cutoff.rfind(' ') {
                Some(pos) => format!("{}…", &cutoff[..pos]),
                None => format!("{cutoff}…"),
            }
        };
    }
    // Fallback: should not reach here — insert_revision_in_tx enforces non-empty.
    description.trim().to_owned()
}

/// Insert a `kind = 'revision'` task row. Called only after the gate passes.
///
/// `parent_id` is the chain root (the non-revision work item that owns the
/// PR). Callers of [`assert_parent_revisable_and_insert_as_actor`] may pass a revision
/// as the create-time parent selector; that helper resolves to the root and
/// passes the root id here so `parent_task_id` never points at another
/// revision. `root` is the same row, already loaded for inherit fields.
pub fn insert_revision_in_tx(
    conn: &Connection,
    input: CreateRevisionInput,
    parent_id: &str,
    root: &Task,
    actor: &str,
    provenance: Option<&str>,
) -> Result<Task> {
    insert_revision_in_tx_with_creation_provenance(conn, input, parent_id, root, actor, provenance, None)
}

pub(crate) fn insert_revision_in_tx_with_creation_provenance(
    conn: &Connection,
    input: CreateRevisionInput,
    parent_id: &str,
    root: &Task,
    actor: &str,
    provenance: Option<&str>,
    creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
) -> Result<Task> {
    let id = next_id("task");
    let now = now_string();
    let description = input.description.trim().to_owned();
    if description.is_empty() {
        bail!("revision description must be non-empty");
    }
    let explicit_priority = input.priority.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (priority, critical_set_by, critical_set_at) = match explicit_priority {
        Some(raw) => {
            let priority = normalize_priority(Some(raw))?;
            // Explicit `critical` on a revision is a new raise and remains
            // human-only; non-critical overrides are unrestricted.
            if super::critical_priority::is_critical(&priority) {
                super::critical_priority::authorize_priority_write(&priority, None, actor)?;
                (priority, Some(actor.to_owned()), Some(now.clone()))
            } else {
                (priority, None, None)
            }
        }
        None => {
            // Omitted priority inherits the chain root's current priority,
            // including `critical` (propagating human-granted urgency without
            // requiring new authorization).
            let priority = normalize_priority(Some(&root.priority))?;
            if super::critical_priority::is_critical(&priority) {
                (priority, root.critical_set_by.clone(), root.critical_set_at.clone())
            } else {
                (priority, None, None)
            }
        }
    };
    let effort_level = Some(
        input
            .effort_level
            .map(|l| l.as_str().to_owned())
            .unwrap_or_else(|| default_revision_effort_level(&root.kind).to_owned()),
    );
    let (description, effort_matched_rule, effort_reasons) = boss_engine_effort::resolve_effort_provenance_for_create(
        description,
        input.effort_matched_rule,
        input.effort_reasons,
    );
    let model_override = normalize_model_override(input.model_override);
    // Inherit the chain root's capability signal when the caller did not name
    // one: a revision to an investigation is investigation-shaped, a revision
    // to a plain chore is not. When the root itself is unclassified (a row
    // predating the column) the revision stays unclassified too, so it keeps
    // resolving the legacy way rather than being silently re-modelled.
    let reasoning = input.reasoning.or(root.reasoning).map(|mode| mode.as_str().to_owned());
    let driver = normalize_model_override(input.driver);
    let created_via = canonicalize_created_via(input.created_via.as_deref(), &id, "revision");
    // Inherit product, project, and repo from the chain root. A revision
    // by definition lands a follow-up commit on the chain root's PR, which
    // lives in exactly one repo — the root's — so the revision must target
    // the same repo.
    //
    // Copying `root.repo_remote_url` verbatim preserves the per-task repo
    // override invariant (see `enforce_task_repo_invariant`): the root row
    // carries a non-NULL `repo_remote_url` only for multi-repo products
    // whose `product.repo_remote_url` is NULL, so the revision mirrors the
    // same shape. When the product owns the repo, the root's column is NULL
    // and the revision stays NULL too — `resolve_repo_for_work_item` then
    // falls back to the product for both rows.
    //
    // Without this copy, a revision under a multi-repo product had a NULL
    // repo on both the revision row and the (repo-less) product, so
    // `resolve_repo_for_work_item` returned None and the autostarted
    // execution died pre-start with no workspace (issue #840).
    let product_id = &root.product_id;
    let project_id = root.project_id.as_deref();
    let repo_remote_url = root.repo_remote_url.as_deref();
    let short_id = allocate_short_id(conn, product_id)?;
    // `name` is the compact one-line card title. When the coordinator supplies
    // `input.name`, use it verbatim (after trimming); otherwise fall back to
    // deriving the name from the first non-empty line of `description`.
    let name = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| revision_name_from_description(&description));
    crate::task_insert::insert_task_row(
        conn,
        &crate::task_insert::TaskInsert::builder()
            .id(&id)
            .product_id(product_id)
            .maybe_project_id(project_id)
            .kind("revision")
            .name(&name)
            .description(description)
            .created_at(&now)
            .autostart(input.autostart)
            .priority(&priority)
            .created_via(&created_via)
            .maybe_effort_level(effort_level)
            .maybe_model_override(model_override)
            .maybe_reasoning(reasoning)
            .maybe_driver(driver)
            .short_id(short_id)
            .parent_task_id(parent_id)
            .maybe_repo_remote_url(repo_remote_url)
            .maybe_effort_matched_rule(effort_matched_rule)
            .maybe_effort_reasons(effort_reasons)
            .maybe_creation_provenance(creation_provenance.cloned())
            .build(),
        crate::task_status_audit::WriteAttribution { actor, provenance },
        "insert_revision_in_tx",
    )?;
    if super::critical_priority::is_critical(&priority)
        && let (Some(by), Some(at)) = (critical_set_by.as_deref(), critical_set_at.as_deref())
    {
        super::critical_priority::stamp_create_provenance(conn, &id, by, at)?;
    }
    crate::github_dequeue_identity::persist_revision_ci_fix_target(
        conn,
        &id,
        &root.id,
        &created_via,
        &crate::github_dequeue_identity::RevisionCiFixTarget {
            ci_fix_intent: input.ci_fix,
            target_head_sha: input.ci_fix_target_head_sha,
            target_attempt_id: input.ci_fix_target_attempt_id,
        },
    )?;
    // `query_task` reads the trailing `parent_task_id` column (via
    // `map_task_with_parent`), so the returned revision row already carries
    // its parent linkage — callers (`create-revision --json`) can verify it
    // without a second lookup.
    let mut task = query_task(conn, &id)?.with_context(|| format!("missing revision after insert: {id}"))?;
    crate::work_provenance::attach_single(conn, &mut task, "insert_revision_in_tx");
    Ok(task)
}

/// Trim and reduce an empty model slug to `None`. The CLI uses
/// `--model ""` to clear a stored override on update verbs; the
/// engine treats the same shape consistently on create so callers
/// don't have to special-case empty strings. Non-empty strings pass
/// through verbatim — claude is the source of truth on slug
/// resolution (design §Q3).
pub fn normalize_model_override(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// Insert a `kind = 'design'` task as the first row under
/// `project_id`. Used by `create_project` and the migration that
/// backfills design tasks for projects predating this column. The
/// design task always has `ordinal = 0` so it sorts ahead of every
/// `project_task` (which start at `ordinal = 1`) and the dispatcher
/// picks it up first via the existing first-incomplete chain.
///
/// `created_via` is always `engine_auto`: the user did not file the
/// design task directly, the engine added it as a side-effect of
/// project creation (or backfill). That distinction is the entire
/// point of the column — manual chores and engine-spawned ones must
/// be tellable apart in one query.
///
/// The flag ledger uses `actor` / `provenance` from the project-create
/// caller so `--no-autostart` records who staged the seed, not `engine`.
pub fn insert_design_task_for_project_in_tx(
    conn: &Connection,
    project_id: &str,
    input: &CreateProjectInput,
    description: &str,
    actor: &str,
    provenance: Option<&str>,
) -> Result<Task> {
    let id = next_id("task");
    let now = now_string();
    let name = format!("Design {}", input.name);
    let short_id = allocate_short_id(conn, &input.product_id)?;
    crate::task_insert::insert_task_row(
        conn,
        &crate::task_insert::TaskInsert::builder()
            .id(&id)
            .product_id(&input.product_id)
            .project_id(project_id)
            .kind("design")
            .name(&name)
            .description(description)
            .ordinal(0)
            .created_at(&now)
            .autostart(input.autostart)
            .design_reasoning_effort_xhigh(input.design_reasoning_effort_xhigh)
            .created_via(CREATED_VIA_ENGINE_AUTO)
            .short_id(short_id)
            .build(),
        crate::task_status_audit::WriteAttribution { actor, provenance },
        "insert_design_task_for_project_in_tx",
    )?;
    let mut task = query_task(conn, &id)?.with_context(|| format!("missing design task after insert: {id}"))?;
    crate::work_provenance::attach_single(conn, &mut task, "finalize_creation");
    Ok(task)
}

/// Resolve the caller-supplied `created_via` to a stored string. A
/// `None` input lands as `unknown` (the engine app should normally
/// have already substituted a transport-layer hint by the time the
/// row reaches this insert; falling through to `unknown` here is the
/// last-resort safety net). Values outside the documented set are
/// stored verbatim but logged so we can spot undocumented sources
/// sneaking in. `id_for_log` and `kind_for_log` exist only to make
/// the warning useful — they don't affect the stored value.
pub(crate) fn canonicalize_created_via(raw: Option<&str>, id_for_log: &str, kind_for_log: &str) -> String {
    let value = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CREATED_VIA_UNKNOWN);
    if !is_known_created_via(value) {
        tracing::warn!(
            id = %id_for_log,
            kind = %kind_for_log,
            created_via = %value,
            "created_via not in documented set; storing as-is",
        );
    }
    value.to_owned()
}

/// Validate a caller-supplied priority and return the canonical
/// lower-case value. `None`, the empty string, and pure whitespace
/// resolve to the schema default (`medium`) so callers never have
/// to type `--priority medium` explicitly. Anything outside
/// `low` / `medium` / `high` / `critical` is rejected up-front so the
/// engine stays the single source of truth for the vocabulary. This
/// only validates the spelling: whether the caller may *write*
/// `critical` is [`super::critical_priority::authorize_priority_write`]'s
/// decision.
pub fn normalize_priority(value: Option<&str>) -> Result<String> {
    let trimmed = value.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok("medium".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "low" | "medium" | "high" | super::critical_priority::PRIORITY_CRITICAL => Ok(lower),
        other => bail!("invalid priority `{other}`; expected one of low, medium, high, critical"),
    }
}

pub fn insert_execution(conn: &Connection, input: CreateExecutionInput) -> Result<WorkExecution> {
    let repo_remote_url = resolve_execution_repo_remote_url(
        conn,
        &input.work_item_id,
        normalize_optional_text(input.repo_remote_url),
    )?;
    let id = next_id("exec");
    let now = now_string();
    let status = input.status.unwrap_or_default();
    let cube_repo_id = normalize_optional_text(input.cube_repo_id);
    let cube_lease_id = normalize_optional_text(input.cube_lease_id);
    let cube_workspace_id = normalize_optional_text(input.cube_workspace_id);
    let workspace_path = normalize_optional_text(input.workspace_path);
    let priority = input.priority.unwrap_or(0);
    let preferred_workspace_id = normalize_optional_text(input.preferred_workspace_id);
    let started_at = normalize_optional_text(input.started_at);
    let finished_at = normalize_optional_text(input.finished_at);
    let prefer_is_soft: i64 = if input.prefer_is_soft { 1 } else { 0 };
    let allow_dirty: i64 = if input.allow_dirty { 1 } else { 0 };
    let pr_url = normalize_optional_text(input.pr_url);
    // Freeze the owning product's worker branch prefix onto the execution row,
    // mirroring `repo_remote_url`. Kept for backward compatibility.
    let worker_branch_prefix = resolve_execution_worker_branch_prefix(conn, &input.work_item_id)?;
    // Snapshot the branch-naming strategy from the product's editorial_rules
    // at spawn time so the detector can always reconstruct the expected branch
    // name from state.db alone, even after the product rule changes later.
    let branch_naming = resolve_execution_branch_naming(conn, &input.work_item_id)?;
    let branch_naming_json = serde_json::to_string(&branch_naming).unwrap_or_default();

    conn.execute(
        "INSERT INTO work_executions (
            id, work_item_id, kind, status, repo_remote_url, cube_repo_id, cube_lease_id,
            cube_workspace_id, workspace_path, priority, preferred_workspace_id,
            created_at, started_at, finished_at, prefer_is_soft, pr_url, worker_branch_prefix,
            allow_dirty, branch_naming
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            id,
            input.work_item_id,
            input.kind.as_str(),
            status.as_str(),
            repo_remote_url,
            cube_repo_id,
            cube_lease_id,
            cube_workspace_id,
            workspace_path,
            priority,
            preferred_workspace_id,
            now,
            started_at,
            finished_at,
            prefer_is_soft,
            pr_url,
            worker_branch_prefix,
            allow_dirty,
            branch_naming_json,
        ],
    )?;

    // Decide (and durably record) which driver governs this execution —
    // explicit row override, traffic-split allocation, or pool pin —
    // before returning. Dispatch claim and launch composition revalidate
    // this initial decision against current shares and row constraints.
    // Hook routing reads the saved result without changing a live worker.
    //
    // An allocation refusal is scoped to this one execution: record it and
    // keep the row, so a single item with no funded eligible driver cannot
    // roll back execution creation for every other item reconciled in the
    // same product transaction. Claim-time revalidation refuses the row and
    // fails it visibly. Any other error (database access) still propagates.
    record_allocated_driver_at_insert(conn, &id, &input.work_item_id, input.kind, &now)?;

    query_execution(conn, &id)?.with_context(|| format!("missing execution after insert: {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── revision_name_from_description ──────────────────────────────────────

    #[test]
    fn revision_name_skips_leading_blank_and_whitespace_lines() {
        let desc = "\n   \n\t\nFix the flaky retry loop\nmore detail";
        assert_eq!(revision_name_from_description(desc), "Fix the flaky retry loop");
    }

    #[test]
    fn revision_name_short_single_line_passes_through_trimmed() {
        assert_eq!(
            revision_name_from_description("  Tidy up the dispatcher  "),
            "Tidy up the dispatcher"
        );
    }

    #[test]
    fn revision_name_exactly_120_chars_is_verbatim() {
        let line = "a".repeat(120);
        assert_eq!(revision_name_from_description(&line), line);
    }

    #[test]
    fn revision_name_long_line_with_space_truncates_at_word_boundary() {
        // 130 'a's, a space, then a tail word. The cutoff at 120 bytes lands in
        // the run of 'a's; rfind(' ') finds no space before 120, so it hard
        // cuts. Use a layout where a space *does* fall below 120 to exercise the
        // word-boundary branch.
        let head = "word ".repeat(30); // 150 bytes, spaces every 5 chars
        let out = revision_name_from_description(&head);
        // Truncated at the last space at or before byte 120 (byte 119 here:
        // "word " * 24 = 120 bytes, last space at index 119).
        assert!(out.ends_with('…'), "expected ellipsis, got {out:?}");
        assert!(!out.contains("  "), "should cut cleanly at a space: {out:?}");
        // The kept prefix must be whole words only (no trailing partial 'word').
        let kept = out.trim_end_matches('…');
        assert!(kept.split(' ').all(|w| w.is_empty() || w == "word"));
        assert!(kept.len() <= 120);
    }

    #[test]
    fn revision_name_long_line_without_space_hard_cuts() {
        let line = "x".repeat(200);
        let out = revision_name_from_description(&line);
        assert_eq!(out, format!("{}…", "x".repeat(120)));
    }

    #[test]
    fn revision_name_multibyte_straddling_120_byte_boundary_does_not_panic() {
        // One ASCII byte followed by 3-byte scalars: char boundaries fall at
        // bytes 1, 4, 7, ... = 1 + 3k. Byte 120 is *not* a boundary (119 is not
        // divisible by 3), so a naive `&trimmed[..120]` byte-slice would panic.
        let line = format!("a{}", "世".repeat(50)); // 1 + 150 = 151 bytes
        let out = revision_name_from_description(&line);
        // No spaces → hard-cut branch; must end with the ellipsis and stay valid.
        assert!(out.ends_with('…'), "expected ellipsis, got {out:?}");
        let kept = out.trim_end_matches('…');
        // Cut at the largest char boundary <= 120, i.e. byte 118 (1 + 3*39).
        assert_eq!(kept, &line[..118]);
        // Sanity: the kept text is whole characters (String guarantees validity).
        assert!(line.starts_with(kept));
    }

    // ── normalize_priority ──────────────────────────────────────────────────

    #[test]
    fn normalize_priority_defaults_to_medium() {
        assert_eq!(normalize_priority(None).unwrap(), "medium");
        assert_eq!(normalize_priority(Some("")).unwrap(), "medium");
        assert_eq!(normalize_priority(Some("   \t ")).unwrap(), "medium");
    }

    #[test]
    fn normalize_priority_canonicalizes_case_and_whitespace() {
        assert_eq!(normalize_priority(Some("  LOW ")).unwrap(), "low");
        assert_eq!(normalize_priority(Some("Medium")).unwrap(), "medium");
        assert_eq!(normalize_priority(Some("HIGH")).unwrap(), "high");
    }

    #[test]
    fn normalize_priority_rejects_unknown_value() {
        let err = normalize_priority(Some("urgent")).unwrap_err();
        assert!(err.to_string().contains("invalid priority"), "unexpected error: {err}");
    }

    #[test]
    fn normalize_priority_accepts_critical() {
        assert_eq!(normalize_priority(Some(" Critical ")).unwrap(), "critical");
    }

    // ── normalize_model_override ────────────────────────────────────────────

    #[test]
    fn normalize_model_override_none_and_blank_collapse_to_none() {
        assert_eq!(normalize_model_override(None), None);
        assert_eq!(normalize_model_override(Some(String::new())), None);
        assert_eq!(normalize_model_override(Some("   \t".to_owned())), None);
    }

    #[test]
    fn normalize_model_override_trims_and_passes_through() {
        assert_eq!(
            normalize_model_override(Some("  opus  ".to_owned())),
            Some("opus".to_owned())
        );
        assert_eq!(
            normalize_model_override(Some("claude-sonnet-4-6".to_owned())),
            Some("claude-sonnet-4-6".to_owned())
        );
    }

    // ── canonicalize_created_via ────────────────────────────────────────────

    #[test]
    fn canonicalize_created_via_blank_falls_back_to_unknown() {
        assert_eq!(
            canonicalize_created_via(None, "task_x", "revision"),
            CREATED_VIA_UNKNOWN
        );
        assert_eq!(
            canonicalize_created_via(Some(""), "task_x", "revision"),
            CREATED_VIA_UNKNOWN
        );
        assert_eq!(
            canonicalize_created_via(Some("   "), "task_x", "revision"),
            CREATED_VIA_UNKNOWN
        );
    }

    #[test]
    fn canonicalize_created_via_known_values_returned_verbatim() {
        assert_eq!(
            canonicalize_created_via(Some(CREATED_VIA_ENGINE_AUTO), "task_x", "revision"),
            CREATED_VIA_ENGINE_AUTO
        );
        let merge_conflict = "merge-conflict:crz_abc123";
        assert_eq!(
            canonicalize_created_via(Some(merge_conflict), "task_x", "revision"),
            merge_conflict
        );
    }

    // ── attach_has_attachments_flag ─────────────────────────────────────────

    fn attachments_test_image() -> boss_engine_attachments::IngestedImage {
        boss_engine_attachments::IngestedImage {
            content_digest: "deadbeef".to_owned(),
            media_type: boss_protocol::AttachmentMediaType::Png,
            pixel_width: 10,
            pixel_height: 10,
            size_bytes: 128,
            source_name: "shot.png".to_owned(),
        }
    }

    fn attachments_test_task(id: &str, kind: TaskKind, parent_task_id: Option<&str>) -> Task {
        Task::builder()
            .id(id)
            .product_id("prod_1")
            .kind(kind)
            .name("n")
            .description("")
            .status(TaskStatus::Todo)
            .created_at("")
            .updated_at("")
            .maybe_parent_task_id(parent_task_id)
            .build()
    }

    #[test]
    fn flags_only_rows_with_their_own_attachments() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let with_evidence = crate::test_support::create_test_chore(&db, &product.id, "has evidence");
        let without_evidence = crate::test_support::create_test_chore(&db, &product.id, "no evidence");
        let execution = crate::test_support::create_ready_chore_execution(&db, with_evidence.id.clone());
        db.submit_work_attachment(crate::SubmitAttachmentInput {
            execution_id: &execution.id,
            work_item_id: &with_evidence.id,
            image: &attachments_test_image(),
            caption: "",
        })
        .unwrap()
        .unwrap();

        let mut tasks = vec![
            attachments_test_task(&with_evidence.id, TaskKind::Chore, None),
            attachments_test_task(&without_evidence.id, TaskKind::Chore, None),
        ];
        let conn = db.connect().unwrap();
        attach_has_attachments_flag(&conn, &mut tasks, &mut []).unwrap();

        assert!(
            tasks[0].has_attachments,
            "the row with its own evidence must be flagged"
        );
        assert!(!tasks[1].has_attachments, "a row with no evidence must not be flagged");
    }

    #[test]
    fn chain_root_rolls_up_a_revision_childs_attachments() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let root = crate::test_support::create_test_chore(&db, &product.id, "chain root, no evidence of its own");
        let revision_id = "task_revision_flag_test";
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
                 VALUES (?1, ?2, 'revision', 'R1', '', 'todo', '1700000000', '1700000000', ?3)",
                rusqlite::params![revision_id, product.id, root.id],
            )
            .unwrap();
        }
        let revision_execution = crate::test_support::create_ready_chore_execution(&db, revision_id);
        db.submit_work_attachment(crate::SubmitAttachmentInput {
            execution_id: &revision_execution.id,
            work_item_id: revision_id,
            image: &attachments_test_image(),
            caption: "",
        })
        .unwrap()
        .unwrap();

        let mut tasks = vec![
            attachments_test_task(&root.id, TaskKind::Chore, None),
            attachments_test_task(revision_id, TaskKind::Revision, Some(root.id.as_str())),
        ];
        let conn = db.connect().unwrap();
        attach_has_attachments_flag(&conn, &mut tasks, &mut []).unwrap();

        assert!(
            tasks[0].has_attachments,
            "the chain root must be flagged even though its OWN row has no evidence"
        );
        assert!(
            tasks[1].has_attachments,
            "the revision itself must also be flagged for its own evidence"
        );
    }

    #[test]
    fn empty_task_and_chore_slices_are_a_no_op() {
        let (_dir, db) = crate::test_support::open_db();
        let conn = db.connect().unwrap();
        attach_has_attachments_flag(&conn, &mut [], &mut []).unwrap();
    }

    #[test]
    fn canonicalize_created_via_trims_and_stores_undocumented_value_as_is() {
        // Surrounding whitespace is trimmed; an undocumented value is still
        // stored verbatim (logged, not rejected).
        assert_eq!(
            canonicalize_created_via(Some("  some-future-source  "), "task_x", "revision"),
            "some-future-source"
        );
    }

    // ── attach_ready_for_review_flag ─────────────────────────────────────────

    fn review_task(id: &str) -> Task {
        Task::builder()
            .id(id)
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("n")
            .description("")
            .status(TaskStatus::InReview)
            .created_at("")
            .updated_at("")
            .pr_url("https://github.com/org/repo/pull/1")
            .build()
    }

    #[test]
    fn ready_when_open_unblocked_ci_green_and_mergeable() {
        let mut t = review_task("t1");
        t.ci_required_state = Some("success".to_owned());
        t.pr_mergeable_state = Some("mergeable".to_owned());
        let mut tasks = vec![t];
        attach_ready_for_review_flag(&mut tasks, &mut []);
        assert!(tasks[0].ready_for_review);
    }

    #[test]
    fn not_ready_when_blocked() {
        let mut t = review_task("t1");
        t.ci_required_state = Some("success".to_owned());
        t.pr_mergeable_state = Some("mergeable".to_owned());
        t.blocked_reason = Some("merge_conflict".to_owned());
        let mut tasks = vec![t];
        attach_ready_for_review_flag(&mut tasks, &mut []);
        assert!(!tasks[0].ready_for_review);
    }

    #[test]
    fn not_ready_when_in_progress_revision() {
        let mut t = review_task("t1");
        t.ci_required_state = Some("success".to_owned());
        t.pr_mergeable_state = Some("mergeable".to_owned());
        t.has_in_progress_revision = true;
        let mut tasks = vec![t];
        attach_ready_for_review_flag(&mut tasks, &mut []);
        assert!(!tasks[0].ready_for_review);
    }

    #[test]
    fn not_ready_when_ci_failing_pending_unknown_or_missing() {
        for ci_state in [Some("fail"), Some("in_progress"), Some("unknown"), None] {
            let mut t = review_task("t1");
            t.ci_required_state = ci_state.map(str::to_owned);
            t.pr_mergeable_state = Some("mergeable".to_owned());
            let mut tasks = vec![t];
            attach_ready_for_review_flag(&mut tasks, &mut []);
            assert!(
                !tasks[0].ready_for_review,
                "ci_required_state={ci_state:?} should not be ready"
            );
        }
    }

    #[test]
    fn not_ready_when_pr_mergeable_state_conflicting_unknown_or_missing() {
        // mono#2357/mono#2356 regression: a card can show a clean CI check
        // and no badges while GitHub already reports the PR CONFLICTING
        // because the status/blocked_reason reconciliation pass hasn't
        // caught up with the latest merge-poller sweep yet. The flag must
        // read pr_mergeable_state directly rather than trusting the absence
        // of blocked_reason.
        for mergeable_state in [Some("conflicting"), Some("unknown"), None] {
            let mut t = review_task("t1");
            t.ci_required_state = Some("success".to_owned());
            t.pr_mergeable_state = mergeable_state.map(str::to_owned);
            let mut tasks = vec![t];
            attach_ready_for_review_flag(&mut tasks, &mut []);
            assert!(
                !tasks[0].ready_for_review,
                "pr_mergeable_state={mergeable_state:?} should not be ready"
            );
        }
    }

    #[test]
    fn not_ready_when_no_pr_url() {
        let mut t = review_task("t1");
        t.pr_url = None;
        t.ci_required_state = Some("success".to_owned());
        t.pr_mergeable_state = Some("mergeable".to_owned());
        let mut tasks = vec![t];
        attach_ready_for_review_flag(&mut tasks, &mut []);
        assert!(!tasks[0].ready_for_review);
    }

    #[test]
    fn not_ready_when_not_in_review() {
        let mut t = review_task("t1");
        t.status = TaskStatus::Active;
        t.ci_required_state = Some("success".to_owned());
        t.pr_mergeable_state = Some("mergeable".to_owned());
        let mut tasks = vec![t];
        attach_ready_for_review_flag(&mut tasks, &mut []);
        assert!(!tasks[0].ready_for_review);
    }

    /// Regression fixture: the operator's worked example from a live Review
    /// column (2026-07-25), with the underlying PR facts as GitHub actually
    /// reported them once the state was checked directly (the companion
    /// staleness chore, see `attach_ready_for_review_flag`'s doc comment).
    /// Two of the eight cards rendered clean — green CI, no badge, no pill —
    /// while GitHub reported `CONFLICTING`; a naive "no badge, no lock"
    /// implementation would have called three of these ready. With correct
    /// facts, `ready_for_review` must be `false` for every row here.
    #[test]
    fn worked_example_zero_of_eight_are_ready() {
        // mono#2357 — looked clean, PR actually CONFLICTING.
        let mut t3529 = review_task("t3529");
        t3529.ci_required_state = Some("success".to_owned());
        t3529.pr_mergeable_state = Some("conflicting".to_owned());

        // mono#2356 — looked clean, PR actually CONFLICTING.
        let mut t3528 = review_task("t3528");
        t3528.ci_required_state = Some("success".to_owned());
        t3528.pr_mergeable_state = Some("conflicting".to_owned());

        // `in revision` badge (descendant revision where `TaskStatus::can_still_change_pr` holds).
        let in_revision_ids = ["t3519", "t3513", "t3540", "t3537"];
        let mut in_revision_tasks: Vec<Task> = in_revision_ids
            .iter()
            .map(|id| {
                let mut t = review_task(id);
                t.ci_required_state = Some("success".to_owned());
                t.pr_mergeable_state = Some("mergeable".to_owned());
                t.has_in_progress_revision = true;
                t
            })
            .collect();

        // mono#2261 — `Merge Conflict` pill correctly shown.
        let mut t3231 = review_task("t3231");
        t3231.blocked_reason = Some("merge_conflict".to_owned());
        t3231.status = TaskStatus::Blocked;
        t3231.ci_required_state = Some("success".to_owned());
        t3231.pr_mergeable_state = Some("conflicting".to_owned());

        // "Idle detection..." — no badge, no pill, but CI is broken.
        let mut idle_detection = review_task("t_idle_detection");
        idle_detection.ci_required_state = Some("fail".to_owned());
        idle_detection.pr_mergeable_state = Some("mergeable".to_owned());

        let mut tasks = vec![t3529, t3528, t3231, idle_detection];
        tasks.append(&mut in_revision_tasks);
        attach_ready_for_review_flag(&mut tasks, &mut []);

        for task in &tasks {
            assert!(
                !task.ready_for_review,
                "expected {} to be NOT ready, got ready_for_review=true",
                task.id
            );
        }
    }
}
