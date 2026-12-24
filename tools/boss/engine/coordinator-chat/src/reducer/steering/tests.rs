use super::*;
use crate::queue::PromptOrigin;
use serde_json::json;

struct Scenario {
    reducer: ConversationReducer,
    wire: Vec<WireRecord>,
    intents: Vec<IntentRecord>,
}

impl Scenario {
    fn new() -> Self {
        let mut scenario = Self {
            reducer: ConversationReducer::new(CredentialRedactor::none()),
            wire: vec![],
            intents: vec![],
        };
        scenario.wire(Direction::ToAgent, json!({"id":1,"method":"initialize","params":{}}));
        scenario.wire(
            Direction::FromAgent,
            json!({"id":1,"result":{
                "agentInfo":{"name":"codex-acp"},"_meta":{"steering":{"acknowledgedInput":true}}
            }}),
        );
        scenario.wire(Direction::ToAgent, json!({"id":2,"method":"session/new","params":{}}));
        scenario.wire(Direction::FromAgent, json!({"id":2,"result":{"sessionId":"root"}}));
        scenario.queue(1, PromptOrigin::Operator);
        scenario.intent(IntentRecordKind::Sent {
            intent_id: 1,
            request_id: RequestId::Number(3),
        });
        scenario.wire(
            Direction::ToAgent,
            json!({"id":3,"method":"session/prompt","params":{"sessionId":"root","prompt":[]}}),
        );
        scenario.turn("activeTurnId", "turn-a");
        scenario
    }

    fn intent(&mut self, kind: IntentRecordKind) {
        let record = IntentRecord {
            seq: self.intents.len() as u64 + 1,
            ts_ms: 0,
            kind,
        };
        self.reducer.apply_intent_record(&record);
        self.intents.push(record);
    }

    fn queue(&mut self, id: u64, origin: PromptOrigin) {
        self.intent(IntentRecordKind::Queued {
            message_id: None,
            intent_id: id,
            origin,
            text: format!("input {id}"),
            client_message_id: Some(format!("client-{id}")),
            images: vec![],
            thread_filter: None,
            queue_only: false,
        });
    }

    fn wire(&mut self, dir: Direction, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        let record = WireRecord {
            seq: self.wire.len() as u64 + 1,
            ts_ms: 0,
            dir,
            line: message.to_string(),
            invalid: None,
        };
        self.reducer.apply_record(&record);
        self.wire.push(record);
    }

    fn turn(&mut self, field: &str, id: &str) {
        self.wire(
            Direction::FromAgent,
            json!({"method":"session/update","params":{"sessionId":"root",
            "update":{"sessionUpdate":"session_info_update","_meta":{"codex":{field:id}}}}}),
        );
    }

    fn steer(&mut self, id: u64, request: i64) {
        self.intent(IntentRecordKind::Steering {
            intent_id: id,
            request_id: RequestId::Number(request),
            turn_id: "turn-a".into(),
        });
        self.wire(
            Direction::ToAgent,
            json!({"id":request,"method":"_session/steering","params":{}}),
        );
    }

    fn assert_replay(&self) {
        let replay = replay_with_intent_log(
            &self.wire,
            &self.intents,
            CredentialRedactor::none(),
            DEFAULT_TOOL_TEXT_LIMIT,
        );
        assert_eq!(replay.items(), self.reducer.items());
        assert_eq!(replay.queue(), self.reducer.queue());
        assert_eq!(replay.state(), self.reducer.state());
    }
}

#[test]
fn receipt_does_not_replace_the_active_prompt_and_full_replay_never_resends_input() {
    let mut scenario = Scenario::new();
    scenario.queue(2, PromptOrigin::Operator);
    scenario.queue(3, PromptOrigin::Operator);
    assert_eq!(scenario.reducer.steering_candidate().unwrap().0.intent_id, 2);
    scenario.steer(2, 4);
    assert!(scenario.reducer.steering_candidate().is_none());
    assert!(
        !scenario.reducer.items().iter().any(|item| matches!(&item.kind,
        CoordinatorChatItemKind::Message(message) if message.client_message_id.as_deref() == Some("client-2"))),
        "a wire write is not a receipt"
    );
    scenario.wire(
        Direction::FromAgent,
        json!({"id":4,"result":{"outcome":"injected","turnId":"turn-a"}}),
    );
    assert_eq!(
        scenario.reducer.queue().in_flight().unwrap().request_id,
        RequestId::Number(3)
    );
    assert_eq!(scenario.reducer.steering_candidate().unwrap().0.intent_id, 3);
    scenario.steer(3, 5);
    // The original turn can finish before its last insertion acknowledgement arrives.
    scenario.turn("completedTurnId", "turn-a");
    scenario.wire(Direction::FromAgent, json!({"id":3,"result":{"stopReason":"end_turn"}}));
    assert!(scenario.reducer.queue().is_busy());
    scenario.wire(
        Direction::FromAgent,
        json!({"id":5,"result":{"outcome":"injected","turnId":"turn-a"}}),
    );
    assert!(!scenario.reducer.queue().is_busy());
    assert!(scenario.reducer.queue().queued().is_empty());
    scenario.assert_replay();
}

