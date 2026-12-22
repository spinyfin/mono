//! Read durable native child evidence without interpreting names or parent turns.
use super::*;
use boss_protocol::CoordinatorChatItem;
use std::collections::BTreeMap;

pub struct CoordinatorThreadAgentEvidence {
    pub thread: CoordinatorThreadSummary,
    /// Exact generation-qualified link ids. Missing evidence stays absent.
    pub agents: BTreeMap<String, CoordinatorChatItem>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Open threads linked to native children, optionally restricted to one chat
    /// generation. Other linked generations are still read to retain live siblings.
    pub fn coordinator_thread_agent_evidence(
        &self,
        generation: Option<&str>,
    ) -> Result<Vec<CoordinatorThreadAgentEvidence>> {
        let conn = self.connect()?;
        let ids = conn
            .prepare(
                "SELECT DISTINCT t.id FROM coordinator_threads t
             JOIN coordinator_thread_links l ON l.thread_id=t.id
             WHERE t.status='active' AND l.target_kind='subagent'
             AND (?1 IS NULL OR substr(l.target_id,1,length(?1)+1)=?1 || ':')
             ORDER BY t.id",
            )?
            .query_map([generation], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut query = conn.prepare(
            "SELECT l.target_id,i.item_json FROM coordinator_thread_links l
             JOIN coordinator_history_sessions s
               ON substr(l.target_id,1,length(s.generation_id)+1)=s.generation_id || ':'
             JOIN coordinator_history_turns h ON h.session_id=s.session_id
             JOIN coordinator_history_items i ON i.turn_uid=h.turn_uid
             WHERE l.thread_id=?1 AND l.target_kind='subagent' AND i.item_kind='agent'
               AND l.target_id=s.generation_id || ':' || json_extract(i.item_json,'$.kind.session_id')
             ORDER BY i.item_seq",
        )?;
        let mut evidence = Vec::new();
        for id in ids {
            let Some(thread) = read_thread(&conn, &id)? else {
                continue;
            };
            let rows = query.query_map([&id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut agents = BTreeMap::new();
            for row in rows {
                let (link, json) = row?;
                let item: CoordinatorChatItem = serde_json::from_str(&json)?;
                // Sequence belongs to the exact chat generation in the link.
                if agents
                    .get(&link)
                    .is_none_or(|old: &CoordinatorChatItem| old.updated_seq < item.updated_seq)
                {
                    agents.insert(link, item);
                }
            }
            evidence.push(CoordinatorThreadAgentEvidence { thread, agents });
        }
        Ok(evidence)
    }
}
