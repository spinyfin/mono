//! Storage for the thread lifecycle sweep: the facts each open thread is judged
//! on, and the transition applied to the ones that are finished. The rules
//! themselves live in `boss-coordinator-thread-lifecycle`.

use super::{CoordinatorThreadSummary, canonical_id, read_thread, reconciliation, requests};
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261224_0900_coordinator_thread_reopened_at";
pub(crate) const FINISHED_AT_MIGRATION_ID: &str = "20261224_2220_coordinator_thread_finished_at";

/// Record when a thread was last reopened, so the sweep counts quiet time from
/// there and not from the conversation that preceded the close.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "coordinator_threads", "reopened_at")? {
        conn.execute_batch("ALTER TABLE coordinator_threads ADD COLUMN reopened_at INTEGER")?;
    }
    Ok(())
}

/// Record when the sweep finished a thread, so later `updated_at` bumps
/// (activity refreshes, status updates, renames) cannot extend an expired
/// thread's follow-up window.
pub(crate) fn migrate_finished_at(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "coordinator_threads", "finished_at")? {
        conn.execute_batch(
            "ALTER TABLE coordinator_threads ADD COLUMN finished_at INTEGER;
             UPDATE coordinator_threads SET finished_at = updated_at
             WHERE status IN ('resolved','expired') AND finished_at IS NULL;",
        )?;
    }
    Ok(())
}

/// What the sweep knows about one open thread. Times are epoch milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorThreadLifecycleFacts {
    pub id: String,
    /// The thread is waiting for the owner to read an agent's result.
    #[builder(default)]
    pub reported: bool,
    /// A background agent is running or has not reported.
    #[builder(default)]
    pub running: bool,
    /// The coordinator asked a question after the owner last spoke.
    #[builder(default)]
    pub awaiting_owner: bool,
    /// The newest conversation or agent activity. Work progress never moves it.
    pub active_at: i64,
    pub reported_at: Option<i64>,
    pub seen_at: Option<i64>,
    /// The owner wrote in this thread after its report.
    #[builder(default)]
    pub owner_followed_up: bool,
    /// Finished owner turns elsewhere since the later of `active_at` and
    /// `seen_at`.
    #[builder(default)]
    pub unrelated_owner_turns: u32,
    /// Trigger-3 effort thread; its linked work keeps it open.
    #[builder(default)]
    pub ongoing_effort: bool,
    /// The thread links at least one project or work item.
    #[builder(default)]
    pub effort_linked: bool,
    /// A linked project, child task, or chore is still open.
    #[builder(default)]
    pub effort_open: bool,
}

/// How the sweep takes a thread off the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinatorThreadFinish {
    /// The conversation is over.
    Resolved,
    /// Nothing happened in it for the whole inactivity period.
    Expired,
    /// An ongoing effort's linked work has all finished.
    Reported,
    /// A previously reported ongoing effort has open work again.
    Reopened,
}

/// Open threads the sweep may finish. Hand-made threads stay until closed by
/// hand. Ongoing-effort threads are judged with their linked work in view.
///
/// Owner messages include image-only prompts. A turn is finished once its
/// exchange or boundary was recorded, or a later turn started. A notice's
/// membership belongs to that item, not to its turn.
const FACTS: &str = "
WITH open AS (
    SELECT t.id, t.status, t.reported_at, t.last_seen_at,
        EXISTS(SELECT 1 FROM coordinator_thread_agent_activity a WHERE a.thread_id=t.id AND a.status_line!='')
            OR COALESCE(r.agent_at > COALESCE(r.agent_reported_at,-1), 0) AS running,
        MAX(t.created_at, COALESCE(t.reported_at,0), COALESCE(t.reopened_at,0),
            COALESCE(r.agent_at,0), COALESCE(r.agent_reported_at,0),
            COALESCE((SELECT MAX(h.ended_at) FROM coordinator_thread_items i
                      JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
                      WHERE i.thread_id=t.id AND i.tag_source!='engine_notice'),0)) AS active_at,
        t.creation_trigger='ongoing_effort' AS ongoing_effort,
        EXISTS(SELECT 1 FROM coordinator_thread_links l WHERE l.thread_id=t.id
               AND l.target_kind IN ('project','work_item')) AS effort_linked,
        {effort_open} AS effort_open
    FROM coordinator_threads t
    LEFT JOIN coordinator_thread_requests r ON r.thread_id=t.id
    WHERE t.status IN ('active','reported') AND t.creation_trigger != 'manual'
)
SELECT o.id, o.status='reported', o.running, o.active_at, o.reported_at, o.last_seen_at,
    EXISTS(SELECT 1 FROM coordinator_thread_items i
           JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
           WHERE i.thread_id=o.id AND i.tag_source!='engine_notice' AND (h.owner_excerpt!='' OR EXISTS(
                 SELECT 1 FROM coordinator_history_items m WHERE m.turn_uid=h.turn_uid
                 AND json_extract(m.item_json,'$.kind.role')='operator'))
             AND h.started_at > o.reported_at),
    (SELECT COUNT(*) FROM coordinator_history_turns h
     WHERE h.started_at > MAX(o.active_at, COALESCE(o.last_seen_at,0)) AND (h.owner_excerpt!='' OR EXISTS(
           SELECT 1 FROM coordinator_history_items m WHERE m.turn_uid=h.turn_uid
           AND json_extract(m.item_json,'$.kind.role')='operator'))
       AND NOT EXISTS(SELECT 1 FROM coordinator_thread_items i
                      WHERE i.thread_id=o.id AND i.turn_uid=h.turn_uid AND i.tag_source!='engine_notice')
       AND (EXISTS(SELECT 1 FROM coordinator_turn_exchanges e WHERE e.turn_uid=h.turn_uid AND e.operator)
            OR EXISTS(SELECT 1 FROM coordinator_history_items b WHERE b.turn_uid=h.turn_uid AND b.item_kind='turn_boundary')
            OR EXISTS(SELECT 1 FROM coordinator_history_turns n WHERE n.started_at > h.started_at))),
    {awaiting_owner},
    o.ongoing_effort, o.effort_linked, o.effort_open
