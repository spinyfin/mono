//! Reference call from mono commit 09caf83b, retained only for comparable measurements.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    pub(crate) fn baseline_settle_coordinator_threads(&self, now: i64) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let converting = tx.execute(
            "INSERT OR IGNORE INTO coordinator_thread_conversion (id,converted_at) VALUES (1,?1)",
            [now],
        )? > 0;
        if converting {
            backfill_turn_exchanges(&tx)?;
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
            // Existing discussion threads already have their filings; keep them open.
            tx.execute(
                &format!(
                    "INSERT OR IGNORE INTO coordinator_thread_requests (thread_id,settled_filed_at)
                     SELECT t.id, COALESCE(({FILED_AT}),-1) FROM coordinator_threads t
                     WHERE t.creation_trigger!='manual' AND COALESCE(({FILED_AT}),-1)>-1"
                ),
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
        let unfinished = unfinished_sql();
        for (id, filed, open) in candidates {
            if open && tx.query_row(&unfinished, [&id], |r| r.get::<_, bool>(0))? {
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
