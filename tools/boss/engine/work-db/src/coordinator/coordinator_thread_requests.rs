//! When a request's thread is finished: its work is filed and nothing in the
//! conversation is still outstanding.
//!
//! A filing is read from the turns tagged to a thread, so it counts no matter
//! when the turn joined. A resolved thread never resolves again for the same
//! filing: reopening it to discuss the item leaves it open until something
//! newer is filed from it.

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261223_2040_coordinator_thread_requests";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_turn_exchanges (
            turn_uid TEXT PRIMARY KEY, operator INTEGER NOT NULL, asks INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_requests (
            thread_id TEXT PRIMARY KEY REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            settled_filed_at INTEGER NOT NULL DEFAULT -1,
            agent_at INTEGER,
            agent_reported_at INTEGER
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_conversion (
            id INTEGER PRIMARY KEY CHECK (id=1), converted_at INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

/// When the newest turn of thread `t.id` that filed work started.
const FILED_AT: &str = "SELECT MAX(h.started_at) FROM coordinator_thread_items i
    JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
    WHERE i.thread_id=t.id AND i.tag_source!='engine_notice' AND h.latent_work_items_json NOT IN ('','[]')";

/// A background agent has not reported, or the coordinator asked a question in
/// this thread after the owner's last message in it.
const UNFINISHED: &str = "SELECT
    EXISTS(SELECT 1 FROM coordinator_thread_agent_activity WHERE thread_id=?1 AND status_line!='')
    OR EXISTS(SELECT 1 FROM coordinator_thread_requests
              WHERE thread_id=?1 AND agent_at>COALESCE(agent_reported_at,-1))
    OR COALESCE((SELECT MAX(CASE WHEN e.asks THEN t.started_at END)
                     >= COALESCE(MAX(CASE WHEN e.operator THEN t.started_at END),0)
                 FROM coordinator_thread_items i
                 JOIN coordinator_history_turns t ON t.turn_uid=i.turn_uid
                 JOIN coordinator_turn_exchanges e ON e.turn_uid=i.turn_uid
                 WHERE i.thread_id=?1 AND i.tag_source!='engine_notice'),0)";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record what one finished turn did to the conversation: whether the owner
    /// spoke in it, and whether the reply asked the owner something.
    pub fn record_coordinator_turn_exchange(&self, turn: &str, operator: bool, asks: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO coordinator_turn_exchanges VALUES (?1,?2,?3)
             ON CONFLICT(turn_uid) DO UPDATE SET operator=excluded.operator,asks=excluded.asks",
            params![turn, operator, asks],
        )?;
        Ok(())
    }

    /// A turn started at `at` launched a background agent from these threads.
    pub fn record_coordinator_thread_agent_launch(&self, ids: &[String], at: i64) -> Result<()> {
        let conn = self.connect()?;
        for id in ids {
            conn.execute(
                "INSERT INTO coordinator_thread_requests (thread_id,agent_at) VALUES (?1,?2)
                 ON CONFLICT(thread_id) DO UPDATE SET agent_at=MAX(COALESCE(agent_at,0),excluded.agent_at)",
                params![canonical_id(&conn, id)?, at],
            )?;
        }
        Ok(())
    }

    /// Threads that work never holds open: their filings decide when they are
    /// finished.
    pub fn track_coordinator_threads(&self, ids: &[String]) -> Result<()> {
        let conn = self.connect()?;
        for id in ids {
            conn.execute(
                "INSERT OR IGNORE INTO coordinator_thread_requests (thread_id) VALUES (?1)",
                [canonical_id(&conn, id)?],
            )?;
        }
        Ok(())
    }

    /// The filings already in this thread are dealt with: it was opened to
    /// discuss them, so it stays open.
    pub fn acknowledge_coordinator_thread_filings(&self, id: &str) -> Result<()> {
        let conn = self.connect()?;
        let id = canonical_id(&conn, id)?;
        conn.execute(
            &format!(
                "INSERT INTO coordinator_thread_requests (thread_id,settled_filed_at)
                 SELECT t.id,COALESCE(({FILED_AT}),-1) FROM coordinator_threads t WHERE t.id=?1
                 ON CONFLICT(thread_id) DO UPDATE SET
                     settled_filed_at=MAX(settled_filed_at,excluded.settled_filed_at)"
            ),
            [id],
        )?;
        Ok(())
    }

    /// Resolve every open thread that has a filing waiting and nothing
    /// unfinished, and return the ones that changed. The first pass also takes
    /// in the open threads that only a work item holds. A filing is settled
    /// once, so reopening a thread to discuss it sticks.
    pub fn settle_coordinator_threads(&self, now: i64) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let converting = tx.execute(
            "INSERT OR IGNORE INTO coordinator_thread_conversion (id,converted_at) VALUES (1,?1)",
            [now],
        )? > 0;
        if converting {
            // -2 is below "no filing", so these settle once nothing is unfinished.
            tx.execute(
                "INSERT OR IGNORE INTO coordinator_thread_requests (thread_id,settled_filed_at)
                 SELECT t.id,-2 FROM coordinator_threads t
                 WHERE t.status IN ('active','reported') AND t.creation_trigger!='manual'
                   AND EXISTS(SELECT 1 FROM coordinator_thread_links l WHERE l.thread_id=t.id
                       AND l.target_kind IN ('work_item','project')
                       AND (t.creation_trigger IN ('work_item','subagent') OR t.id='thr_followup_' || l.target_id))",
                [],
            )?;
        }
        let candidates = tx
            .prepare(&format!(
                "SELECT c.id, COALESCE(c.filed,-1), c.status IN ('active','reported') FROM (
                    SELECT t.id, t.status, ({FILED_AT}) AS filed, r.settled_filed_at AS settled
                    FROM coordinator_threads t
                    LEFT JOIN coordinator_thread_requests r ON r.thread_id=t.id
                    WHERE t.creation_trigger!='manual') c
                 WHERE COALESCE(c.filed,-1)>COALESCE(c.settled,-1) ORDER BY c.id"
            ))?
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut resolved = Vec::new();
        for (id, filed, open) in candidates {
            if open && tx.query_row(UNFINISHED, [&id], |r| r.get::<_, bool>(0))? {
                continue;
            }
            // A thread that is not open just takes note of the newer filing.
            resolve(&tx, &id, filed, now)?;
            if open {
                resolved.push(read_thread(&tx, &id)?.context("settled thread missing")?);
            }
        }
        tx.commit()?;
        Ok(resolved)
    }
}

