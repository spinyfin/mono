//! Dated parks: "park until a date and time".
//!
//! A dated park is an ordinary park ([`crate::parking`]) plus
//! `tasks.parked_until`, the wake time in epoch seconds (UTC). That column is
//! the only record that a wake is due, so a wake survives restarts and sleep,
//! and the transaction that wakes a row clears it, so it cannot fire twice.
//! It has nothing to do with `work_executions.dispatch_not_before`, the
//! engine's retry backoff. Only tasks and chores take a date.
//!
//! A dated park releases the item's running worker. A wake (or an early start)
//! is a resume: unlike a plain un-park it settles what the previous attempt
//! left behind (holds, unanswered questions, the ended execution) so the
//! ordinary reconcile starts a new run, subject to every admission rule.

use super::*;
use crate::executions_runs::CancelExecutionOpts;
use crate::parking::{open_revision_ids, set_task_parked};
use crate::parking_reconcile::UnparkReport;
use boss_engine_storage_values::work_item_history::HistoryAuditRow;
use boss_engine_utils::iso8601::{format_epoch_iso8601, parse_iso8601_lenient};
use boss_protocol::{LAST_STATUS_ACTOR_ENGINE, PARKED_VIA_DIRECT, ParkWake, parked_via_project};

pub(crate) const MIGRATION_ID: &str = "20261223_1800_park_until_wake";

/// `park_schedule_events.event` values, rendered by the work item history.
const EVENT_SCHEDULED: &str = "scheduled";
const EVENT_CHANGED: &str = "changed";
const EVENT_REMOVED: &str = "removed";
const EVENT_WOKEN: &str = "woken";
const EVENT_STARTED_EARLY: &str = "started_early";
const EVENT_HELD_BY_PROJECT: &str = "held_by_project";

/// The `property` under which wake events join the work item history.
const HISTORY_PROPERTY: &str = "park_schedule";

/// Rows whose wake is still pending.
const PENDING_WAKE: &str =
    "parked_until IS NOT NULL AND parked_at IS NOT NULL AND deleted_at IS NULL AND status NOT IN ('done', 'archived')";

// The two triggers keep the column honest on every write path: finishing,
// archiving or deleting an item cancels its wake, and so does any un-park.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS park_wake_superseded_executions (
    execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS park_schedule_events (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    work_item_id TEXT NOT NULL,
    event        TEXT NOT NULL,
    wake_at      INTEGER,
    reason       TEXT,
    actor        TEXT NOT NULL,
    changed_at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS park_schedule_events_by_item ON park_schedule_events(work_item_id, id);
CREATE INDEX IF NOT EXISTS tasks_parked_until ON tasks(parked_until) WHERE parked_until IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS tasks_park_wake_cancelled
AFTER UPDATE OF status, deleted_at ON tasks
WHEN NEW.parked_until IS NOT NULL AND (NEW.status IN ('done', 'archived') OR NEW.deleted_at IS NOT NULL)
BEGIN
    INSERT INTO park_schedule_events (work_item_id, event, wake_at, actor, changed_at)
    VALUES (NEW.id, 'cancelled', CAST(NEW.parked_until AS INTEGER), NEW.last_status_actor, strftime('%s', 'now'));
    UPDATE tasks SET parked_until = NULL WHERE id = NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS tasks_park_wake_unparked
AFTER UPDATE OF parked_at ON tasks
WHEN NEW.parked_at IS NULL AND NEW.parked_until IS NOT NULL
BEGIN
    UPDATE tasks SET parked_until = NULL WHERE id = NEW.id;
END;
";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "tasks", "parked_until")? {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN parked_until TEXT")?;
    }
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

