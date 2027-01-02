//! Wire probes represent older and newer peers, not parallel schema inventories.
use boss_protocol_client::{negotiate::handshake, v1};
use prost::Message;

#[derive(Clone, PartialEq, Message)]
struct FutureField {
    #[prost(string, tag = "100")]
    value: String,
}

fn future_bytes<M: Message>(message: &M) -> Vec<u8> {
    let mut bytes = message.encode_to_vec();
    FutureField { value: "future".into() }.encode(&mut bytes).unwrap();
    bytes
}

#[test]
fn newer_request_fields_are_ignored_and_older_omissions_default() {
    let request = v1::SendMessageRequest {
        instance_id: "main".into(),
        client_message_id: "retry-key".into(),
        text: "hello".into(),
        ..Default::default()
    };
    let decoded = v1::SendMessageRequest::decode(future_bytes(&request).as_slice()).unwrap();
    assert_eq!(decoded, request);
    assert!(decoded.images.is_empty());
    assert_eq!(
        v1::WatchConversationRequest::decode(&b"\x0a\x04main"[..])
            .unwrap()
            .resume_cursor,
        None
    );
}

#[test]
fn unknown_enum_values_and_item_variants_leave_readable_envelopes() {
    let state = v1::ConversationState {
        phase: 1234,
        ..Default::default()
    };
    let decoded = v1::ConversationState::decode(state.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.phase, 1234);
    assert!(v1::ConversationPhase::try_from(decoded.phase).is_err());

    let envelope = v1::ChatItem {
        id: "item".into(),
        seq: 4,
        updated_seq: 7,
        ..Default::default()
    };
    // A future oneof variant is a length-delimited field unknown to this peer.
    let bytes = future_bytes(&envelope);
    let old = v1::ChatItem::decode(bytes.as_slice()).unwrap();
    assert_eq!(old, envelope);
    assert!(old.body.is_none()); // Caller renders an unsupported activity row.
    assert_eq!(FutureField::decode(bytes.as_slice()).unwrap().value, "future");
    // Prost does not preserve unknown fields when re-encoding; retain original
    // bytes if they must later be consumed by a newer peer.
}

#[test]
fn old_reader_can_read_new_writer_and_new_reader_can_read_old_writer() {
    #[derive(Clone, PartialEq, Message)]
    struct OldCursor {
        #[prost(string, tag = "1")]
        epoch_id: String,
    }
    let new = v1::Cursor {
        epoch_id: "generation".into(),
        seq: u64::MAX,
    };
    let old = OldCursor::decode(new.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.epoch_id, new.epoch_id);
    let current = v1::Cursor::decode(old.encode_to_vec().as_slice()).unwrap();
    assert_eq!(current.epoch_id, new.epoch_id);
    assert_eq!(current.seq, 0);
}

#[test]
fn absent_and_present_zero_timestamps_remain_distinct() {
    for revoked_at_ms in [None, Some(0), Some(123)] {
        let device = v1::PairedDevice {
            revoked_at_ms,
            ..Default::default()
        };
        let decoded = v1::PairedDevice::decode(device.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.revoked_at_ms, revoked_at_ms);
    }
}

fn request(min_wire_epoch: u32, max_wire_epoch: u32) -> v1::HandshakeRequest {
    v1::HandshakeRequest {
        min_wire_epoch,
        max_wire_epoch,
        client_platform: "ios".into(),
        client_version: "old-build".into(),
        client_capabilities: vec!["future-feature/7".into()],
    }
}

#[test]
fn additive_skew_negotiates_epoch_and_advertises_actual_server_capabilities() {
    let server = vec!["chat-images/1".into()];
    for (min, max) in [(1, 1), (1, 9)] {
        let wire = future_bytes(&request(min, max));
        let peer = v1::HandshakeRequest::decode(wire.as_slice()).unwrap();
        let response = handshake(&peer, "new-build", &server).unwrap();
        let Some(v1::handshake_response::Outcome::Accepted(accepted)) = response.outcome else {
            panic!("additive peer must connect")
        };
        assert_eq!(accepted.wire_epoch, 1);
        assert_eq!(accepted.server_capabilities, server);
    }
}

