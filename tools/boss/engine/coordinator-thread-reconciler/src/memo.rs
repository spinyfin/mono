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
    pub(super) topic_grouping: bool,
    pub(super) resolve_on_filing: bool,
}

impl Reconciler {
    /// Whether work a turn files joins the turn's thread and duplicate threads
    /// are combined. Off by default, so the caller's kill switch decides.
    pub fn set_topic_grouping(&mut self, enabled: bool) {
        self.topic_grouping = enabled;
    }

    /// Whether each request has a thread that resolves once its work is filed.
    /// Off by default, so the caller's kill switch decides.
    pub fn set_resolve_on_filing(&mut self, enabled: bool) {
        self.resolve_on_filing = enabled;
    }
}

/// Hash of the revision markers reconciliation reads from the chat and the
/// RPC observations. No tool payload is read.
pub(super) fn fingerprint(
    span: &TurnSpan,
    turn: &ImportedHistoryTurn,
    snapshot: &AttributionSnapshot,
    observations: &[CoordinatorThreadRpc],
) -> u64 {
    let launched = Some(&span.turn_id);
    let mut hasher = DefaultHasher::new();
    span.turn_id.hash(&mut hasher);
    span.item_ids.hash(&mut hasher);
    span.completed.hash(&mut hasher);
    std::mem::discriminant(&span.kind).hash(&mut hasher);
    origin_tag(span.origin.as_ref()).hash(&mut hasher);
    span.origin_detail.hash(&mut hasher);
    span.peer_sender_session_id.hash(&mut hasher);
    span.peer_senders.hash(&mut hasher);
    turn.turn_uid.hash(&mut hasher);
    for item in &turn.items {
        item.item_uid.hash(&mut hasher);
        item.item_id.hash(&mut hasher);
        item.item.updated_seq.hash(&mut hasher);
        item.item_kind.hash(&mut hasher);
        snapshot.bindings.by_prompt_item.get(&item.item_id).hash(&mut hasher);
    }
    for rpc in observations.iter().filter(|rpc| rpc.turn_id == span.turn_id) {
        rpc.target_id.hash(&mut hasher);
        rpc.operation.hash(&mut hasher);
        rpc.started.hash(&mut hasher);
    }
    for tool in &snapshot.root_executions {
        if tool.turn_id.as_ref() == launched {
            tool.item_id.hash(&mut hasher);
            tool.tool_call_id.hash(&mut hasher);
            tool.tool_name.hash(&mut hasher);
            tool.updated_seq.hash(&mut hasher);
        }
    }
    for agent in &snapshot.subagents {
        if agent.launch_turn_id.as_ref() == launched {
            agent.session_id.hash(&mut hasher);
            std::mem::discriminant(&agent.status).hash(&mut hasher);
            std::mem::discriminant(&agent.launch_mode).hash(&mut hasher);
            agent.name.hash(&mut hasher);
            agent.parent_session_id.hash(&mut hasher);
        }
    }
    for launch in &snapshot.background_launches {
        if launch.launch_turn_id.as_ref() == launched {
            launch.tool_call_id.hash(&mut hasher);
            launch.item_id.hash(&mut hasher);
        }
    }
    // A report's status line depends on agents launched by earlier turns.
    if matches!(span.origin, Some(Origin::TaskNotification | Origin::Peer)) {
        for agent in &snapshot.subagents {
            agent.session_id.hash(&mut hasher);
            std::mem::discriminant(&agent.status).hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn origin_tag(origin: Option<&Origin>) -> u8 {
    match origin {
        None => 0,
        Some(Origin::Human) => 1,
        Some(Origin::Engine) => 2,
        Some(Origin::Peer) => 3,
        Some(Origin::TaskNotification) => 4,
        Some(Origin::Unknown) => 5,
    }
}