/// The wake events of `ids` as history audit rows, oldest first.
pub(crate) fn history_rows(conn: &Connection, ids: &[String]) -> Result<Vec<HistoryAuditRow>> {
    let rows = conn
        .prepare(
            "SELECT id, work_item_id, event, wake_at, reason, actor, changed_at FROM park_schedule_events
             WHERE work_item_id IN (SELECT value FROM json_each(?1))
             ORDER BY id",
        )?
        .query_map([serde_json::to_string(ids)?], |row| {
            let payload = serde_json::json!({
                "event": row.get::<_, String>(2)?,
                "wake_at": row.get::<_, Option<i64>>(3)?,
                "reason": row.get::<_, Option<String>>(4)?,
            });
            Ok(HistoryAuditRow::builder()
                .id(row.get::<_, i64>(0)?)
                .work_item_id(row.get::<_, String>(1)?)
                .property(HISTORY_PROPERTY)
                .new_value(payload.to_string())
                .actor(row.get::<_, String>(5)?)
                .changed_at(row.get::<_, String>(6)?)
                .basis(HISTORY_PROPERTY)
                .build())
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// What a park or un-park request did.
#[derive(Debug)]
pub struct ParkOutcome {
    pub item: WorkItem,
    /// Rows the request released, for the un-park reconciliation sequence.
    pub report: UnparkReport,
    /// Executions a dated park cancelled; the caller releases their workers.
    pub released_executions: Vec<String>,
}

/// One item the scheduler woke.
#[derive(Debug)]
pub struct WokenPark {
    pub work_item_id: String,
    pub report: UnparkReport,
}

/// The task branch of a park request, inside the caller's transaction.
/// Returns the released rows and the executions whose workers must stop.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_to_task(
    tx: &Connection,
    pending: &mut PendingEvents,
    id: &str,
    parked: bool,
    reason: Option<&str>,
    wake: Option<&ParkWake>,
    actor: &str,
    now: &str,
) -> Result<(UnparkReport, Vec<String>)> {
    match (parked, wake) {
        (false, Some(_)) => bail!("a wake time only applies to a park"),
        (false, None) => {
            let task = query_task(tx, id).require("task", id)?;
            let report = if was_dated(tx, &task)? {
                resume(tx, pending, &task, actor, Resume::Early, now)?
            } else {
                set_task_parked(tx, pending, id, false, reason, actor, now)?
            };
            Ok((report, Vec::new()))
        }
        (true, None) => Ok((set_task_parked(tx, pending, id, true, reason, actor, now)?, Vec::new())),
        (true, Some(ParkWake::At(at))) => schedule(tx, pending, id, reason, at, actor, now),
        (true, Some(ParkWake::Clear)) => {
            let task = query_task(tx, id).require("task", id)?;
            anyhow::ensure!(
                task.parked_at.is_some(),
                "{id} is not parked, so it has no wake time to remove"
            );
            if let Some(wake_at) = wake_at(&task) {
                set_wake(tx, id, None, now)?;
                record(tx, &task, EVENT_REMOVED, Some(wake_at), actor, now)?;
                stage_task_board_change(pending, tx, id)?;
            }
            Ok((UnparkReport::default(), Vec::new()))
        }
    }
}

fn wake_at(task: &Task) -> Option<i64> {
    task.parked_until.as_deref().and_then(|at| at.parse().ok())
}

/// Whether the current park ever had a wake time. Such a park stopped the
/// item's worker, so ending it has to be a resume even after the date was
/// removed.
fn was_dated(tx: &Connection, task: &Task) -> Result<bool> {
    let Some(parked_at) = task.parked_at.as_deref() else {
        return Ok(false);
    };
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM park_schedule_events
          WHERE work_item_id = ?1 AND event = ?2 AND CAST(changed_at AS INTEGER) >= CAST(?3 AS INTEGER))",
        params![task.id, EVENT_SCHEDULED, parked_at],
        |row| row.get(0),
    )?)
}

fn schedule(
    tx: &Connection,
    pending: &mut PendingEvents,
    id: &str,
    reason: Option<&str>,
    at: &str,
    actor: &str,
    now: &str,
) -> Result<(UnparkReport, Vec<String>)> {
    let wake = parse_iso8601_lenient(at).with_context(|| format!("`{at}` is not an RFC 3339 date and time"))?;
    anyhow::ensure!(
        wake > now.parse::<i64>().context("engine clock")?,
        "cannot park {id} until {}: that time has passed",
        format_epoch_iso8601(wake)
    );
    let previous = wake_at(&query_task(tx, id).require("task", id)?);
    // Refuses deleted, finished and revision rows before anything is written.
    let report = set_task_parked(tx, pending, id, true, reason, actor, now)?;
    if previous != Some(wake) {
        set_wake(tx, id, Some(wake), now)?;
        let task = query_task(tx, id).require("task", id)?;
        let event = if previous.is_some() {
            EVENT_CHANGED
        } else {
            EVENT_SCHEDULED
        };
        record(tx, &task, event, Some(wake), actor, now)?;
        stage_task_board_change(pending, tx, id)?;
    }
    let released = release_workers(tx, pending, id)?;
    Ok((report, released))
}

