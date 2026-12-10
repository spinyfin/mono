//! Releasing the revisions a review decision settles.
//!
//! A revision never opens its own PR. When its run ends, the engine holds the
//! task `active` until a review decision on the push it contributed releases
//! it. That decision is either a verdict applied for a batch, or a batch that
//! failed terminally. Both find the revision the same way, through the head
//! the revision's latest completed run is recorded as having contributed
//! (`work_executions.revision_stop_contributed_head`), so the lookup lives
//! here once rather than being copied into each decision path.
//!
//! A revision whose run recorded no head at all can never be found by that
//! lookup. That is a defect somewhere upstream (a path that created a review
//! for the revision without recording the head), and left alone it strands the
//! revision `active` with nothing in the logs or on the board. After every
//! decision, [`report_revisions_left_held_in_tx`] logs every revision still
//! held `active`, raises an attention item on each unplaceable one, and
//! reconciles any open item on a chain revision that is no longer unplaceable.

use std::collections::HashSet;

use anyhow::Result;
use rusqlite::{Connection, Transaction, params};

use boss_engine_storage_values::attention_kinds::PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND;

/// Which terminal review decision just ran against a PR head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldRevisionDecision {
    VerdictApplied,
    BatchTerminal,
}

impl HeldRevisionDecision {
    fn log_label(self) -> &'static str {
        match self {
            Self::VerdictApplied => "verdict_applied",
            Self::BatchTerminal => "batch_terminal",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::VerdictApplied => "review verdict applied",
            Self::BatchTerminal => "review batch failed",
        }
    }
}

struct HeldRevision {
    revision_id: String,
    execution_id: Option<String>,
    awaited_head: Option<String>,
    pr_head_after: Option<String>,
}

/// Revision tasks of `cycle_root_id`'s chain, plus the root itself (which the
/// `kind = 'revision'` filter then excludes), as a bound-parameter list.
fn chain_task_ids(tx: &Transaction<'_>, cycle_root_id: &str) -> Result<Vec<String>> {
    // Candidate revision rows are sourced from the full review-cycle chain
    // under `cycle_root_id`, not just its direct children: residual
    // pre-flatten-migration rows can still nest a revision under another
    // revision, and a direct `parent_task_id = cycle_root_id` predicate would
    // exclude such a row before its contributed head could even be checked.
    // The helper intentionally traverses tombstoned intermediate revisions so
    // a live descendant is still found.
    let mut ids = super::chain_helpers::collect_chain_revision_ids_including_deleted(tx, cycle_root_id)?;
    ids.push(cycle_root_id.to_owned());
    Ok(ids)
}

