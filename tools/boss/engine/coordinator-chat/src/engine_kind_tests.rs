use boss_acp_client::schema::RequestId;
use boss_agent_host::journal::{Direction, WireRecord};
use boss_protocol::{CoordinatorChatEngineMessageKind, CoordinatorChatItemKind, CoordinatorChatMessageRole};
use serde_json::json;

use crate::intent::{IntentRecord, IntentRecordKind};
use crate::queue::PromptOrigin;
use crate::redact::CredentialRedactor;
use crate::reducer::ConversationReducer;

fn intent(seq: u64, kind: IntentRecordKind) -> IntentRecord {
    IntentRecord {
        seq,
        ts_ms: 1_795_720_000_000 + seq,
        kind,
    }
}

fn queued(
    seq: u64,
    intent_id: u64,
    origin: PromptOrigin,
    text: &str,
    engine_kind: Option<CoordinatorChatEngineMessageKind>,
) -> IntentRecord {
    intent(
        seq,
        IntentRecordKind::Queued {
            intent_id,
            origin,
            text: text.to_owned(),
            client_message_id: None,
            images: Vec::new(),
            engine_kind,
        },
    )
}

fn sent(seq: u64, intent_id: u64, id: i64) -> IntentRecord {
    intent(
        seq,
        IntentRecordKind::Sent {
            intent_id,
            request_id: RequestId::Number(id),
        },
    )
}

fn wire(seq: u64, dir: Direction, payload: serde_json::Value) -> WireRecord {
    WireRecord {
        seq,
        ts_ms: 1_795_720_000_000 + seq * 10,
        dir,
        line: payload.to_string(),
        invalid: None,
    }
}

fn prompt_wire(seq: u64, id: i64) -> WireRecord {
    wire(
        seq,
        Direction::ToAgent,
        json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}}),
    )
}

#[test]
fn engine_kind_is_recorded_from_the_intent_not_from_message_text() {
    let marker = "[Boss handoff authorization id=abc] do the thing";
    let auth = Some(CoordinatorChatEngineMessageKind::HandoffAuthorization);
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    for record in [
        queued(1, 1, PromptOrigin::Engine, marker, auth),
        sent(2, 1, 1),
        queued(3, 2, PromptOrigin::Operator, marker, None),
        sent(4, 2, 2),
    ] {
        reducer.apply_intent_record(&record);
    }
    reducer.apply_record(&prompt_wire(1, 1));
    reducer.apply_record(&wire(
        2,
        Direction::FromAgent,
        json!({"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}),
    ));
    reducer.apply_record(&prompt_wire(3, 2));

    let messages: Vec<_> = reducer
        .items()
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::Message(message) => Some((message.role, message.engine_kind)),
            _ => None,
        })
        .collect();
    assert_eq!(
        messages,
        [
            (CoordinatorChatMessageRole::Engine, auth),
            (CoordinatorChatMessageRole::Operator, None),
        ]
    );
}
