//! Wire-contract tests for the coordinator-chat request, result, and topic
//! payload. Pins the snake_case tags and field names the app will decode.

use super::*;
use crate::{
    CoordinatorChatConnectionPhase, CoordinatorChatConnectionState, CoordinatorChatInProgressMessage,
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageDelta, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole,
};

fn sample_item() -> CoordinatorChatItem {
    CoordinatorChatItem {
        id: "item-1".into(),
        seq: 1,
        updated_seq: 1,
        ts_ms: 1_795_000_000_001,
        kind: CoordinatorChatItemKind::Message(CoordinatorChatMessageItem {
            images: Vec::new(),
            role: CoordinatorChatMessageRole::Operator,
            text: "hello".into(),
            client_message_id: Some("c1".into()),
            message_id: None,
            sender: None,
            hidden_from_chat: false,
        }),
    }
}

fn request_json(operation: CoordinatorChatOperation) -> serde_json::Value {
    serde_json::to_value(FrontendRequest::CoordinatorChat { operation }).unwrap()
}

#[test]
fn send_cancel_answer_and_fetch_round_trip() {
    let send = request_json(CoordinatorChatOperation::Send {
        text: "hi".into(),
        client_message_id: "c1".into(),
        attachments: vec![CoordinatorChatSendAttachment {
            path: "/tmp/shot.png".into(),
        }],
    });
    assert_eq!(
        send,
        serde_json::json!({
            "type": "coordinator_chat",
            "op": "send",
            "text": "hi",
            "client_message_id": "c1",
            "attachments": [{"path": "/tmp/shot.png"}],
        })
    );
    assert!(matches!(
        serde_json::from_value::<FrontendRequest>(send).unwrap(),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send { client_message_id, .. },
        } if client_message_id == "c1"
    ));

    let send_no_attachments = request_json(CoordinatorChatOperation::Send {
        text: "hi".into(),
        client_message_id: "c1".into(),
        attachments: vec![],
    });
    assert!(send_no_attachments.get("attachments").is_none());

    let cancel = request_json(CoordinatorChatOperation::Cancel);
    assert_eq!(cancel, serde_json::json!({"type": "coordinator_chat", "op": "cancel"}));
    assert!(matches!(
        serde_json::from_value::<FrontendRequest>(cancel).unwrap(),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Cancel,
        }
    ));

    let answer = request_json(CoordinatorChatOperation::AnswerPermission {
        request_id: "0".into(),
        option_id: "allow-once".into(),
    });
    assert_eq!(
        answer,
        serde_json::json!({
            "type": "coordinator_chat",
            "op": "answer_permission",
            "request_id": "0",
            "option_id": "allow-once",
        })
    );

    let fetch = request_json(CoordinatorChatOperation::Fetch { after_seq: 12 });
    assert_eq!(
        fetch,
        serde_json::json!({
            "type": "coordinator_chat",
            "op": "fetch",
            "after_seq": 12,
        })
    );
    assert!(matches!(
        serde_json::from_value::<FrontendRequest>(fetch).unwrap(),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Fetch { after_seq: 12 },
        }
    ));
}

#[test]
fn result_backend_not_running_wire_shape_is_pinned() {
    let event = FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::BackendNotRunning {
            reason: "the chat backend is not running".into(),
        },
    };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "coordinator_chat_result",
            "outcome": {
                "type": "backend_not_running",
                "reason": "the chat backend is not running",
            },
        })
    );
    assert!(matches!(
        serde_json::from_value::<FrontendEvent>(value).unwrap(),
        FrontendEvent::CoordinatorChatResult {
            outcome: CoordinatorChatOutcome::BackendNotRunning { .. },
        }
    ));
}

#[test]
fn result_fetch_and_sent_round_trip() {
    let fetch = FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::Fetch(Box::new(CoordinatorChatFetchOutcome {
            generation: "gen_1".into(),
            items: vec![sample_item()],
            last_seq: 1,
            state: CoordinatorChatConnectionState::default(),
            in_progress: Some(CoordinatorChatInProgressMessage {
                item_id: "item-2".into(),
                started_seq: 2,
                updated_seq: 2,
                role: CoordinatorChatMessageRole::Coordinator,
                text: "partial".into(),
            }),
        })),
    };
    let value = serde_json::to_value(&fetch).unwrap();
    assert_eq!(value["type"], "coordinator_chat_result");
    assert_eq!(value["outcome"]["type"], "fetch");
    assert_eq!(value["outcome"]["generation"], "gen_1");
    assert_eq!(value["outcome"]["last_seq"], 1);
    assert_eq!(value["outcome"]["items"][0]["id"], "item-1");
    let decoded: FrontendEvent = serde_json::from_value(value).unwrap();
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::to_value(&fetch).unwrap()
    );

    let sent = serde_json::to_value(FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::Sent {
            client_message_id: "c1".into(),
        },
    })
    .unwrap();
    assert_eq!(sent["outcome"]["type"], "sent");
    assert_eq!(sent["outcome"]["client_message_id"], "c1");
}