/// Whether this thread follows its filings rather than the board.
pub(super) fn is_tracked(conn: &Connection, id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_thread_requests WHERE thread_id=?1)",
        [id],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

/// `reported_at` is the last activity, not `now`: only a later turn reopens.
fn resolve(conn: &Connection, id: &str, filed: i64, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE coordinator_threads SET status='resolved',reported_at=last_activity_at,
             updated_at=MAX(updated_at,?2),unrelated_turns_since_report=0
         WHERE id=?1 AND status IN ('active','reported')",
        params![id, now],
    )?;
    conn.execute(
        "INSERT INTO coordinator_thread_requests (thread_id,settled_filed_at) VALUES (?1,?2)
         ON CONFLICT(thread_id) DO UPDATE SET settled_filed_at=MAX(settled_filed_at,excluded.settled_filed_at)",
        params![id, filed],
    )?;
    Ok(())
}

/// The merged thread keeps whatever either side was still waiting for. A
/// resolved side's filing is not carried as dealt with, so it resolves the
/// conversation it turns out to belong to.
pub(super) fn merge_requests(conn: &Connection, survivor: &str, retired: &str, retired_open: bool) -> Result<()> {
    conn.execute(
        "INSERT INTO coordinator_thread_requests (thread_id,settled_filed_at,agent_at,agent_reported_at)
         SELECT ?1,CASE WHEN ?3 THEN settled_filed_at ELSE -1 END,agent_at,agent_reported_at
         FROM coordinator_thread_requests WHERE thread_id=?2
         ON CONFLICT(thread_id) DO UPDATE SET
             settled_filed_at=MAX(settled_filed_at,excluded.settled_filed_at),
             agent_at=CASE WHEN agent_at IS NULL THEN excluded.agent_at
                 ELSE MAX(agent_at,COALESCE(excluded.agent_at,0)) END,
             agent_reported_at=CASE WHEN agent_at>COALESCE(agent_reported_at,-1) THEN agent_reported_at
                 WHEN excluded.agent_at>COALESCE(excluded.agent_reported_at,-1) THEN excluded.agent_reported_at
                 ELSE MAX(COALESCE(agent_reported_at,-1),COALESCE(excluded.agent_reported_at,-1)) END",
        params![survivor, retired, retired_open],
    )?;
    Ok(())
}
