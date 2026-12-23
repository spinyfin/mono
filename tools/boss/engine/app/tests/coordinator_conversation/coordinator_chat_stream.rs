//! Replay ACP text and delivery signals through the app's outbound queue.

use super::*;
use boss_engine_coordinator_chat::{
    ConversationReducer, CredentialRedactor, Direction, IntentRecord, IntentRecordKind, PromptOrigin, WireRecord,
};
use boss_protocol::{CoordinatorChatConnectionPhase, CoordinatorChatItemKind, CoordinatorChatTopicUpdate};
use serde_json::{Value, json};

fn enqueue_update(queue: &mut SessionQueue, update: CoordinatorChatTopicUpdate) -> FrontendEventEnvelope {
    let envelope = FrontendEventEnvelope::push(FrontendEvent::TopicEvent {
        topic: boss_protocol::TOPIC_COORDINATOR_CHAT.to_owned(),
        revision: 1,
        origin_session_id: String::new(),
        origin_request_id: None,
        event: TopicEventPayload::CoordinatorChat {
            generation: "chat-generation".to_owned(),
            update,
        },
    });
    queue.enqueue(envelope.clone());
    envelope
}

fn replay(
    reducer: &mut ConversationReducer,
    queue: &mut SessionQueue,
    dir: Direction,
    line: Value,
) -> Vec<FrontendEventEnvelope> {
    let previous_state = reducer.state().clone();
    let delta = reducer.apply_record(&WireRecord {
        seq: reducer.last_wire_seq() + 1,
        ts_ms: 0,
        dir,
        line: line.to_string(),
        invalid: None,
    });
    let mut expected = Vec::new();
    for id in delta.upserted_item_ids {
        let item = reducer.items().iter().find(|item| item.id == id).unwrap().clone();
        expected.push(enqueue_update(queue, CoordinatorChatTopicUpdate::Item { item }));
    }
    if let Some(delta) = delta.message_delta {
        expected.push(enqueue_update(queue, CoordinatorChatTopicUpdate::Delta { delta }));
    }
    let mut comparable = reducer.state().clone();
    comparable.last_seq = previous_state.last_seq;
    if comparable != previous_state {
        expected.push(enqueue_update(
            queue,
            CoordinatorChatTopicUpdate::State {
                state: reducer.state().clone(),
            },
        ));
    }
    expected
}

fn update(payload: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": "chat-session", "update": payload,
    }})
}

fn chunk(text: &str) -> Value {
    update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}))
}

fn drain(queue: &mut SessionQueue) -> Vec<FrontendEventEnvelope> {
    std::iter::from_fn(|| queue.pop_front()).collect()
}

fn assert_delivered(queue: &mut SessionQueue, expected: Vec<FrontendEventEnvelope>) {
    assert_eq!(
        serde_json::to_value(drain(queue)).unwrap(),
        serde_json::to_value(expected).unwrap(),
        "chat events are ordered changes, not replaceable topic snapshots"
    );
}

