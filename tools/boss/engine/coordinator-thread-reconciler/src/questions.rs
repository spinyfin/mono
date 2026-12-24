//! Whether a reply leaves the owner with something to answer, and whether an
//! owner turn is asking about or discussing an item rather than acknowledging it.
use super::*;
use boss_protocol::{CoordinatorChatItemKind as ItemKind, CoordinatorChatMessageRole as Role};
use boss_work_db::{coordinator_owner_discussing, coordinator_reply_asks};

pub(super) fn asks_owner(turn: &ImportedHistoryTurn) -> bool {
    turn.items.iter().any(|item| match &item.item.kind {
        ItemKind::Message(message) if message.role == Role::Coordinator => coordinator_reply_asks(&message.text),
        _ => false,
    })
}

pub(super) fn owner_discussing(turn: &ImportedHistoryTurn) -> bool {
    turn.items.iter().any(|item| match &item.item.kind {
        ItemKind::Message(message) if message.role == Role::Operator => coordinator_owner_discussing(&message.text),
        _ => false,
    })
}
