//! Storage and query helpers for `work_item_dependencies`.
//!
//! Edges are pure (`dependent_id`, `prerequisite_id`, `relation`)
//! triples; the table sits alongside `tasks` and `projects` and is
//! managed by `WorkDb` (see `work.rs`). This module provides the
//! lower-level SQL helpers; higher-level concerns (status mechanics,
//! dispatcher gating) live in the modules that call them.
//!
//! The functions here all take a `rusqlite::Connection` reference so
//! callers can compose them inside an in-flight transaction (cycle
//! check + insert, edge cleanup on prereq delete, etc.).

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result};

mod batch;
pub(crate) mod cycle;
pub(crate) use batch::gating_prereqs_many;
use rusqlite::{Connection, OptionalExtension, params};

use boss_protocol::{TaskKind, WorkItemDependency};

/// The edge type that gates dispatch. Storage permits other values
/// for forward compatibility (`relates-to`, `duplicates`, …) but the
/// dispatcher only reads `blocks` rows: [`gating_prereqs_for`] and
/// `compute_gated_work_item_ids` filter strictly on this relation.
pub const RELATION_BLOCKS: &str = "blocks";

/// A **non-blocking** edge linking two otherwise-parallel siblings that
/// the Planner flagged as likely to co-edit the same files (the soft
/// `merge_order_hints` from a [`boss_protocol::PlannerOutput`]). Unlike
/// [`RELATION_BLOCKS`] it **never gates dispatch** — dispatch gating keys
/// strictly on `blocks` (see `dep_helpers::compute_gated_work_item_ids`
/// and [`gating_prereqs_for`], both of which pass `Some(RELATION_BLOCKS)`).
/// Its purpose is merge sequencing: the later PR of the pair forward-ports
/// preservingly (see the merge-conflict-reduction design, Layer 3 /
/// direction 2, and deletion-recovery postmortem).
pub const RELATION_MERGE_ORDER: &str = "merge_order";

/// Result of `insert_edge` — `Inserted` if a new row was added,
/// `AlreadyExists` if the call was an idempotent re-add (Q6: `add`
/// on an existing edge is a no-op success).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeInsertOutcome {
    Inserted,
    AlreadyExists,
}

/// Add an edge, refusing self-edges and cycles in the dispatch-gating graph.
/// A savepoint keeps validation and insertion in one snapshot, including for
/// autocommit callers. Callers validate endpoint existence and product scope.
pub fn insert_edge(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
    now_epoch: &str,
) -> Result<(WorkItemDependency, EdgeInsertOutcome)> {
    conn.execute_batch("SAVEPOINT dependency_edge_insert")?;
    let result = (|| {
        // Re-adding an existing edge stays idempotent, including legacy graphs.
        if let Some(edge) = query_edge(conn, dependent_id, prerequisite_id, relation)? {
            return Ok((edge, EdgeInsertOutcome::AlreadyExists));
        }
        cycle::validate(conn, dependent_id, prerequisite_id, relation)?;
        // Validation proves this edge cannot create a cycle, so existing cycle
        // membership is unchanged. Do not scan the graph on ordinary inserts.
        insert_validated_edge(conn, dependent_id, prerequisite_id, relation, now_epoch)
    })();
    if result.is_err() {
        conn.execute_batch("ROLLBACK TO dependency_edge_insert")?;
    }
    conn.execute_batch("RELEASE dependency_edge_insert")?;
    result
}