#[test]
fn coordinator_chat_turn_bursts_preserve_delivery_text_and_the_next_turn() {
    let mut reducer = ConversationReducer::new(CredentialRedactor::new("test-generation-write-credential"));
    for record in boss_engine_coordinator_chat_mock_host::session_established_records("chat-session") {
        reducer.apply_record(&record);
    }
    let mut queue = SessionQueue::new();
    replay(
        &mut reducer,
        &mut queue,
        Direction::ToAgent,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {"sessionId": "chat-session"}}),
    );
    drain(&mut queue);

    // A message queued behind the current turn is delivered only when its
    // prompt is journalled; an Idle state cannot acknowledge it.
    reducer.apply_intent_record(&IntentRecord {
        seq: 1,
        ts_ms: 0,
        kind: IntentRecordKind::Queued {
            message_id: None,
            intent_id: 1,
            origin: PromptOrigin::Operator,
            text: "ok, hello new coordinator!".to_owned(),
            client_message_id: Some("client-1".to_owned()),
            images: Vec::new(),
            thread_filter: None,
            queue_only: false,
        },
    });
    let mut expected = replay(
        &mut reducer,
        &mut queue,
        Direction::FromAgent,
        json!({"jsonrpc": "2.0", "id": 3, "result": {"stopReason": "end_turn"}}),
    );
    reducer.apply_intent_record(&IntentRecord {
        seq: 2,
        ts_ms: 0,
        kind: IntentRecordKind::Sent {
            intent_id: 1,
            request_id: serde_json::from_value(json!(4)).unwrap(),
        },
    });
    expected.extend(replay(
        &mut reducer,
        &mut queue,
        Direction::ToAgent,
        json!({"jsonrpc": "2.0", "id": 4, "method": "session/prompt", "params": {"sessionId": "chat-session"}}),
    ));
    assert!(reducer.items().iter().any(|item| matches!(
        &item.kind, CoordinatorChatItemKind::Message(message)
            if message.client_message_id.as_deref() == Some("client-1")
    )));
    assert_delivered(&mut queue, expected);

    let prefix = "Want me to check whether it land";
    let suffix = "ed and which release includes both?";
    let expected = replay(&mut reducer, &mut queue, Direction::FromAgent, chunk(prefix));
    assert_delivered(&mut queue, expected);
    assert!(reducer.in_progress_message().is_some());

    // Hold the writer while the last chunk, redaction holdback, completed
    // message, turn boundary and Idle state arrive in the same burst.
    let mut expected = replay(&mut reducer, &mut queue, Direction::FromAgent, chunk(suffix));
    expected.extend(replay(
        &mut reducer,
        &mut queue,
        Direction::FromAgent,
        json!({"jsonrpc": "2.0", "id": 4, "result": {"stopReason": "end_turn"}}),
    ));
    assert!(reducer.in_progress_message().is_none());
    assert_eq!(reducer.state().phase, CoordinatorChatConnectionPhase::Idle);
    assert!(reducer.items().iter().any(|item| matches!(
        &item.kind, CoordinatorChatItemKind::Message(message) if message.text == format!("{prefix}{suffix}")
    )));
    assert_delivered(&mut queue, expected);

    // Tools can arrive on their own while a later short reply and its turn end
    // arrive together. Both its text delta and completed item must survive.
    let expected = replay(
        &mut reducer,
        &mut queue,
        Direction::ToAgent,
        json!({"jsonrpc": "2.0", "id": 5, "method": "session/prompt", "params": {"sessionId": "chat-session"}}),
    );
    assert_delivered(&mut queue, expected);
    let expected = replay(
        &mut reducer,
        &mut queue,
        Direction::FromAgent,
        update(
            json!({"sessionUpdate": "tool_call", "toolCallId": "tool-1", "title": "Check release", "status": "completed"}),
        ),
    );
    assert!(expected.iter().any(|envelope| matches!(
        &envelope.payload,
        FrontendEvent::TopicEvent {
            event: TopicEventPayload::CoordinatorChat { update: CoordinatorChatTopicUpdate::Item { item }, .. }, ..
        } if matches!(&item.kind, CoordinatorChatItemKind::ToolCall(_))
    )));
    assert_delivered(&mut queue, expected);
    let mut expected = replay(
        &mut reducer,
        &mut queue,
        Direction::FromAgent,
        chunk("Yes, both landed."),
    );
    assert_eq!(reducer.in_progress_message().unwrap().text, "Yes, both landed.");
    expected.extend(replay(
        &mut reducer,
        &mut queue,
        Direction::FromAgent,
        json!({"jsonrpc": "2.0", "id": 5, "result": {"stopReason": "end_turn"}}),
    ));
    assert!(reducer.items().iter().any(|item| matches!(
        &item.kind, CoordinatorChatItemKind::Message(message) if message.text == "Yes, both landed."
    )));
    assert_delivered(&mut queue, expected);
}

#[test]
fn chat_preserves_invalidation_coalescing_and_signals_overflow() {
    let mut queue = SessionQueue::new();
    for seq in 1..=MAX_SESSION_QUEUE {
        let state = boss_protocol::CoordinatorChatConnectionState {
            last_seq: seq as u64,
            ..Default::default()
        };
        enqueue_update(&mut queue, CoordinatorChatTopicUpdate::State { state });
    }
    assert_eq!(queue.items.len(), MAX_SESSION_QUEUE);
    assert_eq!(
        queue.enqueue(topic_envelope("work.products", 1)),
        EnqueueOutcome::Degraded
    );
    assert_eq!(
        queue.enqueue(topic_envelope("work.products", 2)),
        EnqueueOutcome::Coalesced
    );
    assert_eq!(queue.items.len(), MAX_SESSION_QUEUE);
    let delivered = drain(&mut queue);
    assert!(delivered.iter().any(|envelope| matches!(
        envelope.payload,
        FrontendEvent::TopicEvent {
            event: TopicEventPayload::ResyncRequired,
            ..
        }
    )));
    assert_eq!(delivered.last().unwrap().revision, Some(2));
}
