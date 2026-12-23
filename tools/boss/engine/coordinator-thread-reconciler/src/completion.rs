//! Native completion is independent of the parent's next turn. The archived
//! agent item is durable evidence of the terminal notification delivered to it.
use super::*;
use boss_protocol::CoordinatorChatItemKind;

/// Also used after startup import to repair existing active rows. Unknown or
/// missing evidence, live siblings, and manual closures are never completion.
pub fn reconcile_completed_agents(db: &WorkDb, generation: Option<&str>) -> Result<Vec<Thread>> {
    let mut changed = Vec::new();
    for evidence in db.coordinator_thread_agent_evidence(generation)? {
        let mut links = evidence
            .thread
            .links
            .iter()
            .filter(|link| link.target_kind == LinkKind::Subagent);
        let mut completed_at = 0;
        let all_completed = links.all(|link| {
            let Some(item) = evidence.agents.get(&link.target_id) else {
                return false;
            };
            let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                return false;
            };
            if agent.status != AgentStatus::Completed || agent.parent_session_id.is_some() {
                return false;
            }
            let Some(ended) = agent.ended_ts_ms.and_then(|ts| i64::try_from(ts).ok()) else {
                return false;
            };
            completed_at = completed_at.max(ended);
            true
        });
        if !all_completed || completed_at < evidence.thread.last_activity_at {
            continue;
        }
        // Native completion is not the coordinator reporting a filed result.
        // A filed thread stays open until that reporting turn, or until the
        // agent can no longer report (stale-generation cleanup). A
        // subagent-only thread has no filing, so this is still the report.
        let waiting = db.coordinator_thread_agent_awaiting_report(&evidence.thread.id)?;
        let saved = if waiting {
            db.refresh_coordinator_thread_activity(&evidence.thread.id, Some(""), false, completed_at)?
        } else {
            db.refresh_coordinator_thread_activity(
                &evidence.thread.id,
                Some("Result reported in chat"),
                true,
                completed_at,
            )?
        };
        if saved != evidence.thread {
            changed.push(saved);
        }
    }
    Ok(changed)
}
