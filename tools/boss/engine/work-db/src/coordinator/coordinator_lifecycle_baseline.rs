//! Reference call from mono commit 09caf83b, retained only for comparable measurements.
use super::*;

const BASELINE_FACTS: &str = "
WITH open AS (
    SELECT t.id, t.status, t.reported_at, t.last_seen_at,
        EXISTS(SELECT 1 FROM coordinator_thread_agent_activity a WHERE a.thread_id=t.id AND a.status_line!='')
            OR COALESCE(r.agent_at > COALESCE(r.agent_reported_at,-1), 0) AS running,
        MAX(t.created_at, COALESCE(t.reported_at,0), COALESCE(t.reopened_at,0),
            COALESCE(r.agent_at,0), COALESCE(r.agent_reported_at,0),
            COALESCE((SELECT MAX(h.ended_at) FROM coordinator_thread_items i
                      JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
                      WHERE i.thread_id=t.id AND i.tag_source!='engine_notice'),0)) AS active_at
    FROM coordinator_threads t
    LEFT JOIN coordinator_thread_requests r ON r.thread_id=t.id
    WHERE t.status IN ('active','reported') AND t.creation_trigger NOT IN ('manual','ongoing_effort')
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
    {awaiting_owner}
FROM open o ORDER BY o.id";

fn baseline_facts(conn: &Connection) -> Result<Vec<CoordinatorThreadLifecycleFacts>> {
    let awaiting_owner = requests::unanswered_question_sql("o.id", "i", "t", "e.operator");
    conn.prepare(&BASELINE_FACTS.replace("{awaiting_owner}", &awaiting_owner))?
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
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub(crate) fn baseline_finish_coordinator_threads(
        &self,
        now_ms: i64,
        decide: &dyn Fn(&CoordinatorThreadLifecycleFacts) -> Option<CoordinatorThreadFinish>,
    ) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let per_request = reconciliation::per_request_enabled(&tx)?;
        let mut finished = Vec::new();
        for facts in baseline_facts(&tx)? {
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