fn insert_validated_edge(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
    now_epoch: &str,
) -> Result<(WorkItemDependency, EdgeInsertOutcome)> {
    let rows = conn.execute(
        "INSERT OR IGNORE INTO work_item_dependencies
            (dependent_id, prerequisite_id, relation, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![dependent_id, prerequisite_id, relation, now_epoch],
    )?;
    let outcome = if rows == 1 {
        EdgeInsertOutcome::Inserted
    } else {
        EdgeInsertOutcome::AlreadyExists
    };
    let edge = query_edge(conn, dependent_id, prerequisite_id, relation)?
        .with_context(|| format!("missing edge after insert: {dependent_id} → {prerequisite_id}"))?;
    Ok((edge, outcome))
}

/// Remove the named edge, if present. Returns `true` when a row was
/// actually deleted, `false` for a no-op delete (Q6: `rm` on a
/// missing edge is a success).
pub fn delete_edge(conn: &Connection, dependent_id: &str, prerequisite_id: &str, relation: &str) -> Result<bool> {
    let rows = conn.execute(
        "DELETE FROM work_item_dependencies
         WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = ?3",
        params![dependent_id, prerequisite_id, relation],
    )?;
    let removed = rows > 0;
    if removed && relation == RELATION_BLOCKS && cycle::any_member(conn, &[dependent_id, prerequisite_id])? {
        cycle::rebuild_members(conn)?;
    }
    Ok(removed)
}

/// True when this `blocks` edge should no longer exist. An edge is stale only
/// when an end is a stored cycle member and either its prerequisite is
/// done/archived or the two ends are a pull-request owner (or a follow-up of
/// that pull request) and a revision of the same chain, which can never both
/// wait on each other. An acyclic owner/revision edge is intentional (for
/// example a conflict revision held behind a live root writer) and is kept.
/// Ordinary finished waits outside a stored cycle stay on disk so a later
/// regression can re-gate.
pub(crate) fn edge_is_stale(conn: &Connection, dependent_id: &str, prerequisite_id: &str) -> Result<bool> {
    if !cycle::any_member(conn, &[dependent_id, prerequisite_id])? {
        return Ok(false);
    }
    if is_same_chain_owner_revision_pair(conn, dependent_id, prerequisite_id)? {
        return Ok(true);
    }
    let Some(status) = lookup_work_item_status_for_gating(conn, prerequisite_id)? else {
        return Ok(false);
    };
    Ok(status_satisfies(&status))
}

/// Drop `blocks` edges touching `work_item_id` that are finished waits or a
/// same-chain owner↔revision cycle. Rebuilds cycle membership once when a
/// dropped edge was a stored member. Returns how many rows were deleted.
pub fn drop_stale_blocks_edges(conn: &Connection, work_item_id: &str) -> Result<usize> {
    let mut drop = Vec::new();
    for edge in list_edges_touching(conn, work_item_id)? {
        if edge.relation != RELATION_BLOCKS {
            continue;
        }
        if edge_is_stale(conn, &edge.dependent_id, &edge.prerequisite_id)? {
            drop.push((edge.dependent_id, edge.prerequisite_id));
        }
    }
    if drop.is_empty() {
        return Ok(0);
    }
    let mut member_ids: Vec<&str> = Vec::new();
    for (dependent, prerequisite) in &drop {
        member_ids.push(dependent);
        member_ids.push(prerequisite);
    }
    let rebuild = cycle::any_member(conn, &member_ids)?;
    let mut deleted = 0usize;
    for (dependent, prerequisite) in &drop {
        let rows = conn.execute(
            "DELETE FROM work_item_dependencies
             WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = ?3",
            params![dependent, prerequisite, RELATION_BLOCKS],
        )?;
        if rows > 0 {
            deleted += 1;
            tracing::info!(
                dependent_id = %dependent,
                prerequisite_id = %prerequisite,
                "engine: dropped stale blocks edge (finished prerequisite or same-chain owner/revision cycle)"
            );
        }
    }
    if rebuild && deleted > 0 {
        cycle::rebuild_members(conn)?;
    }
    Ok(deleted)
}

/// One end is a revision; the other is that revision's chain root or a
/// follow-up of the same chain (`origin_task_short_id` matches the root).
fn is_same_chain_owner_revision_pair(conn: &Connection, a: &str, b: &str) -> Result<bool> {
    let a_kind = lookup_work_item_kind(conn, a)?;
    let b_kind = lookup_work_item_kind(conn, b)?;
    let (revision, other) = match (a_kind.as_deref(), b_kind.as_deref()) {
        (Some("revision"), other_kind) if other_kind != Some("revision") => (a, b),
        (other_kind, Some("revision")) if other_kind != Some("revision") => (b, a),
        _ => return Ok(false),
    };
    let root = crate::chain_root(conn, revision)?;
    if other == root {
        return Ok(true);
    }
    followup_of_root(conn, other, &root)
}

fn followup_of_root(conn: &Connection, id: &str, root_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM tasks followup
            JOIN tasks root ON root.id = ?2
            WHERE followup.id = ?1
              AND followup.kind <> 'revision'
              AND followup.origin_task_short_id IS NOT NULL
              AND followup.origin_task_short_id = root.short_id
         )",
        params![id, root_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// All edges that name `work_item_id` as either endpoint. Useful
/// when a row is being deleted and the engine needs to cascade
/// edge cleanup (Q10: deleted prerequisite drops edges).
pub fn list_edges_touching(conn: &Connection, work_item_id: &str) -> Result<Vec<WorkItemDependency>> {
    let mut stmt = conn.prepare(
        "SELECT dependent_id, prerequisite_id, relation, created_at
         FROM work_item_dependencies
         WHERE dependent_id = ?1 OR prerequisite_id = ?1
         ORDER BY created_at ASC, dependent_id ASC, prerequisite_id ASC",
    )?;
    let rows = stmt.query_map([work_item_id], map_edge)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Edges whose `dependent_id` is `work_item_id` — i.e. the rows that
/// gate `work_item_id`. Only `blocks` rows are returned by default;
/// pass `None` to relation to get every relation type.
pub fn prerequisites_of(
    conn: &Connection,
    work_item_id: &str,
    relation: Option<&str>,
) -> Result<Vec<WorkItemDependency>> {
    edges_for(
        conn,
        "SELECT dependent_id, prerequisite_id, relation, created_at
         FROM work_item_dependencies
         WHERE dependent_id = ?1",
        work_item_id,
        relation,
        "prerequisite_id",
    )
}

/// Edges whose `prerequisite_id` is `work_item_id` — i.e. the rows
/// that depend on `work_item_id`.
pub fn dependents_of(conn: &Connection, work_item_id: &str, relation: Option<&str>) -> Result<Vec<WorkItemDependency>> {
    edges_for(
        conn,
        "SELECT dependent_id, prerequisite_id, relation, created_at
         FROM work_item_dependencies
         WHERE prerequisite_id = ?1",
        work_item_id,
        relation,
        "dependent_id",
    )
}

fn edges_for(
    conn: &Connection,
    base_sql: &str,
    work_item_id: &str,
    relation: Option<&str>,
    order_by_id_column: &str,
) -> Result<Vec<WorkItemDependency>> {
    let mut out = Vec::new();
    if let Some(rel) = relation {
        let sql = format!("{base_sql} AND relation = ?2 ORDER BY created_at ASC, {order_by_id_column} ASC");
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![work_item_id, rel], map_edge)?;
        for row in rows {
            out.push(row?);
        }
    } else {
        let sql = format!("{base_sql} ORDER BY created_at ASC, {order_by_id_column} ASC");
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([work_item_id], map_edge)?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

/// Look up a single edge by its primary key.
pub fn query_edge(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    relation: &str,
) -> Result<Option<WorkItemDependency>> {
    conn.query_row(
        "SELECT dependent_id, prerequisite_id, relation, created_at
         FROM work_item_dependencies
         WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = ?3",
        params![dependent_id, prerequisite_id, relation],
        map_edge,
    )
    .optional()
    .map_err(Into::into)
}

/// Whether a new blocking edge closes a dependency or revision-PR cycle.
/// Non-blocking relations never participate. Same-PR revision sequencing
/// remains valid; an external prerequisite must not wait for that PR to merge.
pub fn would_create_cycle(conn: &Connection, dependent_id: &str, prerequisite_id: &str) -> Result<bool> {
    Ok(cycle::path(conn, dependent_id, prerequisite_id)?.is_some())
}

fn map_edge(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkItemDependency> {
    Ok(WorkItemDependency {
        dependent_id: row.get(0)?,
        prerequisite_id: row.get(1)?,
        relation: row.get(2)?,
        created_at: row.get(3)?,
    })
}

/// Whether `status` counts as a "satisfied" prerequisite for the
/// dependency rule (Q4 / Q10). `done` and `archived` both satisfy: archived
/// work will never complete, so it must not perpetually gate downstream work.
///
/// This is the default (non-revision-aware) form. For a
/// revision-specific gate check, use
/// [`status_satisfies_for_dependent`] instead.
pub fn status_satisfies(status: &str) -> bool {
    matches!(status, "done" | "archived")
}

/// Whether `prereq_status` counts as a satisfied prerequisite when
/// the *dependent* has kind `dependent_kind`.
///
/// The rule is revision-specific: a `revision` task becomes runnable
/// exactly when its prerequisite (the parent task or a preceding
/// revision) reaches `in_review` — the PR is open, work is
/// quiescent, and the revision's job is to add a commit to that PR.
/// Waiting for `done` (merged) is a hard deadlock because by the
/// time the PR merges the revision can no longer push to it.
///
/// This is the status-only part of the rule. `gating_prereqs_for` additionally
/// requires the prerequisite to share the revision's chain root before accepting
/// `in_review`, for every `blocks` edge including explicit `--depends-on` edges.
/// Unrelated prerequisites must reach `done` or `archived`.
/// For all non-revision dependents the standard `done`/`archived` rules
/// apply.
/// Display counterpart: `ChatViewModel+Dependencies.swift`
/// `prerequisiteStatusSatisfies`; keep its display rule and tests in sync.
pub fn status_satisfies_for_dependent(prereq_status: &str, dependent_kind: Option<&str>) -> bool {
    if dependent_kind == Some("revision") && prereq_status == "in_review" {
        return true;
    }
    status_satisfies(prereq_status)
}

/// Look up the `kind` column for a task row. Returns `None` for
/// project ids, unknown ids, and soft-deleted rows.
pub fn lookup_work_item_kind(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    if !work_item_id.starts_with("task_") {
        return Ok(None);
    }
    conn.query_row(
        "SELECT kind FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
        params![work_item_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Look up the current status of a work item in either `tasks` or
/// `projects`. Returns `None` for unknown / soft-deleted ids; the
/// caller decides whether that's an error or a "treat as satisfied"
/// signal (a soft-deleted prereq has its edge dropped immediately,
/// so this code path should rarely see one).
pub fn lookup_work_item_status(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    if work_item_id.starts_with("proj_") {
        return conn
            .query_row(
                "SELECT status FROM projects WHERE id = ?1",
                params![work_item_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into);
    }
    if work_item_id.starts_with("task_") {
        return conn
            .query_row(
                "SELECT status FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into);
    }
    Ok(None)
}

/// Look up a work item's status for dependency evaluation, including a
/// tombstoned task row. An archived revision is tombstoned in the same write
/// that gives it `status = 'archived'`; hiding it here would turn that known,
/// satisfying status into an indistinguishable missing prerequisite.
///
/// This is deliberately narrower than [`lookup_work_item_status`]: ordinary
/// work-item reads retain their live-row contract, while dependency code can
/// still distinguish an archived prerequisite from a genuinely unknown id.
pub fn lookup_work_item_status_for_gating(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    if work_item_id.starts_with("proj_") {
        return conn
            .query_row(
                "SELECT status FROM projects WHERE id = ?1",
                params![work_item_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into);
    }
    if work_item_id.starts_with("task_") {
        return conn
            .query_row("SELECT status FROM tasks WHERE id = ?1", params![work_item_id], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .map_err(Into::into);
    }
    Ok(None)
}

/// Whether `a` and `b` share a revision chain root.
fn same_revision_chain(conn: &Connection, a: &str, b: &str) -> Result<bool> {
    Ok(crate::chain_root(conn, a)? == crate::chain_root(conn, b)?)
}

/// A same-chain revision that is not a live writer cannot complete, so it
/// must not keep gating a later revision on the same PR.
fn dead_same_chain_revision_writer(
    conn: &Connection,
    dependent_kind: Option<&str>,
    dependent_id: &str,
    prerequisite_id: &str,
) -> Result<bool> {
    if dependent_kind != Some("revision") {
        return Ok(false);
    }
    if lookup_work_item_kind(conn, prerequisite_id)?.as_deref() != Some("revision") {
        return Ok(false);
    }
    if !same_revision_chain(conn, dependent_id, prerequisite_id)? {
        return Ok(false);
    }
    Ok(!crate::is_live_chain_writer(conn, prerequisite_id)?)
}

/// Whether `prerequisite_id` is a settled `revision` (`done`, `archived`, or
/// `in_review` with no live/queued writer) on the same chain as revision
/// `dependent_id` and is not part of a structural dependency cycle.
///
/// Dead-halted `blocked` prerequisites are intentionally NOT deleted here: they
/// can be revived later (for example via a resume answer), so they remain
/// non-gating via [`dead_same_chain_revision_writer`] in [`gating_prereqs_for`]
/// without erasing FIFO ordering if revived.
pub(crate) fn satisfied_same_chain_revision_edge(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
) -> Result<bool> {
    if lookup_work_item_kind(conn, dependent_id)?.as_deref() != Some("revision") {
        return Ok(false);
    }
    let prereq: Option<(String, String)> = if prerequisite_id.starts_with("task_") {
        conn.query_row(
            "SELECT kind, status FROM tasks WHERE id = ?1",
            [prerequisite_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    } else {
        None
    };
    let Some((prereq_kind, prereq_status)) = prereq else {
        return Ok(false);
    };
    if prereq_kind != "revision" {
        return Ok(false);
    }
    if !matches!(prereq_status.as_str(), "done" | "archived" | "in_review") {
        return Ok(false);
    }
    if !same_revision_chain(conn, dependent_id, prerequisite_id)? {
        return Ok(false);
    }
    if cycle::any_member(conn, &[dependent_id, prerequisite_id])? {
        return Ok(false);
    }
    if crate::revision_sequencing::conflict_writer_gate(conn, dependent_id, prerequisite_id)? == Some(true) {
        return Ok(false);
    }
    Ok(!crate::is_live_chain_writer(conn, prerequisite_id)?)
}

/// Delete satisfied same-chain revision-to-revision `blocks` edges whose
/// prerequisite is `prereq_id`, returning each affected `dependent_id`.
///
/// Same-chain revision edges exist only to serialise active/queued PR writers.
/// Once the prerequisite revision has settled (`in_review` with no pending/live
/// writer, `done`, or `archived`), deleting the edge keeps `depend list`, board
/// projections, and unblock sweeps free of stale prior-revision blockers while
/// preserving dead-halted `blocked` edges (which stay non-gating via
/// [`dead_same_chain_revision_writer`]) and all edges to external tasks,
/// chores, or projects.
pub(crate) fn clear_satisfied_same_chain_revision_edges_for_prereq(
    conn: &Connection,
    prereq_id: &str,
) -> Result<Vec<String>> {
    let mut cleared = Vec::new();
    for edge in dependents_of(conn, prereq_id, Some(RELATION_BLOCKS))? {
        if satisfied_same_chain_revision_edge(conn, &edge.dependent_id, prereq_id)?
            && delete_edge(conn, &edge.dependent_id, prereq_id, RELATION_BLOCKS)?
        {
            cleared.push(edge.dependent_id);
        }
    }
    Ok(cleared)
}

/// Delete satisfied same-chain revision-to-revision `blocks` edges whose
/// dependent is `dependent_id`, returning the number of edges removed.
pub(crate) fn clear_satisfied_same_chain_revision_edges_for_dependent(
    conn: &Connection,
    dependent_id: &str,
) -> Result<usize> {
    let mut removed = 0usize;
    for edge in prerequisites_of(conn, dependent_id, Some(RELATION_BLOCKS))? {
        if satisfied_same_chain_revision_edge(conn, dependent_id, &edge.prerequisite_id)?
            && delete_edge(conn, dependent_id, &edge.prerequisite_id, RELATION_BLOCKS)?
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Find all persisted `blocks` edges between two revisions on the same chain
/// whose prerequisite revision has settled (`done`, `archived`, or `in_review`
/// with no live or queued writer).
pub(crate) fn find_satisfied_same_chain_revision_edges(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT d.dependent_id, d.prerequisite_id
         FROM work_item_dependencies d
         JOIN tasks dep ON dep.id = d.dependent_id
         JOIN tasks pre ON pre.id = d.prerequisite_id
         WHERE d.relation = 'blocks'
           AND dep.kind = 'revision'
           AND dep.deleted_at IS NULL
           AND pre.kind = 'revision'
           AND pre.status IN ('done', 'archived', 'in_review')
         ORDER BY d.created_at ASC, d.dependent_id ASC, d.prerequisite_id ASC",
    )?;
    let candidates: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    let mut out = Vec::new();
    for (dependent_id, prerequisite_id) in candidates {
        if satisfied_same_chain_revision_edge(conn, &dependent_id, &prerequisite_id)? {
            out.push((dependent_id, prerequisite_id));
        }
    }
    Ok(out)
}

/// Return the prerequisite ids that currently *gate* `work_item_id`
/// — `blocks` edges whose prereq has not reached a satisfied
/// status. Used by both the dispatcher (to demote a gated dependent
/// to `waiting_dependency`) and the auto-block / unblock path.
///
/// The satisfaction check is revision-aware: for `kind = 'revision'`
/// dependents only a same-chain prerequisite also satisfies at `in_review`
/// (the PR is open and the revision can push to it). Unrelated prerequisites
/// still gate until done/archived. This applies to every `blocks` edge,
/// including explicit `--depends-on` edges, not just prerequisite questions.
/// For all other dependents the standard `done`/`archived` rules apply.
///
/// A same-chain revision prerequisite that is not a live writer
/// (`live_chain_writer_sql`) also does not gate: a `blocked: worker_failed`
/// / `spawning_attempt_retired_unsuccessfully` sibling with no live
/// execution never completes, so a persisted `blocks` edge onto it must
/// not hold the later revision in `blocked: dependency` forever.
/// `maybe_engine_unblock_dependent` and the dep-unblock sweep re-evaluate
/// this predicate.
pub fn gating_prereqs_for(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let (_, prerequisites, dependent_kind) = cycle::prerequisites(conn, work_item_id)?;
    // Membership is stored on edge writes. This read is an indexed lookup plus
    // the item's own `blocks` rows, not a whole-graph CTE.
    // A done or archived prerequisite never gates, even inside a stored cycle;
    // a live cycle member still gates. Finished waits inside a stored cycle are
    // dropped so the cycle stops being reported.
    let mut gating = Vec::new();
    for prerequisite_id in prerequisites {
        // Conflict fixes wait for writers to stop, not for their successful
        // delivery. A failed writer must not strand the branch's rebase.
        if dependent_kind.as_deref() == Some("revision")
            && let Some(waiting) =
                crate::revision_sequencing::conflict_writer_gate(conn, work_item_id, &prerequisite_id)?
        {
            if waiting {
                gating.push(prerequisite_id);
            }
            continue;
        }
        let status = lookup_work_item_status_for_gating(conn, &prerequisite_id)?;
        match status {
            Some(s) if status_satisfies_for_dependent(&s, dependent_kind.as_deref()) => {
                // The `in_review` relaxation exists so a revision can push to
                // its own chain's open PR. A prerequisite outside that chain
                // (an unrelated task linked by a prerequisite question) must
                // actually land before the revision runs.
                if dependent_kind.as_deref() == Some("revision")
                    && s == "in_review"
                    && (!same_revision_chain(conn, work_item_id, &prerequisite_id)?
                        || crate::is_live_chain_writer(conn, &prerequisite_id)?)
                {
                    gating.push(prerequisite_id);
                }
            }
            _ => {
                if dead_same_chain_revision_writer(conn, dependent_kind.as_deref(), work_item_id, &prerequisite_id)? {
                    continue;
                }
                gating.push(prerequisite_id);
            }
        }
    }
    if dependent_kind.as_deref() == Some("revision") {
        for id in crate::revision_sequencing::queued_behind_conflict_fixes(conn, work_item_id)? {
            if !gating.contains(&id) {
                gating.push(id);
            }
        }
    }
    Ok(gating)
}

/// Batched counterpart to [`gating_prereqs_for`] for board/card projection.
///
/// Returns each dependent id in `items` that has at least one currently unmet
/// `blocks` prerequisite, mapped to its unmet prerequisite ids in creation
/// order. Non-revision, non-cyclic items are resolved in a single indexed SQL
/// statement so large boards avoid N+1 queries; revision and cyclic items with
/// candidate edges delegate to [`gating_prereqs_for`] so same-chain `in_review`,
/// dead-writer, and cycle semantics stay single-source-of-truth.
pub(crate) fn unmet_blocks_prereqs_batch(
    conn: &Connection,
    items: &[(&str, &TaskKind)],
) -> Result<HashMap<String, Vec<String>>> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let kind_by_id: HashMap<&str, &TaskKind> = items.iter().copied().collect();
    let ids: Vec<&str> = items.iter().map(|(id, _)| *id).collect();
    let ids_json = serde_json::to_string(&ids)?;

    let mut stmt = conn.prepare(
        "SELECT d.dependent_id,
                d.prerequisite_id,
                EXISTS(SELECT 1 FROM dependency_cycle_members m WHERE m.work_item_id = d.dependent_id) AS is_cyclic
         FROM (SELECT value AS id FROM json_each(?1)) o
         JOIN work_item_dependencies d INDEXED BY work_item_dependencies_dependent_idx
           ON d.dependent_id = o.id AND d.relation = 'blocks'
         LEFT JOIN tasks pre_t ON pre_t.id = d.prerequisite_id
         LEFT JOIN projects pre_p ON pre_p.id = d.prerequisite_id
         WHERE COALESCE(pre_t.status, pre_p.status, '') NOT IN ('done', 'archived')
         ORDER BY d.dependent_id ASC, d.created_at ASC, d.prerequisite_id ASC",
    )?;
    let rows = stmt.query_map([ids_json], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })?;

    let mut by_dependent: HashMap<String, Vec<String>> = HashMap::new();
    let mut needs_full_eval: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        let (dependent_id, prerequisite_id, is_cyclic) = row?;
        let is_revision = kind_by_id
            .get(dependent_id.as_str())
            .is_some_and(|kind| **kind == TaskKind::Revision);
        if is_revision || is_cyclic {
            needs_full_eval.insert(dependent_id);
        } else {
            let entry = by_dependent.entry(dependent_id).or_default();
            if !entry.contains(&prerequisite_id) {
                entry.push(prerequisite_id);
            }
        }
    }
    drop(stmt);

    for dependent_id in needs_full_eval {
        let prereqs = gating_prereqs_for(conn, &dependent_id)?;
        if prereqs.is_empty() {
            by_dependent.remove(&dependent_id);
        } else {
            by_dependent.insert(dependent_id, prereqs);
        }
    }

    Ok(by_dependent)
}

/// A `merge_order` sibling that has already merged — the "first" side of a
/// pairing whose surfaces the later PR's forward-port must preserve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOrderMergedSibling {
    /// The merged sibling's task id.
    pub task_id: String,
    /// Its PR url, if recorded — so the forward-port brief can name it.
    pub pr_url: Option<String>,
}

/// One end of a `merge_order` pairing, resolved for `work_item_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOrderSibling {
    /// The *other* work item in the pairing.
    pub sibling_id: String,
    /// `true` when `work_item_id` is the `dependent_id` of the edge — the
    /// canonical "later" side (the one the dispatch stagger delays). `false`
    /// when it is the `prerequisite_id` (the canonical "first" side).
    pub work_item_is_later: bool,
}

/// Every `merge_order` peer of `work_item_id`, in either direction. Because
/// a `merge_order` edge is a soft, undirected *pairing* (the stored
/// direction is only a canonical tiebreaker), callers that need "the other
/// task in the pair" must look both ways. Ordering is stable
/// (created_at ASC, then sibling id ASC) so callers are deterministic.
///
/// Never consulted by dispatch gating — that path is `blocks`-only. Used by
/// the merge-sequencing paths (forward-port brief stamping, dispatch
/// stagger).
pub fn merge_order_siblings(conn: &Connection, work_item_id: &str) -> Result<Vec<MergeOrderSibling>> {
    let mut out = Vec::new();
    // Edges where this item is the dependent (canonical "later") side.
    for edge in prerequisites_of(conn, work_item_id, Some(RELATION_MERGE_ORDER))? {
        out.push(MergeOrderSibling {
            sibling_id: edge.prerequisite_id,
            work_item_is_later: true,
        });
    }
    // Edges where this item is the prerequisite (canonical "first") side.
    for edge in dependents_of(conn, work_item_id, Some(RELATION_MERGE_ORDER))? {
        out.push(MergeOrderSibling {
            sibling_id: edge.dependent_id,
            work_item_is_later: false,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn fresh_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY, name TEXT, kind TEXT NOT NULL DEFAULT 'chore',
                parent_task_id TEXT, status TEXT NOT NULL, deleted_at TEXT,
                short_id INTEGER, origin_task_short_id INTEGER
            );
            CREATE TABLE work_item_dependencies (
                dependent_id     TEXT NOT NULL,
                prerequisite_id  TEXT NOT NULL,
                relation         TEXT NOT NULL DEFAULT 'blocks',
                created_at       TEXT NOT NULL,
                PRIMARY KEY (dependent_id, prerequisite_id, relation),
                CHECK (dependent_id <> prerequisite_id)
            );
            CREATE TABLE dependency_cycle_members (work_item_id TEXT PRIMARY KEY NOT NULL);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn insert_then_idempotent_reinsert() {
        let conn = fresh_db();
        let (edge, outcome) = insert_edge(&conn, "task_a", "task_b", RELATION_BLOCKS, "1000").unwrap();
        assert_eq!(outcome, EdgeInsertOutcome::Inserted);
        assert_eq!(edge.dependent_id, "task_a");
        assert_eq!(edge.prerequisite_id, "task_b");
        assert_eq!(edge.relation, RELATION_BLOCKS);

        let (_, outcome2) = insert_edge(&conn, "task_a", "task_b", RELATION_BLOCKS, "9999").unwrap();
        assert_eq!(outcome2, EdgeInsertOutcome::AlreadyExists);
    }

    #[test]
    fn delete_returns_false_for_missing_edge() {
        let conn = fresh_db();
        let removed = delete_edge(&conn, "task_a", "task_b", RELATION_BLOCKS).unwrap();
        assert!(!removed);
        let _ = insert_edge(&conn, "task_a", "task_b", RELATION_BLOCKS, "1").unwrap();
        let removed = delete_edge(&conn, "task_a", "task_b", RELATION_BLOCKS).unwrap();
        assert!(removed);
    }

    #[test]
    fn cycle_detection_catches_two_step_loops() {
        let conn = fresh_db();
        insert_edge(&conn, "task_a", "task_b", RELATION_BLOCKS, "1").unwrap();
        // Adding `task_b → task_a` would close the loop.
        assert!(would_create_cycle(&conn, "task_b", "task_a").unwrap());
        // But `task_b → task_c` is fine.
        assert!(!would_create_cycle(&conn, "task_b", "task_c").unwrap());
    }

    #[test]
    fn cycle_detection_catches_self_loop() {
        let conn = fresh_db();
        assert!(would_create_cycle(&conn, "task_a", "task_a").unwrap());
    }

    #[test]
    fn cycle_detection_walks_multi_hop() {
        let conn = fresh_db();
        insert_edge(&conn, "task_a", "task_b", RELATION_BLOCKS, "1").unwrap();
        insert_edge(&conn, "task_b", "task_c", RELATION_BLOCKS, "2").unwrap();
        insert_edge(&conn, "task_c", "task_d", RELATION_BLOCKS, "3").unwrap();
        // a → b → c → d. Adding d → a closes a 4-cycle.
        assert!(would_create_cycle(&conn, "task_d", "task_a").unwrap());
        // Adding e → a is fine.
        assert!(!would_create_cycle(&conn, "task_e", "task_a").unwrap());
    }

    // ── merge_order: non-blocking pairing ───────────────────────────────────

    /// A `merge_order` edge must never manufacture a false cycle that would
    /// reject a legitimate `blocks` edge in the reverse direction. `blocks`
    /// and `merge_order` are independent graphs.
    #[test]
    fn merge_order_edge_does_not_block_reverse_blocks_edge() {
        let conn = fresh_db();
        insert_edge(&conn, "task_a", "task_b", RELATION_MERGE_ORDER, "1").unwrap();
        // A `blocks` B→A must still be allowed — the merge_order A→B edge is
        // invisible to the (blocks-scoped) cycle walk.
        assert!(
            !would_create_cycle(&conn, "task_b", "task_a").unwrap(),
            "a merge_order edge must not gate a reverse blocks edge",
        );
        // And a genuine blocks cycle is still caught.
        insert_edge(&conn, "task_b", "task_a", RELATION_BLOCKS, "2").unwrap();
        assert!(would_create_cycle(&conn, "task_a", "task_b").unwrap());
    }

    /// `merge_order` edges are never returned by the blocks-only gating query.
    #[test]
    fn merge_order_edge_is_not_a_gating_prereq() {
        let conn = fresh_db();
        insert_edge(&conn, "task_later", "task_first", RELATION_MERGE_ORDER, "1").unwrap();
        // No `blocks` prerequisites → nothing gates task_later even though a
        // merge_order edge names task_first.
        let blocks_prereqs = prerequisites_of(&conn, "task_later", Some(RELATION_BLOCKS)).unwrap();
        assert!(
            blocks_prereqs.is_empty(),
            "merge_order must not appear as a blocks prereq"
        );
    }

    /// `merge_order_siblings` resolves the peer in both directions with the
    /// correct "later" flag.
    #[test]
    fn merge_order_siblings_resolves_both_directions() {
        let conn = fresh_db();
        // Canonical edge: task_first (prereq) → task_later (dependent).
        insert_edge(&conn, "task_later", "task_first", RELATION_MERGE_ORDER, "1").unwrap();

        let for_later = merge_order_siblings(&conn, "task_later").unwrap();
        assert_eq!(for_later.len(), 1);
        assert_eq!(for_later[0].sibling_id, "task_first");
        assert!(for_later[0].work_item_is_later, "the dependent side is the later side");

        let for_first = merge_order_siblings(&conn, "task_first").unwrap();
        assert_eq!(for_first.len(), 1);
        assert_eq!(for_first[0].sibling_id, "task_later");
        assert!(
            !for_first[0].work_item_is_later,
            "the prerequisite side is the first side"
        );

        // A pure blocks edge must not show up as a merge_order sibling.
        insert_edge(&conn, "task_later", "task_gate", RELATION_BLOCKS, "2").unwrap();
        assert_eq!(merge_order_siblings(&conn, "task_later").unwrap().len(), 1);
    }

    #[test]
    fn list_endpoints_match_direction() {
        let conn = fresh_db();
        insert_edge(&conn, "task_a", "task_b", RELATION_BLOCKS, "1").unwrap();
        insert_edge(&conn, "task_a", "task_c", RELATION_BLOCKS, "2").unwrap();
        insert_edge(&conn, "task_d", "task_a", RELATION_BLOCKS, "3").unwrap();

        let prereqs_of_a = prerequisites_of(&conn, "task_a", Some(RELATION_BLOCKS)).unwrap();
        assert_eq!(prereqs_of_a.len(), 2);
        assert_eq!(prereqs_of_a[0].prerequisite_id, "task_b");
        assert_eq!(prereqs_of_a[1].prerequisite_id, "task_c");

        let dependents_of_a = dependents_of(&conn, "task_a", Some(RELATION_BLOCKS)).unwrap();
        assert_eq!(dependents_of_a.len(), 1);
        assert_eq!(dependents_of_a[0].dependent_id, "task_d");
    }

    // ── status_satisfies_for_dependent / revision-gate semantics ────────────

    /// A non-revision dependent accepts terminal `done` or `archived` from a
    /// task prereq; `in_review` must NOT satisfy it.
    #[test]
    fn in_review_does_not_satisfy_non_revision_dependent() {
        assert!(
            !status_satisfies_for_dependent("in_review", Some("chore")),
            "chore dependent: in_review must NOT satisfy"
        );
        assert!(
            !status_satisfies_for_dependent("in_review", None),
            "no kind: in_review must NOT satisfy"
        );
        assert!(
            status_satisfies_for_dependent("done", Some("chore")),
            "chore dependent: done must satisfy"
        );
        assert!(
            status_satisfies_for_dependent("archived", Some("chore")),
            "chore dependent: archived must release the dependent"
        );
    }

    /// A revision dependent must unblock when its prerequisite reaches
    /// `in_review`; it must also accept `done` (merged) as satisfying.
    #[test]
    fn in_review_satisfies_revision_dependent() {
        assert!(
            status_satisfies_for_dependent("in_review", Some("revision")),
            "revision dependent: in_review must satisfy"
        );
        assert!(
            status_satisfies_for_dependent("done", Some("revision")),
            "revision dependent: done must also satisfy"
        );
        assert!(
            !status_satisfies_for_dependent("todo", Some("revision")),
            "revision dependent: todo must NOT satisfy"
        );
        assert!(
            !status_satisfies_for_dependent("active", Some("revision")),
            "revision dependent: active must NOT satisfy"
        );
    }

    /// Projects satisfy on `done` or `archived`; the revision rule only
    /// applies to task prereqs (project `in_review` does not exist in the
    /// status machine, but guard anyway).
    #[test]
    fn project_prereq_satisfies_on_done_or_archived() {
        assert!(status_satisfies_for_dependent("done", Some("revision")));
        assert!(status_satisfies_for_dependent("archived", Some("revision")));
        assert!(!status_satisfies_for_dependent("active", Some("revision")));
    }

    /// A tombstoned archived prerequisite must not gate its dependent —
    /// pins the deliberate `None`-still-gates / `archived`-never-gates
    /// split in [`lookup_work_item_status_for_gating`] at the level
    /// [`gating_prereqs_for`] actually consumes it, rather than only
    /// transitively through the sweep/cascade integration tests.
    #[test]
    fn gating_prereqs_for_excludes_a_tombstoned_archived_prereq() {
        let conn = fresh_db();
        conn.execute(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES ('task_dependent', 'chore', 'todo', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES ('task_prereq', 'chore', 'archived', '1')",
            [],
        )
        .unwrap();
        insert_edge(&conn, "task_dependent", "task_prereq", RELATION_BLOCKS, "1").unwrap();

        assert!(
            gating_prereqs_for(&conn, "task_dependent").unwrap().is_empty(),
            "a tombstoned archived prerequisite must not gate its dependent"
        );
    }

    /// An edge naming a prerequisite row that does not exist at all must
    /// still gate — only a row that genuinely exists with
    /// `status = 'archived'` is exempt.
    #[test]
    fn gating_prereqs_for_still_gates_on_a_missing_prerequisite_row() {
        let conn = fresh_db();
        conn.execute(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES ('task_dependent', 'chore', 'todo', NULL)",
            [],
        )
        .unwrap();
        insert_edge(&conn, "task_dependent", "task_missing", RELATION_BLOCKS, "1").unwrap();

        assert_eq!(
            gating_prereqs_for(&conn, "task_dependent").unwrap(),
            vec!["task_missing".to_owned()],
            "an edge naming a row that doesn't exist at all must still gate"
        );
    }

    #[test]
    fn gating_prereqs_for_excludes_a_done_prereq() {
        let conn = fresh_db();
        conn.execute(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES ('task_dependent', 'chore', 'todo', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES ('task_prereq', 'chore', 'done', NULL)",
            [],
        )
        .unwrap();
        insert_edge(&conn, "task_dependent", "task_prereq", RELATION_BLOCKS, "1").unwrap();
        assert!(
            gating_prereqs_for(&conn, "task_dependent").unwrap().is_empty(),
            "a done prerequisite must not gate its dependent"
        );
    }

    #[test]
    fn gating_prereqs_for_excludes_a_done_prereq_even_on_a_cycle() {
        let conn = fresh_db();
        conn.execute(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES
             ('task_a', 'chore', 'todo', NULL),
             ('task_b', 'chore', 'done', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_item_dependencies
             (dependent_id, prerequisite_id, relation, created_at)
             VALUES ('task_a', 'task_b', 'blocks', '1'), ('task_b', 'task_a', 'blocks', '1')",
            [],
        )
        .unwrap();
        cycle::rebuild_members(&conn).unwrap();
        assert!(
            gating_prereqs_for(&conn, "task_a").unwrap().is_empty(),
            "a done cycle member must not keep gating dispatch"
        );
        assert_eq!(
            gating_prereqs_for(&conn, "task_b").unwrap(),
            vec!["task_a".to_owned()],
            "a live cycle member still gates the other side"
        );
    }

    #[test]
    fn drop_stale_blocks_edges_keeps_ordinary_finished_waits() {
        let conn = fresh_db();
        conn.execute_batch(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES
             ('task_dependent', 'chore', 'todo', NULL),
             ('task_done', 'chore', 'done', NULL),
             ('task_archived', 'chore', 'archived', NULL),
             ('task_live', 'chore', 'todo', NULL)",
        )
        .unwrap();
        insert_edge(&conn, "task_dependent", "task_done", RELATION_BLOCKS, "1").unwrap();
        insert_edge(&conn, "task_dependent", "task_archived", RELATION_BLOCKS, "1").unwrap();
        insert_edge(&conn, "task_dependent", "task_live", RELATION_BLOCKS, "1").unwrap();
        assert_eq!(drop_stale_blocks_edges(&conn, "task_dependent").unwrap(), 0);
        assert!(
            query_edge(&conn, "task_dependent", "task_done", RELATION_BLOCKS)
                .unwrap()
                .is_some()
        );
        assert!(
            query_edge(&conn, "task_dependent", "task_archived", RELATION_BLOCKS)
                .unwrap()
                .is_some()
        );
        assert!(
            query_edge(&conn, "task_dependent", "task_live", RELATION_BLOCKS)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn drop_stale_blocks_edges_removes_finished_cycle_members() {
        let conn = fresh_db();
        conn.execute_batch(
            "INSERT INTO tasks (id, kind, status, deleted_at) VALUES
             ('task_a', 'chore', 'todo', NULL),
             ('task_b', 'chore', 'done', NULL)",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES ('task_a', 'task_b', 'blocks', '1'), ('task_b', 'task_a', 'blocks', '1')",
        )
        .unwrap();
        cycle::rebuild_members(&conn).unwrap();
        assert!(drop_stale_blocks_edges(&conn, "task_a").unwrap() >= 1);
        assert!(
            query_edge(&conn, "task_a", "task_b", RELATION_BLOCKS)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn drop_stale_blocks_edges_breaks_an_owner_revision_cycle() {
        let conn = fresh_db();
        conn.execute_batch(
            "INSERT INTO tasks (id, kind, status, deleted_at, short_id, origin_task_short_id, parent_task_id) VALUES
             ('task_root', 'chore', 'in_review', NULL, 1, NULL, NULL),
             ('task_revision', 'revision', 'todo', NULL, 2, NULL, 'task_root'),
             ('task_followup', 'followup', 'todo', NULL, 3, 1, NULL)",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES ('task_followup', 'task_revision', 'blocks', '1'),
                    ('task_revision', 'task_followup', 'blocks', '1'),
                    ('task_root', 'task_revision', 'blocks', '1')",
        )
        .unwrap();
        cycle::rebuild_members(&conn).unwrap();
        assert!(cycle::any_member(&conn, &["task_followup", "task_revision", "task_root"]).unwrap());
        assert!(drop_stale_blocks_edges(&conn, "task_followup").unwrap() >= 2);
        assert!(
            query_edge(&conn, "task_followup", "task_revision", RELATION_BLOCKS)
                .unwrap()
                .is_none()
        );
        assert!(
            query_edge(&conn, "task_revision", "task_followup", RELATION_BLOCKS)
                .unwrap()
                .is_none()
        );
        assert!(drop_stale_blocks_edges(&conn, "task_root").unwrap() >= 1);
        assert!(
            query_edge(&conn, "task_root", "task_revision", RELATION_BLOCKS)
                .unwrap()
                .is_none()
        );
        assert!(!cycle::any_member(&conn, &["task_followup", "task_revision", "task_root"]).unwrap());
    }
}
