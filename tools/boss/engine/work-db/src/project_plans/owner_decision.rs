//! What the owner's decision on a plan card does to a design whose run is over.
//!
//! The design worker is told to wait for that decision, and may give up and
//! declare itself blocked before it arrives. The decision answers that stop too,
//! so it is settled, and the revising run queued, in the answer transaction:
//! committing the item as `todo` with the stop still unanswered would let the
//! declared-incomplete recovery pass raise a card for it.

use super::*;
use crate::pr_flow::question_restart::{RestartAfterAnswer, restart_after_answer_from};
use crate::prerequisite_question::RestartOptions;
use boss_protocol::OperatorQuestionView;

/// `metadata` mirror of the `design_plan_answer_restart` kill switch.
const METADATA_KEY: &str = "design_plan_answer_restart";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [METADATA_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(raw.as_deref() != Some("false"))
}

/// Whether the plan `work_item_id` submitted has been returned and not yet
/// replaced. Such a design bound its PR before submitting, but its delivery is
/// still owed, so the bound PR must not stop a continuation from being queued.
pub(crate) fn returned_plan_owes_a_run(conn: &Connection, work_item_id: &str) -> Result<bool> {
    if !enabled(conn)? {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM project_plan_proposals p
             JOIN work_executions e ON e.id = p.submitted_execution_id
             WHERE e.work_item_id = ?1 AND p.review_status = 'changes_requested'
         )",
        [work_item_id],
        |row| row.get(0),
    )?)
}

/// Whether any non-terminal revision under `parent_id` is currently a live
/// writer per [`crate::live_chain_writer_sql`]. Finished revisions resting in
/// `in_review` without an active implementation run do not hold the PR.
pub(crate) fn has_live_revision_writer(conn: &Connection, parent_id: &str) -> Result<bool> {
    for revision_id in crate::parking::open_revision_ids(conn, parent_id)? {
        if crate::is_live_chain_writer(conn, &revision_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `work_item_id` still owes a primary run despite having a bound PR:
/// either its submitted plan is returned (`changes_requested`) or its latest
/// declared-incomplete decision was `Restart` with no subsequent completed
/// `project_design` run, and no live revision writer is already updating that
/// PR (keeping one writer per PR).
pub(crate) fn bound_pr_owes_a_run(conn: &Connection, work_item_id: &str) -> Result<bool> {
    if !enabled(conn)? {
        return Ok(false);
    }
    if !returned_plan_owes_a_run(conn, work_item_id)?
        && !crate::declared_incomplete::restart_decision_owes_a_run(conn, work_item_id)?
    {
        return Ok(false);
    }
    Ok(!has_live_revision_writer(conn, work_item_id)?)
}

impl WorkDb {
    /// Whether a run of `work_item_id` revises a returned plan, on the pull
    /// request the design already opened.
    pub fn project_plan_returned_for_revision(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        returned_plan_owes_a_run(&conn, work_item_id)
    }
}

/// The owner's answer to a plan card, as it reaches the item holding the card.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct PlanCardAnswer<'a> {
    pub question: &'a OperatorQuestionView,
    pub yes: bool,
    pub choice: Option<&'a str>,
    /// ISO-8601 time of the answer, for the brief.
    pub timestamp: &'a str,
    pub options: RestartOptions<'a>,
    pub attribution: crate::task_status_audit::WriteAttribution<'a>,
}

/// Apply a plan decision to `target` when no run is waiting to receive it.
/// `brief` is what a returned plan adds to the description; it is empty on Yes.
pub(super) fn apply_without_live_run_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    target: &str,
    brief: &str,
    answer: PlanCardAnswer<'_>,
) -> Result<RestartAfterAnswer> {
    let PlanCardAnswer {
        question,
        yes,
        options,
        attribution,
        ..
    } = answer;
    let stopped = crate::declared_incomplete::settle_stop_with_question_in_tx(tx, target, &question.id)?;
    let task = query_task(tx, target).require("task", target)?;
    let held_by_card =
        task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("awaiting_operator_answer");
    let restarts = !yes
        && held_by_card
        && task.deleted_at.is_none()
        && crate::merge_evidence::read_current(tx, target)?.is_none()
        && !revised_by_linked_revision(tx, &question.id, target)?;
    if !restarts {
        append_to_description(tx, target, brief, options.now)?;
        // Approved, merged, or being revised by a revision: nothing to queue.
        restore_plan_approval_from_pr_state_in_tx(tx, pending, target, yes, attribution.actor, options.now)?;
        return Ok(RestartAfterAnswer::none());
    }
    // Fail visibly rather than leaving the design `todo` with nothing queued
    // when an unlinked live revision already owns writes to its PR.
    if enabled(tx)? && has_live_revision_writer(tx, target)? {
        anyhow::bail!("Cannot restart design {target} from its plan card while a live revision is updating its PR.");
    }
    // The revising run continues in the stopped run's workspace.
    let mut question = question.clone();
    question.execution_id = stopped.unwrap_or_default();
    restart_after_answer_from(pending, tx, &task, &question, brief, options, attribution)
}

pub(super) fn append_to_description(tx: &Connection, work_item_id: &str, brief: &str, now: &str) -> Result<()> {
    if brief.is_empty() {
        return Ok(());
    }
    tx.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
        params![work_item_id, brief, now],
    )?;
    Ok(())
}

/// Whether this same answer also goes to a revision of `target`'s pull request
/// (a card linked to this one), which then does the revising. Queuing `target`
/// as well would put a second worker on that PR.
fn revised_by_linked_revision(conn: &Connection, question_id: &str, target: &str) -> Result<bool> {
    let linked: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT work_item_id FROM operator_question_links
             WHERE canonical_question_id = ?1 AND status = 'open' AND work_item_id <> ?2",
        )?;
        collect_rows(stmt.query_map([question_id, target], |row| row.get(0))?)?
    };
    let root = crate::chain_helpers::chain_root(conn, target)?;
    for id in linked {
        let open_revision = query_task(conn, &id)?.is_some_and(|task| {
            task.kind == TaskKind::Revision && task.deleted_at.is_none() && !task.status.is_terminal()
        });
        if open_revision
            && crate::chain_helpers::chain_root(conn, &id)? == root
            && crate::parking::upkeep_eligible(conn, &id)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