fn in_list_placeholders(count: usize) -> String {
    (1..=count)
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn query_ids(tx: &Transaction<'_>, sql: &str, values: &[&dyn rusqlite::ToSql]) -> Result<Vec<String>> {
    let mut statement = tx.prepare(sql)?;
    Ok(statement
        .query_map(values, |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Every `active` revision of the chain held for exactly the push at
/// `target_sha`: its latest completed `revision_implementation` run recorded
/// `target_sha` as the head it contributed.
///
/// A revision already superseded by a later push has a different recorded head
/// and is left alone; a verdict for its own, later push releases it instead.
/// Admission can also record a later head on a superseded revision (see
/// `review_batches::record_awaited_review_head_in_tx`), and several revisions
/// can be held for the same head, so more than one id can come back.
pub(crate) fn held_revision_ids_for_head_in_tx(
    tx: &Transaction<'_>,
    cycle_root_id: &str,
    target_sha: &str,
) -> Result<Vec<String>> {
    let ids = chain_task_ids(tx, cycle_root_id)?;
    let sql = format!(
        "SELECT t.id FROM tasks t
         JOIN work_executions we ON we.id = (
             SELECT latest.id FROM work_executions latest
             WHERE latest.work_item_id = t.id
               AND latest.kind = 'revision_implementation'
               AND latest.status = 'completed'
             ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1
         )
         WHERE t.id IN ({placeholders}) AND t.kind = 'revision'
           AND t.status = 'active' AND t.deleted_at IS NULL
           AND we.revision_stop_contributed_head = ?{head}
         ORDER BY t.id",
        placeholders = in_list_placeholders(ids.len()),
        head = ids.len() + 1,
    );
    let mut values: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
    values.push(&target_sha);
    query_ids(tx, &sql, &values)
}

/// Every `active`, PR-bearing revision in `revision_ids` with no unfinished
/// non-reviewer run, together with its latest completed
/// `revision_implementation` run and the head it awaits.
///
/// A revision with an unfinished run (`kind != 'pr_review'`) is not held: that
/// run owns the revision and stamps its own head at its Stop boundary.
fn held_revisions_in_tx(conn: &Connection, revision_ids: &[String]) -> Result<Vec<HeldRevision>> {
    if revision_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut statement = conn.prepare(
        "SELECT t.id, we.id, we.revision_stop_contributed_head, we.pr_head_after
         FROM tasks t
         LEFT JOIN work_executions we ON we.id = (
             SELECT latest.id FROM work_executions latest
             WHERE latest.work_item_id = t.id
               AND latest.kind = 'revision_implementation'
               AND latest.status = 'completed'
             ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1
         )
         WHERE t.id IN (SELECT value FROM json_each(?1))
           AND t.kind = 'revision' AND t.status = 'active' AND t.deleted_at IS NULL
           AND t.pr_url IS NOT NULL AND t.pr_url != ''
           AND NOT EXISTS (
               SELECT 1 FROM work_executions pending
               WHERE pending.work_item_id = t.id AND pending.kind != 'pr_review'
                 AND pending.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
           )
         ORDER BY t.id",
    )?;
    let rows = statement
        .query_map(params![super::id_array(revision_ids)], |row| {
            Ok(HeldRevision {
                revision_id: row.get(0)?,
                execution_id: row.get(1)?,
                awaited_head: row.get(2)?,
                pr_head_after: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Log each revision of `cycle_root_id` that a terminal review decision for
/// `target_sha` left held `active`, raise an unplaceable-revision attention
/// item on each one whose latest finished run recorded no awaited head, and
/// resolve any open unplaceable item on chain revisions that are no longer
/// unplaceable.
///
/// A held revision is released by the decision for the head recorded on its
/// latest finished run (see `review_batches::record_awaited_review_head_in_tx`).
/// One that stays held after a decision for another head is waiting for its own
/// batch, which is ordinary. One that stays held with no recorded head cannot
/// be matched by any decision, so it is logged at warn and flagged with an
/// attention item until it leaves `active` or its awaited head is recorded
/// (see [`resolve_unplaceable_attention_in_tx`]).
pub(crate) fn report_revisions_left_held_in_tx(
    tx: &Transaction<'_>,
    cycle_root_id: &str,
    target_sha: &str,
    decision: HeldRevisionDecision,
) -> Result<()> {
    let revision_ids = super::chain_helpers::collect_chain_revision_ids_including_deleted(tx, cycle_root_id)?;
    if revision_ids.is_empty() {
        return Ok(());
    }
    let held = held_revisions_in_tx(tx, &revision_ids)?;
    let decision_label = decision.log_label();
    let decision_description = decision.description();
    let mut unplaceable = HashSet::new();
    for row in &held {
        tracing::info!(
            cycle_root_id,
            decided_head = target_sha,
            decision = decision_label,
            revision_id = row.revision_id,
            execution_id = row.execution_id.as_deref().unwrap_or("(no finished run)"),
            awaited_review_head = row.awaited_head.as_deref().unwrap_or("(none recorded)"),
            pr_head_after = row.pr_head_after.as_deref().unwrap_or("(none recorded)"),
            "review decision left a revision of this pull request held: the head it awaits is not \
             the head that was decided",
        );
        let missing_head = row.awaited_head.as_deref().is_none_or(str::is_empty);
        if row.execution_id.is_some() && missing_head {
            unplaceable.insert(row.revision_id.as_str());
            tracing::warn!(
                revision_id = row.revision_id,
                cycle_root_id,
                target_sha,
                decision = decision_description,
                "review decision could not release a held revision: its latest completed run recorded no \
                 contributed head, so no review can match it; raising an attention item",
            );
            super::workitems::upsert_refreshing_work_item_attention_in_tx(
                tx,
                &row.revision_id,
                PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND,
                "Revision is still active after its review settled",
                &format!(
                    "A review of this PR settled at `{target_sha}` ({decision_description}), but this revision is \
                     still held `active` waiting for a review decision. Its latest completed run never recorded the \
                     PR head it pushed, so a review decision cannot tell that this revision is the push it covers \
                     and cannot release it. Inspect the revision's last run and the PR's review history, then move \
                     the revision on once its push is known to be reviewed."
                ),
            )?;
        }
    }
    for revision_id in &revision_ids {
        if !unplaceable.contains(revision_id.as_str()) {
            resolve_unplaceable_attention_in_tx(tx, revision_id)?;
        }
    }
    Ok(())
}

/// Resolve the unplaceable-revision item on `revision_id`, because the
/// revision has left `active` (released, moved manually, merged/closed,
/// archived, or deleted) or can now be found by the review it awaits.
pub(crate) fn resolve_unplaceable_attention_in_tx(conn: &Connection, revision_id: &str) -> Result<()> {
    super::resolve_attention_kind_in_tx(conn, revision_id, PR_REVIEW_HELD_REVISION_UNPLACEABLE_ATTENTION_KIND)?;
    Ok(())
}