#[test]
fn rejection_keeps_fifo_and_a_later_normal_dispatch_replays_once() {
    let mut scenario = Scenario::new();
    scenario.queue(2, PromptOrigin::Operator);
    scenario.queue(3, PromptOrigin::Operator);
    scenario.steer(2, 4);
    scenario.wire(
        Direction::FromAgent,
        json!({"id":4,"result":{"outcome":"promptRequired"}}),
    );
    assert!(
        scenario.reducer.steering_candidate().is_none(),
        "do not retry or overtake a rejected input on the same turn"
    );
    scenario.wire(Direction::FromAgent, json!({"id":3,"result":{"stopReason":"end_turn"}}));
    scenario.intent(IntentRecordKind::Sent {
        intent_id: 2,
        request_id: RequestId::Number(5),
    });
    scenario.wire(
        Direction::ToAgent,
        json!({"id":5,"method":"session/prompt","params":{}}),
    );
    scenario.wire(Direction::FromAgent, json!({"id":5,"result":{"stopReason":"end_turn"}}));
    scenario.assert_replay();
    assert_eq!(scenario.reducer.queue().peek_next_dispatchable().unwrap().intent_id, 3);
}

#[test]
fn an_unwritten_attempt_is_recovered_but_a_written_unacknowledged_attempt_is_never_replayed() {
    let mut scenario = Scenario::new();
    scenario.queue(2, PromptOrigin::Operator);
    scenario.intent(IntentRecordKind::Steering {
        intent_id: 2,
        request_id: RequestId::Number(4),
        turn_id: "turn-a".into(),
    });
    assert!(scenario.reducer.steering_candidate().is_none());
    scenario.reducer.reconcile_unsent_dispatches();
    assert!(scenario.reducer.steering_candidate().is_some());
    scenario.steer(2, 5);
    scenario.reducer.reconcile_unsent_dispatches();
    assert!(scenario.reducer.steering_candidate().is_none());
    scenario.assert_replay();
}

#[test]
fn a_wrong_turn_receipt_is_visible_as_uncertain_and_does_not_cancel_or_resend_work() {
    let mut scenario = Scenario::new();
    scenario.queue(2, PromptOrigin::Operator);
    scenario.queue(3, PromptOrigin::Operator);
    scenario.steer(2, 4);
    scenario.wire(
        Direction::FromAgent,
        json!({"id":4,"result":{"outcome":"injected","turnId":"wrong"}}),
    );
    assert!(scenario.reducer.has_uncertain_steering());
    assert_eq!(scenario.reducer.state().phase, CoordinatorChatConnectionPhase::Working);
    assert!(!scenario.reducer.queue().cancel_requested());
    assert!(!scenario.reducer.items().iter().any(|item| matches!(&item.kind, CoordinatorChatItemKind::Message(m) if m.client_message_id.as_deref()==Some("client-2"))));
    scenario.wire(Direction::FromAgent, json!({"id":3,"result":{"stopReason":"end_turn"}}));
    assert!(!scenario.reducer.has_uncertain_steering());
    assert!(!scenario.reducer.queue().has_pending_steering());
    // Uncertain message 2 is never resent, while queued message 3 dispatches normally.
    assert_eq!(scenario.reducer.queue().peek_next_dispatchable().unwrap().intent_id, 3);
    scenario.assert_replay();
}

#[test]
fn engine_prompts_keep_priority_and_stale_completion_does_not_erase_a_new_turn() {
    let mut scenario = Scenario::new();
    scenario.queue(2, PromptOrigin::Operator);
    scenario.queue(3, PromptOrigin::EngineControl);
    assert!(scenario.reducer.steering_candidate().is_none());
    scenario.turn("activeTurnId", "turn-b");
    scenario.turn("completedTurnId", "turn-a");
    assert_eq!(scenario.reducer.wire.steering.active_turn_id.as_deref(), Some("turn-b"));
}
