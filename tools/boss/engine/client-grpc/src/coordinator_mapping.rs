//! Map engine chat types onto `boss.client.v1` coordinator messages.

use boss_engine_coordinator_chat::{ChatError, PromptImageRef, ReturnedDraft, opaque_image_id};
use boss_protocol::{
    CoordinatorChatAgentStatus, CoordinatorChatAttachmentRejectionReason, CoordinatorChatConnectionPhase,
    CoordinatorChatConnectionState, CoordinatorChatFetchOutcome, CoordinatorChatHistoricalItem,
    CoordinatorChatHistoryPage, CoordinatorChatInProgressMessage, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorChatMessageDelta, CoordinatorChatMessageImage, CoordinatorChatMessageRole, CoordinatorChatNoticeKind,
    CoordinatorChatPermissionOptionKind, CoordinatorChatPermissionResolution, CoordinatorChatSessionDivider,
    CoordinatorChatToolStatus,
};
use boss_protocol_client::v1::{
    ActivityKind, ChatActivity, ChatImage, ChatItem, ChatMessage, ConversationPhase, ConversationSnapshot,
    ConversationState, HistoryEntry, InProgressMessage, MessageDelta, MessageRole, PermissionOption,
    PermissionOptionKind, PermissionRequest, PermissionResolution, ResetReason, ReturnedDraft as ProtoDraft,
    TurnBoundary, chat_item,
};

pub fn conversation_state(state: &CoordinatorChatConnectionState) -> ConversationState {
    let (phase, failure_message) = match &state.phase {
        CoordinatorChatConnectionPhase::Starting => (ConversationPhase::Starting, String::new()),
        CoordinatorChatConnectionPhase::Initializing => (ConversationPhase::Initializing, String::new()),
        CoordinatorChatConnectionPhase::Idle => (ConversationPhase::Idle, String::new()),
        CoordinatorChatConnectionPhase::Working => (ConversationPhase::Working, String::new()),
        CoordinatorChatConnectionPhase::WaitingForPermission => {
            (ConversationPhase::WaitingForPermission, String::new())
        }
        CoordinatorChatConnectionPhase::Failed { reason } => (ConversationPhase::Failed, reason.clone()),
        CoordinatorChatConnectionPhase::Unknown => (ConversationPhase::Unspecified, String::new()),
    };
    ConversationState {
        phase: phase as i32,
        failure_message,
        cancel_requested: state.cancel_requested,
        model: state.model.clone().unwrap_or_default(),
        agent_name: state.agent_name.clone().unwrap_or_default(),
    }
}

pub fn snapshot(fetch: CoordinatorChatFetchOutcome, reset_reason: ResetReason) -> (ConversationSnapshot, u64) {
    let watermark = fetch
        .items
        .iter()
        .map(|item| item.updated_seq)
        .max()
        .unwrap_or(fetch.last_seq)
        .max(fetch.last_seq);
    (
        ConversationSnapshot {
            items: fetch.items.into_iter().filter_map(chat_item).collect(),
            state: Some(conversation_state(&fetch.state)),
            in_progress: fetch.in_progress.as_ref().map(in_progress),
            reset_reason: reset_reason as i32,
        },
        watermark,
    )
}

pub fn in_progress(message: &CoordinatorChatInProgressMessage) -> InProgressMessage {
    InProgressMessage {
        item_id: message.item_id.clone(),
        started_seq: message.started_seq,
        updated_seq: message.updated_seq,
        role: message_role(message.role) as i32,
        text: message.text.clone(),
    }
}

pub fn delta(delta: &CoordinatorChatMessageDelta) -> MessageDelta {
    MessageDelta {
        item_id: delta.item_id.clone(),
        offset: delta.offset as u64,
        text: delta.text.clone(),
    }
}