#[test]
fn topic_update_item_delta_and_state_round_trip() {
    let item = TopicEventPayload::CoordinatorChat {
        generation: "gen_1".into(),
        update: CoordinatorChatTopicUpdate::Item { item: sample_item() },
    };
    let value = serde_json::to_value(&item).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "coordinator_chat",
            "generation": "gen_1",
            "update": {
                "type": "item",
                "item": {
                    "id": "item-1",
                    "seq": 1,
                    "updated_seq": 1,
                    "ts_ms": 1_795_000_000_001u64,
                    "kind": {
                        "type": "message",
                        "role": "operator",
                        "text": "hello",
                        "client_message_id": "c1",
                    },
                },
            },
        })
    );

    let delta = TopicEventPayload::CoordinatorChat {
        generation: "gen_1".into(),
        update: CoordinatorChatTopicUpdate::Delta {
            delta: CoordinatorChatMessageDelta {
                item_id: "item-2".into(),
                seq: 4,
                offset: 3,
                text: "lo".into(),
            },
        },
    };
    let value = serde_json::to_value(&delta).unwrap();
    assert_eq!(value["update"]["type"], "delta");
    assert_eq!(value["update"]["delta"]["offset"], 3);

    let state = TopicEventPayload::CoordinatorChat {
        generation: "gen_1".into(),
        update: CoordinatorChatTopicUpdate::State {
            state: CoordinatorChatConnectionState::builder()
                .phase(CoordinatorChatConnectionPhase::Failed {
                    reason: "the chat backend could not start".into(),
                })
                .build(),
        },
    };
    let value = serde_json::to_value(&state).unwrap();
    assert_eq!(value["type"], "coordinator_chat");
    assert_eq!(value["generation"], "gen_1");
    assert_eq!(value["update"]["type"], "state");
    assert_eq!(value["update"]["state"]["phase"]["phase"], "failed");
    assert_eq!(
        value["update"]["state"]["phase"]["reason"],
        "the chat backend could not start"
    );
    assert!(matches!(
        serde_json::from_value::<TopicEventPayload>(value).unwrap(),
        TopicEventPayload::CoordinatorChat {
            update: CoordinatorChatTopicUpdate::State { state },
            ..
        } if matches!(
            state.phase,
            CoordinatorChatConnectionPhase::Failed { ref reason }
                if reason == "the chat backend could not start"
        )
    ));
}

#[test]
fn cancelled_omits_empty_drafts_on_the_wire() {
    let value = serde_json::to_value(CoordinatorChatOutcome::cancelled(std::iter::empty())).unwrap();
    assert_eq!(value, serde_json::json!({"type": "cancelled"}));
}

#[test]
fn cancelled_without_drafts_field_decodes_as_empty() {
    let decoded: CoordinatorChatOutcome = serde_json::from_str(r#"{"type":"cancelled"}"#).unwrap();
    assert_eq!(
        decoded,
        CoordinatorChatOutcome::Cancelled {
            returned_to_composer: Vec::new(),
        }
    );
}

#[test]
fn cancelled_carries_returned_drafts() {
    let outcome = CoordinatorChatOutcome::cancelled([(Some("cm-1".to_owned()), "queued".to_owned())]);
    let value = serde_json::to_value(&outcome).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "cancelled",
            "returned_to_composer": [{"client_message_id": "cm-1", "text": "queued"}],
        })
    );
    let round_tripped: CoordinatorChatOutcome = serde_json::from_value(value).unwrap();
    assert_eq!(round_tripped, outcome);
}

#[test]
fn image_messages_and_returned_drafts_remain_backwards_compatible() {
    let old = serde_json::json!({"role": "operator", "text": "hello"});
    let mut message: CoordinatorChatMessageItem = serde_json::from_value(old.clone()).unwrap();
    assert!(message.images.is_empty());
    assert_eq!(serde_json::to_value(&message).unwrap(), old);
    let image = crate::CoordinatorChatMessageImage::builder()
        .path("images/1-0.image")
        .mime_type("image/png")
        .byte_len(123)
        .pixel_width(2880)
        .pixel_height(1800)
        .build();
    message.images.push(image.clone());
    let encoded = serde_json::to_value(&message).unwrap();
    assert_eq!(
        serde_json::from_value::<CoordinatorChatMessageItem>(encoded).unwrap(),
        message
    );
    let draft: crate::CoordinatorChatReturnedDraft = serde_json::from_value(serde_json::json!({"text":""})).unwrap();
    assert!(draft.images.is_empty());
    let draft = crate::CoordinatorChatReturnedDraft {
        images: vec![image],
        ..draft
    };
    assert_eq!(
        serde_json::from_value::<crate::CoordinatorChatReturnedDraft>(serde_json::to_value(&draft).unwrap()).unwrap(),
        draft
    );
}