FROM open o ORDER BY o.id";

pub(super) fn effort_open_sql(thread_id: &str) -> String {
    format!(
        "EXISTS(
            SELECT 1 FROM coordinator_thread_links l JOIN projects p ON p.id=l.target_id
            WHERE l.thread_id={thread_id} AND l.target_kind='project'
              AND p.status NOT IN ('done','archived')
            UNION ALL
            SELECT 1 FROM coordinator_thread_links l JOIN tasks c ON c.id=l.target_id
            WHERE l.thread_id={thread_id} AND l.target_kind='work_item'
              AND c.deleted_at IS NULL AND c.status NOT IN ('done','archived')
            UNION ALL
            SELECT 1 FROM coordinator_thread_links l JOIN tasks c ON c.project_id=l.target_id
            WHERE l.thread_id={thread_id} AND l.target_kind='project'
              AND c.deleted_at IS NULL AND c.status NOT IN ('done','archived')
        )"
    )
}

pub(super) fn has_open_effort(conn: &Connection, thread_id: &str) -> Result<bool> {
    conn.query_row(&format!("SELECT {}", effort_open_sql("?1")), [thread_id], |r| r.get(0))
        .map_err(Into::into)
}

fn facts(conn: &Connection) -> Result<Vec<CoordinatorThreadLifecycleFacts>> {
    let awaiting_owner = requests::unanswered_question_sql("o.id", "i", "t", "e.operator");
    conn.prepare(
        &FACTS
            .replace("{awaiting_owner}", &awaiting_owner)
            .replace("{effort_open}", &effort_open_sql("t.id")),
    )?
    .query_map([], |r| {
        Ok(CoordinatorThreadLifecycleFacts {
            id: r.get(0)?,
            reported: r.get(1)?,
            running: r.get(2)?,
            active_at: r.get(3)?,
            reported_at: r.get(4)?,
            seen_at: r.get(5)?,
            owner_followed_up: r.get(6)?,
            unrelated_owner_turns: r.get(7)?,
            awaiting_owner: r.get(8)?,
            ongoing_effort: r.get(9)?,
            effort_linked: r.get(10)?,
            effort_open: r.get(11)?,
        })
    })?
    .collect::<rusqlite::Result<Vec<_>>>()
    .map_err(Into::into)
}

/// `reported_at` becomes the last activity, so only a later turn reopens the
/// thread. Its filings are settled, so reopening it to discuss them sticks.
fn finish(
    conn: &Connection,
    facts: &CoordinatorThreadLifecycleFacts,
    how: CoordinatorThreadFinish,
    now_ms: i64,
) -> Result<()> {
    match how {
        CoordinatorThreadFinish::Reported => {
            conn.execute(
                "UPDATE coordinator_threads SET status='reported', close_reason=NULL,
                     reported_at=?2, updated_at=MAX(updated_at,?3), unrelated_turns_since_report=0
                 WHERE id=?1",
                params![facts.id, now_ms, now_ms],
            )?;
        }
        CoordinatorThreadFinish::Reopened => {
            conn.execute(
                "UPDATE coordinator_threads SET status='active', close_reason=NULL,
                     reported_at=NULL, updated_at=MAX(updated_at,?2), unrelated_turns_since_report=0
                 WHERE id=?1",
                params![facts.id, now_ms],
            )?;
        }
        CoordinatorThreadFinish::Resolved | CoordinatorThreadFinish::Expired => {
            let (status, reason) = match how {
                CoordinatorThreadFinish::Resolved => ("resolved", "question_answered"),
                _ => ("expired", "inactivity_expired"),
            };
            conn.execute(
                "UPDATE coordinator_threads SET status=?2, close_reason=?3, reported_at=?4,
                     updated_at=MAX(updated_at,?5), finished_at=?5, unrelated_turns_since_report=0
                 WHERE id=?1",
                params![facts.id, status, reason, facts.active_at, now_ms],
            )?;
            requests::acknowledge(conn, &facts.id)?;
        }
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Judge every open thread the sweep may finish and apply `decide`'s answer,
    /// in one write transaction so a turn archived meanwhile cannot be missed.
    /// Returns the threads that changed.
    pub fn finish_coordinator_threads(
        &self,
        now_ms: i64,
        decide: &dyn Fn(&CoordinatorThreadLifecycleFacts) -> Option<CoordinatorThreadFinish>,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let per_request = reconciliation::per_request_enabled(&tx)?;
        let mut finished = Vec::new();
        for facts in facts(&tx)? {
            // With per-request filing off, threads stay open until their work finishes.
            if !per_request && reconciliation::has_open_work(&tx, &facts.id)? {
                continue;
            }
            let Some(how) = decide(&facts) else { continue };
            finish(&tx, &facts, how, now_ms)?;
            let id = canonical_id(&tx, &facts.id)?;
            finished.push(read_thread(&tx, &id)?.context("finished thread missing")?);
        }
        tx.commit()?;
        Ok(finished)
    }
}
