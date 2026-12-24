use boss_acp_client::schema::RequestId;
use boss_agent_host::journal::{Direction, WireRecord};
use serde_json::json;

use crate::intent::{IntentRecord, IntentRecordKind};
use crate::queue::PromptOrigin;
use crate::redact::CredentialRedactor;
use crate::reducer::ConversationReducer;

fn record(seq: u64, dir: Direction, payload: serde_json::Value) -> WireRecord {
    WireRecord {
        seq,
        ts_ms: 1_795_000_000_000 + seq,
        dir,
        line: payload.to_string(),
        invalid: None,
    }
}

fn chunk(seq: u64, text: &str) -> WireRecord {
    record(
        seq,
        Direction::FromAgent,
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":text}}}}),
    )
}

#[test]
fn last_operator_seq_ignores_engine_control_turns() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::none());
    assert_eq!(reducer.last_operator_seq(), 0);

    let apply_turn = |reducer: &mut ConversationReducer,
                      intent_seq: u64,
                      intent_id: u64,
                      origin: PromptOrigin,
                      text: &str,
                      request_id: u64| {
        reducer.apply_intent_record(&IntentRecord {
            seq: intent_seq,
            ts_ms: 1_795_000_000_000 + intent_seq,
            kind: IntentRecordKind::Queued {
                message_id: None,
                intent_id,
                origin,
                text: text.to_owned(),
                client_message_id: (origin == PromptOrigin::Operator).then(|| format!("cm-{intent_id}")),
                images: Vec::new(),
                thread_filter: None,
                queue_only: false,
            },
        });
        reducer.apply_intent_record(&IntentRecord {
            seq: intent_seq + 1,
            ts_ms: 1_795_000_000_001 + intent_seq,
            kind: IntentRecordKind::Sent {
                intent_id,
                request_id: RequestId::Number(request_id as i64),
            },
        });
        reducer.apply_record(&record(
            request_id,
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":request_id,"method":"session/prompt","params":{"sessionId":"s","prompt":[]}}),
        ));
        reducer.apply_record(&chunk(request_id + 1, "ok"));
        reducer.apply_record(&record(
            request_id + 2,
            Direction::FromAgent,
            json!({"jsonrpc":"2.0","id":request_id,"result":{"stopReason":"end_turn"}}),
        ));
    };

    apply_turn(&mut reducer, 1, 1, PromptOrigin::Engine, "write your handoff", 1);
    assert_eq!(
        reducer.last_operator_seq(),
        0,
        "engine prompts must not count as operator activity"
    );

    apply_turn(&mut reducer, 3, 2, PromptOrigin::Operator, "hello", 10);
    let operator_seq = reducer.last_operator_seq();
    assert!(
        operator_seq > 0,
        "a completed operator turn must advance last_operator_seq"
    );

    apply_turn(
        &mut reducer,
        5,
        3,
        PromptOrigin::Engine,
        "Boss is about to stop this idle secondary coordinator.",
        20,
    );
    assert_eq!(
        reducer.last_operator_seq(),
        operator_seq,
        "an idle-reap engine prompt must leave last_operator_seq unchanged"
    );
}