fn set_wake(tx: &Connection, id: &str, wake: Option<i64>, now: &str) -> Result<()> {
    tx.execute(
        "UPDATE tasks SET parked_until = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, wake.map(|at| at.to_string()), now],
    )?;
    Ok(())
}

fn record(tx: &Connection, task: &Task, event: &str, wake: Option<i64>, actor: &str, now: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO park_schedule_events (work_item_id, event, wake_at, reason, actor, changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![task.id, event, wake, task.parked_reason, actor, now],
    )?;
    Ok(())
}

/// Cancel the claimed and running executions of the item and its revisions.
/// Read-only runs (a review in flight, a doc-comment answer) are left to
/// finish: they do not hold a worker slot, and cancelling one loses its
/// verdict.
fn release_workers(tx: &Connection, pending: &mut PendingEvents, id: &str) -> Result<Vec<String>> {
    let mut items = vec![id.to_owned()];
    items.extend(open_revision_ids(tx, id)?);
    let mut released = Vec::new();
    for item in &items {
        let executions: Vec<String> = tx
            .prepare(
                "SELECT id FROM work_executions
                 WHERE work_item_id = ?1 AND status IN ('claimed', 'running', 'waiting_human')
                   AND kind NOT IN ('pr_review', 'pr_review_guide', 'automation_triage', 'answer_agent')
                 ORDER BY created_at, id",
            )?
            .query_map([item], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for execution_id in executions {
            crate::executions_runs::cancel_execution_in_tx(
                tx,
                pending,
                &execution_id,
                CancelExecutionOpts {
                    reason: Some("the owner parked the item until a date".to_owned()),
                    ..CancelExecutionOpts::default()
                },
            )?;
            released.push(execution_id);
        }
    }
    Ok(released)
}

/// Whether the end of a dated park settled this (terminal) execution: it no
/// longer holds the item as deliberately parked, and the reconcile mints over
/// it.
pub(crate) fn is_superseded(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM park_wake_superseded_executions WHERE execution_id = ?1)",
        [execution_id],
        |row| row.get(0),
    )?)
}