#[test]
fn incompatible_epochs_receive_a_frozen_readable_upgrade_response() {
    let mut future = request(2, 3);
    future.client_platform.clear(); // Version-specific checks must not hide the rejection.
    let response = handshake(&future, "engine-build", &[]).unwrap();
    let decoded = v1::HandshakeResponse::decode(response.encode_to_vec().as_slice()).unwrap();
    let Some(v1::handshake_response::Outcome::Rejected(rejection)) = decoded.outcome else {
        panic!("incompatible peer must be rejected")
    };
    assert_eq!((rejection.min_supported_epoch, rejection.max_supported_epoch), (1, 1));
    assert!(rejection.upgrade_message.contains("2..=3"));
    assert_eq!(rejection.engine_version, "engine-build");
}

#[test]
fn malformed_epoch_ranges_cannot_negotiate() {
    for (min, max) in [(0, 0), (0, 1), (3, 2)] {
        assert!(handshake(&request(min, max), "engine", &[]).is_err());
    }
}

#[test]
fn pre_document_app_reads_brief_and_review_guide_from_new_work_item() {
    // A frozen wire probe for the fields the older app actually displays.
    #[derive(Clone, PartialEq, Message)]
    struct OldWorkItem {
        #[prost(string, tag = "1")]
        work_item_id: String,
        #[prost(string, tag = "5")]
        description_markdown: String,
        #[prost(message, optional, tag = "9")]
        review_guide: Option<v1::ReviewGuideSummary>,
    }
    let guide = v1::ReviewGuideSummary {
        state: v1::ReviewGuideState::Ready.into(),
        readable_version_id: Some("reviewed-version".into()),
        current: true,
    };
    let new = v1::WorkItem {
        work_item_id: "item-1".into(),
        description_markdown: "# Original brief".into(),
        review_guide: Some(guide.clone()),
        document: Some(v1::WorkItemDocument {
            path: "docs/design.md".into(),
        }),
        review_guide_absence_reason: Some("No guide: doc-only PR".into()),
        ..Default::default()
    };

    let old = OldWorkItem::decode(new.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.work_item_id, "item-1");
    assert_eq!(old.description_markdown, "# Original brief");
    assert_eq!(old.review_guide, Some(guide));
}

#[test]
fn pre_runbook_app_ignores_runbook_summary_on_card_and_work_item() {
    #[derive(Clone, PartialEq, Message)]
    struct OldCard {
        #[prost(string, tag = "1")]
        root_id: String,
        #[prost(bool, tag = "15")]
        human_driven: bool,
        #[prost(string, optional, tag = "16")]
        human_task_sort_key: Option<String>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldWorkItem {
        #[prost(string, tag = "1")]
        work_item_id: String,
        #[prost(string, optional, tag = "13")]
        review_guide_absence_reason: Option<String>,
    }
    let summary = v1::RunbookSummary {
        checked_steps: 4,
        total_steps: 8,
        owner_actionable_steps: 1,
        agent_running_steps: 1,
        awaiting_approval_steps: 1,
        next_step_label: "S5: Buildkite secrets".into(),
        unverifiable_done_steps: 0,
        regressed_steps: 0,
        can_complete: false,
    };
    let card = v1::NavigatorCard {
        root_id: "task-1".into(),
        human_driven: true,
        human_task_sort_key: Some("2|1".into()),
        runbook: Some(summary.clone()),
        ..Default::default()
    };
    let old_card = OldCard::decode(card.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old_card.root_id, "task-1");
    assert!(old_card.human_driven);
    assert_eq!(old_card.human_task_sort_key.as_deref(), Some("2|1"));

    let item = v1::WorkItem {
        work_item_id: "task-1".into(),
        review_guide_absence_reason: Some("human task".into()),
        runbook: Some(summary),
        ..Default::default()
    };
    let old_item = OldWorkItem::decode(item.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old_item.work_item_id, "task-1");
    assert_eq!(old_item.review_guide_absence_reason.as_deref(), Some("human task"));
}