pub fn chat_item(item: CoordinatorChatItem) -> Option<ChatItem> {
    let seq = item.seq;
    let updated_seq = item.updated_seq;
    let timestamp_ms = item.ts_ms;
    let id = item.id;
    let body = match item.kind {
        CoordinatorChatItemKind::Message(message) if message.hidden_from_chat => return None,
        CoordinatorChatItemKind::Message(message) => chat_item::Body::Message(ChatMessage {
            role: message_role(message.role) as i32,
            text: message.text,
            client_message_id: message.client_message_id,
            images: message.images.into_iter().map(chat_image).collect(),
            sender: message.sender,
        }),
        CoordinatorChatItemKind::Thought(thought) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Thought as i32,
            title: String::new(),
            text: thought.text,
            status: String::new(),
            parent_item_id: None,
            tool_call_id: None,
        }),
        CoordinatorChatItemKind::ToolCall(call) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::ToolCall as i32,
            title: call.title,
            text: call.output.unwrap_or_default(),
            status: tool_status(call.status).to_owned(),
            parent_item_id: call.parent_tool_call_id,
            tool_call_id: Some(call.tool_call_id),
        }),
        CoordinatorChatItemKind::Agent(agent) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Agent as i32,
            title: agent.name,
            text: agent.latest_activity.unwrap_or_default(),
            status: agent_status(agent.status).to_owned(),
            parent_item_id: None,
            tool_call_id: None,
        }),
        CoordinatorChatItemKind::Notice(notice) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Notice as i32,
            title: notice_kind(notice.notice_kind).to_owned(),
            text: notice.text,
            status: String::new(),
            parent_item_id: None,
            tool_call_id: None,
        }),
        CoordinatorChatItemKind::Usage(usage) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Usage as i32,
            title: String::new(),
            text: format!("{} tokens", usage.size),
            status: String::new(),
            parent_item_id: None,
            tool_call_id: None,
        }),
        CoordinatorChatItemKind::PermissionRequest(request) => chat_item::Body::Permission(PermissionRequest {
            request_id: request.request_id,
            title: request.title,
            options: request
                .options
                .into_iter()
                .map(|option| PermissionOption {
                    option_id: option.option_id,
                    name: option.name,
                    kind: permission_kind(option.option_kind) as i32,
                })
                .collect(),
            resolution: permission_resolution(&request.resolution) as i32,
            selected_option_id: match request.resolution {
                CoordinatorChatPermissionResolution::Selected { option_id, .. } => Some(option_id),
                _ => None,
            },
            input: request.input,
            tool_call_id: request.tool_call_id,
        }),
        CoordinatorChatItemKind::TurnBoundary(boundary) => chat_item::Body::TurnBoundary(TurnBoundary {
            turn_id: id.clone(),
            error: boundary.error,
            stop_reason: boundary.stop_reason,
        }),
        CoordinatorChatItemKind::Unknown => return None,
    };
    Some(ChatItem {
        id,
        seq,
        updated_seq,
        timestamp_ms,
        body: Some(body),
    })
}

pub fn chat_image(image: CoordinatorChatMessageImage) -> ChatImage {
    prompt_image(
        image.mime_type,
        image.filename,
        image.byte_len,
        image.pixel_width.unwrap_or_default(),
        image.pixel_height.unwrap_or_default(),
        opaque_image_id(&image.path),
    )
}

pub fn prompt_chat_image(image: &PromptImageRef) -> ChatImage {
    prompt_image(
        image.mime_type.clone(),
        image.filename.clone(),
        image.byte_len.unwrap_or_default(),
        image.pixel_width.unwrap_or_default(),
        image.pixel_height.unwrap_or_default(),
        opaque_image_id(&image.path),
    )
}

fn prompt_image(
    mime_type: String,
    filename: Option<String>,
    byte_len: u64,
    pixel_width: u32,
    pixel_height: u32,
    image_id: String,
) -> ChatImage {
    ChatImage {
        image_id,
        mime_type,
        filename,
        byte_len,
        pixel_width,
        pixel_height,
    }
}

pub fn returned_draft(draft: ReturnedDraft) -> ProtoDraft {
    ProtoDraft {
        client_message_id: draft.client_message_id,
        text: draft.text,
        images: draft.images.into_iter().map(chat_image).collect(),
    }
}