/// [`is_superseded`] as SQL over execution row `{we}`, for items that are open
/// and not parked again. `{we}` is a compile-time alias.
pub(crate) fn superseded_sql(we: &str) -> String {
    format!(
        "{we}.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
         AND EXISTS (SELECT 1 FROM park_wake_superseded_executions pws WHERE pws.execution_id = {we}.id)
         AND EXISTS (SELECT 1 FROM tasks wake_t WHERE wake_t.id = {we}.work_item_id
                     AND wake_t.deleted_at IS NULL AND wake_t.parked_at IS NULL
                     AND wake_t.status NOT IN ('done', 'archived'))"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resume {
    /// The wake time arrived.
    Wake,
    /// The owner started the item before (or without) a wake time.
    Early,
}

fn resume(
    tx: &Connection,
    pending: &mut PendingEvents,
    task: &Task,
    actor: &str,
    how: Resume,
    now: &str,
) -> Result<UnparkReport> {
    // A wake under a parked project cannot start anything. The item's own date
    // is spent, so hand the hold over to the project's park, which its un-park
    // releases.
    let holding_project = match (how, task.project_id.as_deref()) {
        (Resume::Wake, Some(project_id)) => tx
            .query_row(
                "SELECT id FROM projects
                 WHERE id = ?1 AND parked_at IS NOT NULL AND status NOT IN ('done', 'archived')",
                [project_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?,
        _ => None,
    };
    let note = resume_note(tx, task, actor, how, holding_project.is_some(), now)?;
    let mut rows = vec![task.id.clone()];
    rows.extend(open_revision_ids(tx, &task.id)?);
    for row in &rows {
        settle_previous_attempt(tx, row, actor, &note, now)?;
    }
    let event = match how {
        _ if holding_project.is_some() => EVENT_HELD_BY_PROJECT,
        Resume::Wake => EVENT_WOKEN,
        Resume::Early => EVENT_STARTED_EARLY,
    };
    record(tx, task, event, wake_at(task), actor, now)?;
    // Staged rows are read now but published after the commit, so the board
    // refetches the finished state.
    for row in &rows {
        stage_task_board_change(pending, tx, row)?;
    }
    let Some(project_id) = holding_project else {
        return set_task_parked(tx, pending, &task.id, false, None, actor, now);
    };
    crate::task_status_audit::execute(
        tx,
        crate::parking::BASIS_PARKED,
        actor,
        "UPDATE tasks SET parked_via = ?2, parked_until = NULL, updated_at = ?3
         WHERE id = ?1 OR (parent_task_id = ?1 AND kind = 'revision' AND parked_via = ?4)",
        params![task.id, parked_via_project(&project_id), now, PARKED_VIA_DIRECT],
    )?;
    Ok(UnparkReport::default())
}

/// The section appended to the brief, so the next run knows the wait is over.
fn resume_note(tx: &Connection, task: &Task, actor: &str, how: Resume, held: bool, now: &str) -> Result<String> {
    let instant = |raw: Option<&str>| {
        raw.and_then(|raw| raw.parse().ok())
            .map_or_else(|| "an unrecorded time".to_owned(), format_epoch_iso8601)
    };
    let until = match task.parked_until.as_deref() {
        Some(until) => format!("until {}", instant(Some(until))),
        None => "with no wake time (it was removed)".to_owned(),
    };
    let resumed = match how {
        _ if held => "Its wake time passed while its project is parked, so it resumes when the project is un-parked.",
        Resume::Wake => "It resumed at its scheduled time.",
        Resume::Early => "The owner started it early.",
    };
    let mut note = format!(
        "\n\n---\n\n## Parked and resumed ({})\n\n\
         This item was parked by {} at {} {until}.\n\
         Reason: {}\n\
         {resumed}\n\
         Continue the work from where it stands. Do not ask again whether to wait for what is described above.",
        instant(Some(now)),
        task.parked_by.as_deref().unwrap_or(actor),
        instant(task.parked_at.as_deref()),
        task.parked_reason.as_deref().unwrap_or("none was given"),
    );
    let questions: Vec<String> = tx
        .prepare(
            "SELECT COALESCE(json_extract(question_json, '$.text'), '') FROM operator_questions
             WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
             ORDER BY created_at, id",
        )?
        .query_map([&task.id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for question in questions.iter().filter(|text| !text.is_empty()) {
        note.push_str(&format!(
            "\nThis question was open while it was parked and has been withdrawn: {question}"
        ));
    }
    Ok(note)
}

/// Clear what would stop the reconcile from starting a new run, as an explicit
/// start does. Unfinished prerequisites, deferral and human-driven items keep
/// their usual effect.
fn settle_previous_attempt(tx: &Connection, id: &str, actor: &str, note: &str, now: &str) -> Result<()> {
    let task = query_task(tx, id).require("task", id)?;
    tx.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
        params![id, note, now],
    )?;
    crate::pr_flow::withdraw_questions(tx, id, "restarted_without_answer")?;
    crate::attentions::lifecycle::withdraw_open_worker_question_groups_for_task_in_tx(
        tx,
        id,
        "restarted_without_answer",
    )?;
    crate::dispatch_admission::resolve_deliberate_park_attention(tx, id)?;
    crate::dispatch_helpers::resolve_attention_kind_in_tx(
        tx,
        id,
        boss_engine_storage_values::attention_kinds::CHURN_GUARD_PARKED_ATTENTION_KIND,
    )?;
    crate::task_status_audit::execute(
        tx,
        "park_resume_dispatch_failure_clear",
        actor,
        "UPDATE tasks SET dispatch_failed_reason = NULL, dispatch_failed_error = NULL, dispatch_failed_at = NULL
         WHERE id = ?1 AND dispatch_failed_reason IS NOT NULL",
        params![id],
    )?;
    let unblock_dependency = crate::work_dependencies::gating_prereqs_for(tx, id)?.is_empty();
    crate::task_status_audit::execute(
        tx,
        "park_resume_hold_clear",
        actor,
        "UPDATE tasks SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL,
             last_status_actor = ?3, updated_at = ?2
         WHERE id = ?1 AND status = 'blocked'
           AND (blocked_reason IN ('worker_failed', 'awaiting_operator_answer', 'question_dismissed')
                OR (blocked_reason = 'awaiting_gatekeeper' AND instr(blocked_detail, ?4) = 1)
                OR (blocked_reason = 'dependency' AND ?5))",
        params![
            id,
            now,
            actor,
            boss_protocol::DECLARED_INCOMPLETE_DETAIL_PREFIX,
            unblock_dependency
        ],
    )?;
    // A delivered PR belongs to review and merge handling; anything else that
    // was being worked goes back to the queue.
    let delivered = task.kind != TaskKind::Revision && task.pr_url.as_deref().is_some_and(|url| !url.trim().is_empty());
    let resting = if delivered { "in_review" } else { "todo" };
    let autostart = !crate::exec_status_helpers::work_item_is_human_driven(tx, id)?;
    crate::task_status_audit::execute(
        tx,
        "park_resume",
        actor,
        "UPDATE tasks SET
             status = CASE WHEN status = 'active' OR (status = 'todo' AND ?4 = 'in_review') THEN ?4 ELSE status END,
             autostart = CASE WHEN ?5 THEN 1 ELSE autostart END,
             last_status_actor = ?3, updated_at = ?2
         WHERE id = ?1",
        params![id, now, actor, resting, autostart],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO park_wake_superseded_executions (execution_id)
         SELECT id FROM work_executions
         WHERE work_item_id = ?1 AND status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')",
        [id],
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The earliest pending wake time (epoch seconds), if any.
    pub fn next_park_wake(&self) -> Result<Option<i64>> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            &format!("SELECT MIN(CAST(parked_until AS INTEGER)) FROM tasks WHERE {PENDING_WAKE}"),
            [],
            |row| row.get(0),
        )?)
    }

    /// Wake every item whose time is at or before `now`. Each wakes in its own
    /// transaction that re-reads the row, so a repeated or concurrent call
    /// wakes nothing twice, and one bad row does not hold back the rest.
    pub fn wake_due_parks(&self, now: i64) -> Result<Vec<WokenPark>> {
        let due: Vec<String> = self
            .connect()?
            .prepare(&format!(
                "SELECT id FROM tasks WHERE {PENDING_WAKE} AND CAST(parked_until AS INTEGER) <= ?1
                 ORDER BY CAST(parked_until AS INTEGER), id"
            ))?
            .query_map([now], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut woken = Vec::new();
        for id in due {
            match self.wake_park(&id, now) {
                Ok(Some(park)) => woken.push(park),
                Ok(None) => {}
                Err(err) => tracing::warn!(work_item_id = %id, ?err, "park wake failed; will retry"),
            }
        }
        Ok(woken)
    }

    fn wake_park(&self, id: &str, now: i64) -> Result<Option<WokenPark>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let Some(task) = query_task(&tx, id)? else {
            return Ok(None);
        };
        if task.parked_at.is_none() || !wake_at(&task).is_some_and(|at| at <= now) {
            return Ok(None);
        }
        let report = resume(
            &tx,
            &mut pending,
            &task,
            LAST_STATUS_ACTOR_ENGINE,
            Resume::Wake,
            &now.to_string(),
        )?;
        commit_and_publish(tx, pending, self.event_bus())?;
        tracing::info!(work_item_id = %id, "park wake: un-parked at its scheduled time");
        Ok(Some(WokenPark {
            work_item_id: id.to_owned(),
            report,
        }))
    }
}
