//! Read durable native child evidence without interpreting names or parent turns.
use super::*;
use boss_protocol::CoordinatorChatItem;
use std::collections::{BTreeMap, HashMap};

pub struct CoordinatorThreadAgentEvidence {
    pub thread: CoordinatorThreadSummary,
    /// Exact generation-qualified link ids. Missing evidence stays absent.
    pub agents: BTreeMap<String, CoordinatorChatItem>,
}

pub(crate) const SUBAGENT_THREAD_IDS_BY_GENERATION_SQL: &str = "SELECT DISTINCT t.id FROM coordinator_threads t
                     JOIN coordinator_thread_links l ON l.thread_id=t.id
                     WHERE t.status='active' AND l.target_kind='subagent'
                       AND l.target_id>=?1 AND l.target_id<?2
                     ORDER BY t.id";

pub(crate) const AGENT_ITEMS_BY_SESSION_SQL: &str = "SELECT i.item_seq,i.item_json FROM coordinator_history_items i
             INDEXED BY coordinator_history_items_agent_session_idx
             WHERE i.session_id=?1 AND i.item_kind='agent'
               AND json_extract(i.item_json,'$.kind.session_id')=?2
             ORDER BY i.item_seq";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Open threads linked to native children, optionally restricted to one chat
    /// generation. Other linked generations are still read to retain live siblings.
    pub fn coordinator_thread_agent_evidence(
        &self,
        generation: Option<&str>,
    ) -> Result<Vec<CoordinatorThreadAgentEvidence>> {
        let conn = self.connect()?;
        let ids: Vec<String> = match generation {
            Some(generation_id) => {
                // Range scan over `idx_coord_thread_links_by_target`: ASCII ';' is ':' + 1,
                // so `[generation_id:, generation_id;)` matches exactly the `generation_id:`
                // prefix under BINARY collation.
                let start = format!("{generation_id}:");
                let end = format!("{generation_id};");
                conn.prepare(SUBAGENT_THREAD_IDS_BY_GENERATION_SQL)?
                    .query_map(params![start, end], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            None => conn
                .prepare(
                    "SELECT DISTINCT t.id FROM coordinator_threads t
                     JOIN coordinator_thread_links l ON l.thread_id=t.id
                     WHERE t.status='active' AND l.target_kind='subagent'
                     ORDER BY t.id",
                )?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        let mut session_stmt =
            conn.prepare("SELECT session_id FROM coordinator_history_sessions WHERE generation_id=?1")?;
        let mut item_stmt = conn.prepare(AGENT_ITEMS_BY_SESSION_SQL)?;
        let mut sessions: HashMap<String, Option<String>> = HashMap::new();
        let mut evidence = Vec::new();
        for id in ids {
            let Some(thread) = read_thread(&conn, &id)? else {
                continue;
            };
            let mut agents = BTreeMap::new();
            for link in thread
                .links
                .iter()
                .filter(|link| link.target_kind == CoordinatorThreadLinkKind::Subagent)
            {
                // Try every colon boundary so even a generation_id containing ':'
                // resolves via the unique generation_id index; real ids contain one.
                let mut matched: Vec<(i64, String)> = Vec::new();
                for (colon, _) in link.target_id.match_indices(':') {
                    let generation_id = &link.target_id[..colon];
                    let child_session = &link.target_id[colon + 1..];
                    let session_id = match sessions.get(generation_id) {
                        Some(cached) => cached.as_deref(),
                        None => {
                            let found: Option<String> = session_stmt
                                .query_row([generation_id], |r| r.get::<_, String>(0))
                                .optional()?;
                            sessions.insert(generation_id.to_owned(), found);
                            sessions.get(generation_id).and_then(Option::as_deref)
                        }
                    };
                    let Some(session_id) = session_id else {
                        continue;
                    };
                    let rows = item_stmt.query_map(params![session_id, child_session], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?;
                    for row in rows {
                        matched.push(row?);
                    }
                }
                if matched.len() > 1 {
                    matched.sort_by_key(|(seq, _)| *seq);
                }
                for (_, json) in matched {
                    let item: CoordinatorChatItem = serde_json::from_str(&json)?;
                    // Sequence belongs to the exact chat generation in the link.
                    if agents
                        .get(&link.target_id)
                        .is_none_or(|old: &CoordinatorChatItem| old.updated_seq < item.updated_seq)
                    {
                        agents.insert(link.target_id.clone(), item);
                    }
                }
            }
            evidence.push(CoordinatorThreadAgentEvidence { thread, agents });
        }
        Ok(evidence)
    }
}

#[cfg(test)]
#[path = "repeated_query_agents_baseline.rs"]
mod read_volume_baseline;