pub fn history_entries(page: CoordinatorChatHistoryPage) -> (Vec<HistoryEntry>, String) {
    let mut by_session: std::collections::HashMap<String, Vec<CoordinatorChatHistoricalItem>> =
        std::collections::HashMap::new();
    for item in page.items {
        by_session.entry(item.session_id.clone()).or_default().push(item);
    }
    let dividers: std::collections::HashMap<String, CoordinatorChatSessionDivider> = page
        .session_dividers
        .into_iter()
        .map(|divider| (divider.session_id.clone(), divider))
        .collect();
    let mut entries: Vec<HistoryEntry> = by_session
        .into_iter()
        .map(|(session_id, items)| {
            let divider = dividers.get(&session_id);
            HistoryEntry {
                generation_id: divider.and_then(|d| d.generation_id.clone()).unwrap_or_default(),
                started_at_ms: divider.map(|d| d.started_at_ms).unwrap_or(0),
                ended_at_ms: divider.and_then(|d| d.ended_at_ms),
                instance_id: divider.map(|d| d.instance_id.clone()).unwrap_or_default(),
                session_id,
                items: items
                    .into_iter()
                    .filter_map(|historical| chat_item(historical.item))
                    .collect(),
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then(b.session_id.cmp(&a.session_id))
    });
    (entries, page.next_cursor.unwrap_or_default())
}

pub fn map_chat_error(error: ChatError) -> tonic::Status {
    match error {
        ChatError::NotRunning(message) => tonic::Status::failed_precondition(message),
        ChatError::Rejected(message) => tonic::Status::invalid_argument(message),
        ChatError::AlreadyExists(message) => tonic::Status::already_exists(message),
        ChatError::FailedPrecondition(message) => tonic::Status::failed_precondition(message),
        ChatError::Disconnected => tonic::Status::unavailable("the agent host is not connected right now"),
        ChatError::AttachmentsRejected(rejections) => {
            let detail = rejections
                .into_iter()
                .map(|rejection| {
                    format!(
                        "{}:{}",
                        rejection.attachment_index,
                        attachment_rejection_reason(&rejection.reason)
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            tonic::Status::invalid_argument(format!("image attachments rejected: {detail}"))
        }
        ChatError::Storage(message) => {
            tracing::error!(%message, "coordinator chat storage failed");
            tonic::Status::internal("coordinator chat storage is unavailable")
        }
    }
}

fn tool_status(status: CoordinatorChatToolStatus) -> &'static str {
    match status {
        CoordinatorChatToolStatus::Pending => "pending",
        CoordinatorChatToolStatus::InProgress => "in_progress",
        CoordinatorChatToolStatus::Completed => "completed",
        CoordinatorChatToolStatus::Failed => "failed",
        CoordinatorChatToolStatus::Unknown => "unknown",
    }
}

fn agent_status(status: CoordinatorChatAgentStatus) -> &'static str {
    match status {
        CoordinatorChatAgentStatus::Running => "running",
        CoordinatorChatAgentStatus::Completed => "completed",
        CoordinatorChatAgentStatus::Failed => "failed",
        CoordinatorChatAgentStatus::Stopped => "stopped",
        CoordinatorChatAgentStatus::Unknown => "unknown",
    }
}

fn notice_kind(kind: CoordinatorChatNoticeKind) -> &'static str {
    match kind {
        CoordinatorChatNoticeKind::SessionStarted => "session_started",
        CoordinatorChatNoticeKind::Compaction => "compaction",
        CoordinatorChatNoticeKind::Error => "error",
        CoordinatorChatNoticeKind::LoginRequired => "login_required",
        CoordinatorChatNoticeKind::Info => "info",
        CoordinatorChatNoticeKind::Unknown => "unknown",
    }
}

fn attachment_rejection_reason(reason: &CoordinatorChatAttachmentRejectionReason) -> &'static str {
    match reason {
        CoordinatorChatAttachmentRejectionReason::TooManyAttachments { .. } => "too_many_attachments",
        CoordinatorChatAttachmentRejectionReason::TotalTooLarge { .. } => "total_too_large",
        CoordinatorChatAttachmentRejectionReason::FileAccess => "file_access",
        CoordinatorChatAttachmentRejectionReason::NotRegularFile => "not_regular_file",
        CoordinatorChatAttachmentRejectionReason::UnsupportedFormat => "unsupported_format",
        CoordinatorChatAttachmentRejectionReason::TooLarge { .. } => "too_large",
        CoordinatorChatAttachmentRejectionReason::InvalidDimensions { .. } => "invalid_dimensions",
    }
}

fn message_role(role: CoordinatorChatMessageRole) -> MessageRole {
    match role {
        CoordinatorChatMessageRole::Operator => MessageRole::User,
        CoordinatorChatMessageRole::Coordinator => MessageRole::Coordinator,
        CoordinatorChatMessageRole::Engine => MessageRole::Engine,
        CoordinatorChatMessageRole::Peer => MessageRole::Peer,
        CoordinatorChatMessageRole::Unknown => MessageRole::Unspecified,
    }
}

fn permission_kind(kind: CoordinatorChatPermissionOptionKind) -> PermissionOptionKind {
    match kind {
        CoordinatorChatPermissionOptionKind::AllowOnce => PermissionOptionKind::AllowOnce,
        CoordinatorChatPermissionOptionKind::AllowAlways => PermissionOptionKind::AllowAlways,
        CoordinatorChatPermissionOptionKind::RejectOnce => PermissionOptionKind::RejectOnce,
        CoordinatorChatPermissionOptionKind::RejectAlways => PermissionOptionKind::RejectAlways,
        CoordinatorChatPermissionOptionKind::Other => PermissionOptionKind::Unspecified,
    }
}

fn permission_resolution(resolution: &CoordinatorChatPermissionResolution) -> PermissionResolution {
    match resolution {
        CoordinatorChatPermissionResolution::Pending => PermissionResolution::Pending,
        CoordinatorChatPermissionResolution::Selected { .. } => PermissionResolution::Selected,
        CoordinatorChatPermissionResolution::Cancelled { .. } => PermissionResolution::Cancelled,
        CoordinatorChatPermissionResolution::Unknown => PermissionResolution::Unspecified,
    }
}

