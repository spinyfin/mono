//! When a correction opens, merges, waits for review, or ends.

use anyhow::Result;
use boss_engine_storage_values::attention_kinds::PROJECT_PLAN_CORRECTION_BLOCKED;
use boss_protocol::{PlanEntryContinuation, TaskStatus};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{
    apply, clear_gate_target_in_tx, clear_holds_for_design_with_events, correction_enabled, decisions, diff_plan,
    hold_reason, load_applied_plan, open_correction_design_ids, persist_applied_snapshot, place_holds, pr_label,
    submitting_work_item_id,
};
use crate::chain_helpers::chain_root;
use crate::event_publish::PendingEvents;
use crate::project_plans::{
    load_project_plan_in_tx, merge_signoff, project_plan_requires_editorial_approval_in_tx, query_task,
};
use crate::workitems::upsert_refreshing_work_item_attention_in_tx;

struct OpenRow {
    work_item_id: String,
    pr_url: Option<String>,
    summary: Option<String>,
    merged_pr_url: Option<String>,
}

fn open_row(conn: &Connection, design_task_id: &str) -> Result<Option<OpenRow>> {
    conn.query_row(
        "SELECT correction_work_item_id, correction_pr_url, correction_summary, correction_merged_pr_url
         FROM project_plan_proposals
         WHERE design_task_id = ?1 AND correction_work_item_id IS NOT NULL",
        [design_task_id],
        |row| {
            Ok(OpenRow {
                work_item_id: row.get(0)?,
                pr_url: row.get(1)?,
                summary: row.get(2)?,
                merged_pr_url: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// The work item whose status, PR and head drive review and signoff of the
/// stored plan: the correcting item while a correction is open, else the design.
pub(crate) fn plan_source_item_in_tx(conn: &Connection, design_task_id: &str) -> Result<String> {
    match open_row(conn, design_task_id)? {
        Some(row) if row.summary.is_some() => chain_root(conn, &row.work_item_id),
        _ => Ok(design_task_id.to_owned()),
    }
}

/// Open a correction before its plan exists, holding every unstarted task the
/// applied plan produced.
pub(crate) fn open_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    work_item_id: &str,
    pr_url: Option<&str>,
) -> Result<()> {
    if !correction_enabled(tx)? {
        return Ok(());
    }
    super::backfill::ensure_applied_plans(tx)?;
    if load_applied_plan(tx, design_task_id)?.is_none() {
        return Ok(());
    }
    if open_row(tx, design_task_id)?.is_some() {
        return Ok(());
    }
    let root = chain_root(tx, work_item_id)?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET correction_work_item_id = ?2, correction_pr_url = ?3
         WHERE design_task_id = ?1",
        params![design_task_id, root, pr_url],
    )?;
    place_holds(tx, design_task_id, &root, pr_url, None, pending)
}

/// End an unsubmitted correction for `work_item_id`'s chain: the PR did not
/// change the breakdown, so held tasks may continue.
pub(crate) fn restore_unsubmitted_corrections_for_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
) -> Result<()> {
    clear_gate_target_in_tx(tx, work_item_id)?;
    let root = chain_root(tx, work_item_id)?;
    let designs: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT design_task_id FROM project_plan_proposals
             WHERE correction_work_item_id = ?1 AND correction_summary IS NULL",
        )?;
        let rows = stmt.query_map([&root], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for design_task_id in designs {
        restore(tx, pending, &design_task_id)?;
    }
    Ok(())
}

/// End a correction without applying it: release holds and put the applied
/// plan back as the stored one.
fn restore(tx: &Transaction<'_>, pending: &mut PendingEvents, design_task_id: &str) -> Result<()> {
    clear_holds_for_design_with_events(tx, design_task_id, pending)?;
    tx.execute(
        "UPDATE gatekeeper_events
         SET state = 'resolved', disposition = 'superseded_by_newer_event',
             decision_summary = 'plan correction ended', resolved_at = ?2
         WHERE work_item_id = ?1 AND trigger_kind = 'project_plan_review'
           AND state IN ('queued', 'evaluating')",
        params![design_task_id, crate::now_string()],
    )?;
    // A submitted correction replaced the reviewed plan; the applied one had
    // already cleared review.
    tx.execute(
        "UPDATE project_plan_proposals
         SET plan_json = CASE WHEN correction_summary IS NULL THEN plan_json ELSE applied_plan_json END,
             review_status = CASE WHEN correction_summary IS NULL THEN review_status ELSE 'approved' END,
             pr_url = CASE WHEN correction_summary IS NULL THEN pr_url ELSE applied_pr_url END,
             pr_head_sha = CASE WHEN correction_summary IS NULL THEN pr_head_sha ELSE applied_pr_sha END,
             escalation_question_id = NULL,
             correction_work_item_id = NULL,
             correction_pr_url = NULL,
             correction_summary = NULL,
             correction_merged_pr_url = NULL,
             correction_merged_pr_sha = NULL,
             continues_json = '[]'
         WHERE design_task_id = ?1",
        [design_task_id],
    )?;
    Ok(())
}

/// The correcting PR closed without merging.
pub(crate) fn restore_closed_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    pr_url: &str,
) -> Result<()> {
    clear_gate_target_in_tx(tx, work_item_id)?;
    for design_task_id in open_correction_design_ids(tx, work_item_id, pr_url)? {
        restore(tx, pending, &design_task_id)?;
    }
    Ok(())
}

/// Settle one open correction against the current state of its work item.
fn reconcile_one(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<()> {
    let Some(row) = open_row(tx, design_task_id)? else {
        return Ok(());
    };
    if row.merged_pr_url.is_some() {
        return apply_deferred_correction_in_tx(tx, pending, design_task_id, background_coordinator_enabled, now)
            .map(|_| ());
    }
    let root = chain_root(tx, &row.work_item_id)?;
    let Some(item) = query_task(tx, &root)? else {
        return restore(tx, pending, design_task_id);
    };
    let pr = row.pr_url.as_deref().or(item.pr_url.as_deref());
    let merged = match (crate::merge_evidence::read_current(tx, &root)?, pr) {
        (Some(evidence), Some(pr)) => crate::merge_evidence::same_binding(&evidence.canonical_pr_url, pr),
        _ => false,
    };
    if merged && row.summary.is_some() {
        let pr = pr.unwrap_or_default().to_owned();
        tx.execute(
            "UPDATE project_plan_proposals
             SET correction_merged_pr_url = ?2, correction_merged_pr_sha = ?3
             WHERE design_task_id = ?1",
            params![design_task_id, pr, Option::<&str>::None],
        )?;
        apply_deferred_correction_in_tx(tx, pending, design_task_id, background_coordinator_enabled, now)?;
        return Ok(());
    }
    let ended = item.deleted_at.is_some() || matches!(item.status, TaskStatus::Done | TaskStatus::Archived);
    if ended {
        restore(tx, pending, design_task_id)?;
    }
    Ok(())
}

/// Settle every open correction. Run periodically, so corrections whose work
/// item was archived or deleted, or that ended while the switch was off, do not
/// leave tasks held.
pub(crate) fn reconcile_open_corrections_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<()> {
    if !correction_enabled(tx)? {
        return Ok(());
    }
    let designs: Vec<String> = {
        let mut stmt =
            tx.prepare("SELECT design_task_id FROM project_plan_proposals WHERE correction_work_item_id IS NOT NULL UNION SELECT design_task_id FROM project_plan_holds")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for design_task_id in designs {
        isolate_correction(tx, pending, &design_task_id, |events| {
            reconcile_one(tx, events, &design_task_id, background_coordinator_enabled, now)?;
            apply::settle_keep_gating_holds_in_tx(tx, events, now, Some(&design_task_id), None, None)
        })?;
    }
    for design_task_id in decisions::pending_designs(tx)? {
        isolate_correction(tx, pending, &design_task_id, |events| {
            apply::settle_keep_gating_holds_in_tx(tx, events, now, Some(&design_task_id), None, None)?;
            decisions::raise_next(tx, events, &design_task_id, now)
        })?;
    }
    Ok(())
}

/// Refusal text when another PR's correction is already open for this design.
pub(crate) fn refuse_second_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    execution_id: &str,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<Option<String>> {
    if !correction_enabled(tx)? {
        return Ok(None);
    }
    reconcile_one(tx, pending, design_task_id, background_coordinator_enabled, now)?;
    let Some(row) = open_row(tx, design_task_id)? else {
        return Ok(None);
    };
    let mine = chain_root(tx, &submitting_work_item_id(tx, execution_id)?)?;
    if chain_root(tx, &row.work_item_id)? == mine {
        return Ok(None);
    }
    if row.summary.is_none() {
        // Opened but never submitted: the first plan submitted owns it.
        tx.execute(
            "UPDATE project_plan_proposals SET correction_work_item_id = NULL, correction_pr_url = NULL
             WHERE design_task_id = ?1",
            [design_task_id],
        )?;
        return Ok(None);
    }
    Ok(Some(format!(
        "another correction of this plan is already open on {}; only one can be open at a time. \
         Submit this plan after that PR has merged or closed, starting from the plan it leaves behind.",
        pr_label(row.pr_url.as_deref())
    )))
}

fn raise_blocked(tx: &Transaction<'_>, design_task_id: &str, body: &str) -> Result<()> {
    upsert_refreshing_work_item_attention_in_tx(
        tx,
        design_task_id,
        PROJECT_PLAN_CORRECTION_BLOCKED,
        "Plan correction not applied",
        body,
    )
}

/// Keep both task writes and their staged events local to one correction.
/// An apply failure must not undo a PR merge or another design's progress.
fn isolate_correction<T>(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    operation: impl FnOnce(&mut PendingEvents) -> Result<T>,
) -> Result<Option<T>> {
    tx.execute_batch("SAVEPOINT plan_correction_apply")?;
    let mut events = PendingEvents::new();
    match operation(&mut events) {
        Ok(value) => {
            tx.execute_batch("RELEASE plan_correction_apply")?;
            pending.append(events);
            Ok(Some(value))
        }
        Err(error) => {
            tx.execute_batch("ROLLBACK TO plan_correction_apply; RELEASE plan_correction_apply")?;
            raise_blocked(
                tx,
                design_task_id,
                &format!(
                    "The plan correction could not be applied: {error:#}. No partial task changes were kept. \
                 The correction remains pending and will be retried after the cause is resolved."
                ),
            )?;
            Ok(None)
        }
    }
}

/// Apply the open correction bound to a merged PR. A plan that has not cleared
/// the same review as a first plan is kept pending and the owner is told.
pub(crate) fn apply_merged_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    pr_url: &str,
    merged_head_sha: Option<&str>,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<bool> {
    if !correction_enabled(tx)? {
        return Ok(false);
    }
    clear_gate_target_in_tx(tx, work_item_id)?;
    let design_task_ids = open_correction_design_ids(tx, work_item_id, pr_url)?;
    if design_task_ids.is_empty() {
        return Ok(false);
    }
    let mut applied_any = false;
    for design_task_id in design_task_ids {
        let Some(row) = open_row(tx, &design_task_id)? else {
            continue;
        };
        if row.summary.is_none() {
            restore(tx, pending, &design_task_id)?;
            continue;
        }
        tx.execute(
            "UPDATE project_plan_proposals
             SET correction_merged_pr_url = ?2, correction_merged_pr_sha = ?3
             WHERE design_task_id = ?1",
            params![design_task_id, pr_url, merged_head_sha],
        )?;
        if apply_deferred_correction_in_tx(tx, pending, &design_task_id, background_coordinator_enabled, now)? {
            applied_any = true;
        }
    }
    Ok(applied_any)
}

/// Apply a correction whose PR has merged, once its review allows it.
pub(crate) fn apply_deferred_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<bool> {
    if !correction_enabled(tx)? {
        return Ok(false);
    }
    Ok(isolate_correction(tx, pending, design_task_id, |events| {
        apply_deferred_correction(tx, events, design_task_id, background_coordinator_enabled, now)
    })?
    .unwrap_or(false))
}

fn apply_deferred_correction(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
    background_coordinator_enabled: bool,
    now: &str,
) -> Result<bool> {
    let merged: Option<(String, Option<String>, String)> = tx
        .query_row(
            "SELECT correction_merged_pr_url, correction_merged_pr_sha, continues_json
             FROM project_plan_proposals
             WHERE design_task_id = ?1 AND correction_merged_pr_url IS NOT NULL",
            [design_task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((pr_url, pr_sha, continues_json)) = merged else {
        return Ok(false);
    };
    // Merging is the owner's signoff, exactly as for a first plan.
    merge_signoff::finalize_merge_approved_design_plan_in_tx(
        tx,
        design_task_id,
        &pr_url,
        pr_sha.as_deref(),
        background_coordinator_enabled,
        now,
    )?;
    let Some(stored) = load_project_plan_in_tx(tx, design_task_id)? else {
        return Ok(false);
    };
    if project_plan_requires_editorial_approval_in_tx(tx, &stored, background_coordinator_enabled)? {
        raise_blocked(
            tx,
            design_task_id,
            &format!(
                "{} merged, but its updated implementation plan has not been approved, so no task was changed. \
                 The tasks it affects stay held until the plan review is approved or rejected.",
                pr_label(Some(&pr_url))
            ),
        )?;
        return Ok(false);
    }
    let (Some(applied), Some(design)) = (load_applied_plan(tx, design_task_id)?, query_task(tx, design_task_id)?)
    else {
        return Ok(false);
    };
    let continues: Vec<PlanEntryContinuation> = serde_json::from_str(&continues_json)?;
    if let Err(reason) = diff_plan(&applied.plan, &stored.plan, &continues) {
        restore(tx, pending, design_task_id)?;
        raise_blocked(
            tx,
            design_task_id,
            &format!(
                "{} merged, but its updated plan could not be matched to the current one ({reason}). \
                 No task was changed; apply the change by hand.",
                pr_label(Some(&pr_url))
            ),
        )?;
        return Ok(false);
    }
    let correction = apply::Correction {
        design: &design,
        applied: &applied.plan,
        new: &stored.plan,
        continues: &continues,
        pr_url: &pr_url,
        pr_sha: pr_sha.as_deref(),
        now,
    };
    let unidentified = apply_to_tasks(tx, pending, &correction)?;
    crate::resolve_attention_kind_in_tx(tx, design_task_id, PROJECT_PLAN_CORRECTION_BLOCKED)?;
    if !unidentified.is_empty() {
        raise_blocked(
            tx,
            design_task_id,
            &format!(
                "{} merged and its plan was applied, but the task for these earlier entries could not be \
                 identified, so the correction left it alone: {}. Update or archive those tasks by hand.",
                pr_label(Some(&pr_url)),
                unidentified.join(", ")
            ),
        )?;
    }
    Ok(true)
}

fn apply_to_tasks(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    correction: &apply::Correction<'_>,
) -> Result<Vec<String>> {
    let outcome = apply::apply_plan_to_tasks(tx, pending, correction)?;
    let apply::Correction {
        design,
        new,
        pr_url,
        pr_sha,
        now,
        ..
    } = *correction;
    persist_applied_snapshot(tx, pending, &design.id, new, Some(pr_url), pr_sha, now)?;
    for task_id in &outcome.keep_gating {
        tx.execute(
            "INSERT OR REPLACE INTO project_plan_holds
                 (task_id, design_task_id, correction_work_item_id, pr_url, reason)
             VALUES (?1, ?2, ?2, ?3, ?4)",
            params![
                task_id,
                design.id,
                pr_url,
                format!(
                    "{}: dropped from the plan, but other work still waits on it",
                    hold_reason(Some(pr_url))
                )
            ],
        )?;
        crate::project_plans::stage_task_board_change(pending, tx, task_id)?;
    }
    decisions::queue(tx, &design.id, pr_url, outcome.proposals)?;
    decisions::raise_next(tx, pending, &design.id, now)?;
    Ok(outcome.unidentified)
}

/// The owner rejected a plan whose PR had already merged: drop the correction.
pub(crate) fn reject_merged_correction_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    design_task_id: &str,
) -> Result<()> {
    if open_row(tx, design_task_id)?.is_some_and(|row| row.merged_pr_url.is_some()) {
        restore(tx, pending, design_task_id)?;
        crate::resolve_attention_kind_in_tx(tx, design_task_id, PROJECT_PLAN_CORRECTION_BLOCKED)?;
    }
    Ok(())
}

/// Every design whose stored plan a card carries: a correcting work item with
/// submitted corrections stands in for each of those designs. When none exist,
/// the chain root itself is the identity (a design's own first plan).
pub(crate) fn plan_identities_in_tx(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let root = chain_root(conn, work_item_id)?;
    let mut stmt = conn.prepare(
        "SELECT design_task_id FROM project_plan_proposals
         WHERE correction_work_item_id = ?1 AND correction_summary IS NOT NULL
         ORDER BY design_task_id",
    )?;
    let ids = stmt
        .query_map([&root], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if ids.is_empty() { Ok(vec![root]) } else { Ok(ids) }
}
