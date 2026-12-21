//! What has already been reconciled and published, so a pass costs only what
//! changed since the last one.
use super::*;
use boss_engine_coordinator_chat::TurnSpan;
use boss_work_db::CoordinatorThreadRpc;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Debug, Default)]
pub struct Reconciler {
    /// Fingerprint of each reconciled turn, by turn uid.
    pub(super) turns: HashMap<String, u64>,
    /// Thread ids last published for each item.
    pub(super) tags: HashMap<String, Vec<String>>,
}

/// Hash of everything about one turn that reconciliation reads from the chat
/// and the RPC observations.
pub(super) fn fingerprint(
    span: &TurnSpan,
    turn: &ImportedHistoryTurn,
    snapshot: &AttributionSnapshot,
    observations: &[CoordinatorThreadRpc],
) -> u64 {
    let launched = Some(&span.turn_id);
    let mut seen = format!("{span:?}{}", turn.turn_uid);
    for item in &turn.items {
        seen += &format!(
            "{}:{}{:?}",
            item.item_uid,
            item.item.updated_seq,
            snapshot.bindings.by_prompt_item.get(&item.item_id)
        );
    }
    for rpc in observations.iter().filter(|rpc| rpc.turn_id == span.turn_id) {
        seen += &format!("{rpc:?}");
    }
    for tool in &snapshot.root_executions {
        if tool.turn_id.as_ref() == launched {
            seen += &format!("{tool:?}");
        }
    }
    for agent in &snapshot.subagents {
        if agent.launch_turn_id.as_ref() == launched {
            seen += &format!("{agent:?}");
        }
    }
    for launch in &snapshot.background_launches {
        if launch.launch_turn_id.as_ref() == launched {
            seen += &format!("{launch:?}");
        }
    }
    // A report's status line depends on agents launched by earlier turns.
    if matches!(span.origin, Some(Origin::TaskNotification | Origin::Peer)) {
        for agent in &snapshot.subagents {
            seen += &format!("{}{:?}", agent.session_id, agent.status);
        }
    }
    let mut hasher = DefaultHasher::new();
    seen.hash(&mut hasher);
    hasher.finish()
}