#[cfg(test)]
mod history_grouping_tests {
    use super::*;
    use boss_protocol::{
        CoordinatorChatHistoricalItem, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageItem,
        CoordinatorChatMessageRole, CoordinatorChatSessionDivider,
    };

    fn historical(session_id: &str, item_id: &str, text: &str, created_at_ms: u64) -> CoordinatorChatHistoricalItem {
        CoordinatorChatHistoricalItem::builder()
            .item_uid(format!("{session_id}:{item_id}"))
            .session_id(session_id)
            .turn_uid(format!("{session_id}:turn"))
            .created_at_ms(created_at_ms)
            .item(CoordinatorChatItem {
                id: item_id.to_owned(),
                seq: 1,
                updated_seq: 1,
                ts_ms: created_at_ms,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder()
                        .role(CoordinatorChatMessageRole::Operator)
                        .text(text)
                        .build(),
                ),
            })
            .item_seq(1)
            .build()
    }

    #[test]
    fn interleaved_sessions_group_into_one_entry_each() {
        let page = CoordinatorChatHistoryPage {
            items: vec![
                historical("s1", "a", "first", 1),
                historical("s2", "b", "middle", 2),
                historical("s1", "c", "later", 3),
            ],
            session_dividers: vec![
                CoordinatorChatSessionDivider::builder()
                    .session_id("s1")
                    .driver("claude")
                    .source_kind("chat_generation")
                    .started_at_ms(10)
                    .generation_id("g1")
                    .build(),
                CoordinatorChatSessionDivider::builder()
                    .session_id("s2")
                    .driver("claude")
                    .source_kind("chat_generation")
                    .started_at_ms(20)
                    .generation_id("g2")
                    .build(),
            ],
            next_cursor: None,
            item_threads: vec![],
        };
        let (entries, _) = history_entries(page);
        assert_eq!(entries.len(), 2);
        let s1 = entries.iter().find(|entry| entry.session_id == "s1").unwrap();
        let s2 = entries.iter().find(|entry| entry.session_id == "s2").unwrap();
        assert_eq!(s1.items.len(), 2);
        assert_eq!(s2.items.len(), 1);
        assert_eq!(s1.generation_id, "g1");
        assert_eq!(s2.generation_id, "g2");
    }
}

#[cfg(test)]
mod wire_string_tests {
    use super::*;

    #[test]
    fn wire_status_strings_are_stable() {
        assert_eq!(tool_status(CoordinatorChatToolStatus::Pending), "pending");
        assert_eq!(tool_status(CoordinatorChatToolStatus::InProgress), "in_progress");
        assert_eq!(tool_status(CoordinatorChatToolStatus::Completed), "completed");
        assert_eq!(tool_status(CoordinatorChatToolStatus::Failed), "failed");
        assert_eq!(tool_status(CoordinatorChatToolStatus::Unknown), "unknown");

        assert_eq!(agent_status(CoordinatorChatAgentStatus::Running), "running");
        assert_eq!(agent_status(CoordinatorChatAgentStatus::Completed), "completed");
        assert_eq!(agent_status(CoordinatorChatAgentStatus::Failed), "failed");
        assert_eq!(agent_status(CoordinatorChatAgentStatus::Stopped), "stopped");
        assert_eq!(agent_status(CoordinatorChatAgentStatus::Unknown), "unknown");

        assert_eq!(
            notice_kind(CoordinatorChatNoticeKind::SessionStarted),
            "session_started"
        );
        assert_eq!(notice_kind(CoordinatorChatNoticeKind::Compaction), "compaction");
        assert_eq!(notice_kind(CoordinatorChatNoticeKind::Error), "error");
        assert_eq!(notice_kind(CoordinatorChatNoticeKind::LoginRequired), "login_required");
        assert_eq!(notice_kind(CoordinatorChatNoticeKind::Info), "info");
        assert_eq!(notice_kind(CoordinatorChatNoticeKind::Unknown), "unknown");

        assert_eq!(
            attachment_rejection_reason(&CoordinatorChatAttachmentRejectionReason::NotRegularFile),
            "not_regular_file"
        );
        assert_eq!(
            attachment_rejection_reason(&CoordinatorChatAttachmentRejectionReason::TooLarge { max_bytes: 1 }),
            "too_large"
        );
        assert_eq!(
            attachment_rejection_reason(&CoordinatorChatAttachmentRejectionReason::FileAccess),
            "file_access"
        );
    }
}