#[test]
fn attachment_rejections_have_typed_chip_indices() {
    use crate::{CoordinatorChatAttachmentRejection, CoordinatorChatAttachmentRejectionReason as Reason};
    for reason in [
        Reason::TooManyAttachments { max_attachments: 8 },
        Reason::TotalTooLarge { max_bytes: 15_000_000 },
        Reason::FileAccess,
        Reason::NotRegularFile,
        Reason::UnsupportedFormat,
        Reason::TooLarge { max_bytes: 100 },
        Reason::InvalidDimensions { max_dimension: 100 },
    ] {
        let outcome = crate::CoordinatorChatOutcome::AttachmentsRejected {
            client_message_id: "retry-me".into(),
            rejections: vec![CoordinatorChatAttachmentRejection {
                attachment_index: 2,
                reason,
            }],
        };
        let value = serde_json::to_value(&outcome).unwrap();
        assert_eq!(value["type"], "attachments_rejected");
        assert_eq!(value["rejections"][0]["attachment_index"], 2);
        assert_eq!(
            serde_json::from_value::<crate::CoordinatorChatOutcome>(value).unwrap(),
            outcome
        );
    }
}

#[test]
fn fetch_history_request_round_trips_without_thread_fields() {
    let request = request_json(CoordinatorChatOperation::FetchHistory {
        before_cursor: Some("1795000000000:gen:g1:msg-1".into()),
        product_id: Some("prod-1".into()),
        limit: 50,
    });
    assert_eq!(
        request,
        serde_json::json!({
            "type": "coordinator_chat",
            "op": "fetch_history",
            "before_cursor": "1795000000000:gen:g1:msg-1",
            "product_id": "prod-1",
            "limit": 50,
        })
    );
    assert!(matches!(
        serde_json::from_value::<FrontendRequest>(request).unwrap(),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::FetchHistory { before_cursor, product_id, limit },
        } if before_cursor.as_deref() == Some("1795000000000:gen:g1:msg-1")
            && product_id.as_deref() == Some("prod-1")
            && limit == 50
    ));

    // Optional fields may be omitted entirely.
    let bare = request_json(CoordinatorChatOperation::FetchHistory {
        before_cursor: None,
        product_id: None,
        limit: 0,
    });
    assert_eq!(
        bare,
        serde_json::json!({"type": "coordinator_chat", "op": "fetch_history", "limit": 0})
    );
    assert!(matches!(
        serde_json::from_value::<FrontendRequest>(bare).unwrap(),
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::FetchHistory {
                before_cursor: None,
                product_id: None,
                limit: 0
            },
        }
    ));
}

#[test]
fn history_outcome_carries_items_and_session_dividers_without_thread_fields() {
    let item = sample_item();
    let outcome = CoordinatorChatOutcome::History(Box::new(
        crate::CoordinatorChatHistoryPage::builder()
            .items(vec![
                crate::CoordinatorChatHistoricalItem::builder()
                    .item_uid("gen:g1:item-1")
                    .session_id("gen:g1")
                    .turn_uid("gen:g1:turn:0")
                    .item(item.clone())
                    .build(),
            ])
            .session_dividers(vec![
                crate::CoordinatorChatSessionDivider::builder()
                    .session_id("gen:g1")
                    .source_kind("chat_generation")
                    .driver("claude")
                    .started_at_ms(1_795_000_000_001)
                    .build(),
            ])
            .next_cursor("1795000000000:gen:g1:item-1")
            .build(),
    ));
    let event = FrontendEvent::CoordinatorChatResult { outcome };
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value["outcome"]["type"], "history");
    let page = &value["outcome"];
    assert_eq!(page["items"][0]["item_uid"], "gen:g1:item-1");
    assert_eq!(page["items"][0]["turn_uid"], "gen:g1:turn:0");
    assert_eq!(page["items"][0]["id"], "item-1");
    assert_eq!(page["session_dividers"][0]["session_id"], "gen:g1");
    assert_eq!(page["next_cursor"], "1795000000000:gen:g1:item-1");
    // Thread fields are reserved for the thread-storage slice.
    assert!(page.get("thread_id").is_none());
    assert!(page.get("item_threads").is_none());
    assert!(page["items"][0].get("thread_id").is_none());
    assert!(page["items"][0].get("item_threads").is_none());

    let decoded: FrontendEvent = serde_json::from_value(value).unwrap();
    let FrontendEvent::CoordinatorChatResult {
        outcome: CoordinatorChatOutcome::History(page),
    } = decoded
    else {
        panic!("expected history outcome");
    };
    assert_eq!(page.items[0].item, item);
    assert_eq!(page.session_dividers[0].source_kind, "chat_generation");
}
