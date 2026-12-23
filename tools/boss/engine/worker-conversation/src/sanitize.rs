//! What leaves the engine: credential patterns removed and every string bounded.
//! The reducer has already removed the run's own secrets.

use boss_engine_live_status_redact::redact_credentials;
use boss_protocol::{
    CoordinatorChatConnectionState, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageRole,
    CoordinatorChatNoticeKind,
};
use serde_json::Value;

/// Ceiling for the worker's messages and thoughts.
pub(crate) const TEXT_CHARS: usize = 32_000;
/// Ceiling for what was sent to the worker, the brief above all.
pub(crate) const PROMPT_CHARS: usize = 64_000;
/// Ceiling for each string of the run's connection state.
const STATE_CHARS: usize = 4_000;
const TRUNCATED: &str = "\n… [truncated]";

pub(crate) fn text(input: &str, limit: usize) -> String {
    let mut out = redact_credentials(input);
    if let Some((end, _)) = out.char_indices().nth(limit) {
        out.truncate(end);
        out.push_str(TRUNCATED);
    }
    out
}

pub(crate) fn item(mut item: CoordinatorChatItem) -> CoordinatorChatItem {
    let mut limit = TEXT_CHARS;
    match &mut item.kind {
        CoordinatorChatItemKind::Message(message) if message.role != CoordinatorChatMessageRole::Coordinator => {
            limit = PROMPT_CHARS;
        }
        CoordinatorChatItemKind::Notice(notice) if notice.notice_kind == CoordinatorChatNoticeKind::SessionStarted => {
            notice.text = "Worker session started".to_owned();
        }
        _ => {}
    }
    // Walking the JSON covers every field of every kind, including new ones.
    if let Ok(mut value) = serde_json::to_value(&item.kind) {
        walk(&mut value, limit);
        item.kind = serde_json::from_value(value).unwrap_or(CoordinatorChatItemKind::Unknown);
    }
    item
}

pub(crate) fn state(state: CoordinatorChatConnectionState) -> CoordinatorChatConnectionState {
    let Ok(mut value) = serde_json::to_value(&state) else {
        return CoordinatorChatConnectionState::default();
    };
    walk(&mut value, STATE_CHARS);
    serde_json::from_value(value).unwrap_or_default()
}

fn walk(value: &mut Value, limit: usize) {
    match value {
        Value::String(string) => *string = text(string, limit),
        Value::Array(values) => values.iter_mut().for_each(|value| walk(value, limit)),
        Value::Object(map) => map.values_mut().for_each(|value| walk(value, limit)),
        _ => {}
    }
}
