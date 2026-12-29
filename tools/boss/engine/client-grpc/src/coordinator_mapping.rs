//! Map engine chat types onto `boss.client.v1` coordinator messages.

use boss_engine_coordinator_chat::{AgentLifecycleEntry, ChatError, PromptImageRef, opaque_image_id};
use boss_protocol::{
    CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus, CoordinatorChatAttachmentRejectionReason,
    CoordinatorChatConnectionPhase, CoordinatorChatConnectionState, CoordinatorChatFetchOutcome,
    CoordinatorChatHistoricalItem, CoordinatorChatHistoryPage, CoordinatorChatInProgressMessage, CoordinatorChatItem,
    CoordinatorChatItemKind, CoordinatorChatMessageDelta, CoordinatorChatMessageImage, CoordinatorChatMessageRole,
    CoordinatorChatNoticeKind, CoordinatorChatPermissionOptionKind, CoordinatorChatPermissionResolution,
    CoordinatorChatReturnedDraft, CoordinatorChatSessionDivider, CoordinatorChatToolStatus, CoordinatorChatView,
};
use boss_protocol_client::v1::{
    ActivityKind, AgentLaunchMode, AgentRoster, ChatActivity, ChatImage, ChatItem, ChatMessage, ConversationPhase,
    ConversationSnapshot, ConversationState, HistoryEntry, InProgressMessage, MessageDelta, MessageRole,
    PermissionOption, PermissionOptionKind, PermissionRequest, PermissionResolution, ResetReason, ReturnedDraft,
    TurnBoundary, chat_item,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RunningAgentCounts {
    pub background: u32,
    pub unknown: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RosterSignature {
    agents:
        std::collections::HashMap<String, (CoordinatorChatAgentStatus, CoordinatorChatAgentLaunchMode, Option<u64>)>,
}

#[derive(Debug, Default)]
pub struct RunningAgentTracker {
    items: std::collections::HashMap<String, CoordinatorChatItem>,
    /// Finished agents hidden by Clear chat. Running agents stay visible so
    /// the independent roster can always explain a live count.
    roster_hidden: std::collections::HashSet<String>,
}

impl RunningAgentTracker {
    pub fn from_items(items: &[CoordinatorChatItem]) -> Self {
        let mut tracker = Self::default();
        for item in items {
            let _ = tracker.observe_item(item);
        }
        tracker
    }

    pub fn from_lifecycle(entries: Vec<AgentLifecycleEntry>) -> Self {
        let mut tracker = Self::default();
        for entry in entries {
            let _ = tracker.observe_item(&CoordinatorChatItem {
                id: entry.item_id,
                seq: entry.seq,
                updated_seq: entry.updated_seq,
                ts_ms: entry.ts_ms,
                kind: CoordinatorChatItemKind::Agent(entry.agent),
            });
        }
        tracker
    }

    /// Returns `true` when roster metadata or derived counts changed.
    pub fn observe_item(&mut self, item: &CoordinatorChatItem) -> bool {
        let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
            return false;
        };
        if self
            .items
            .get(&agent.session_id)
            .is_some_and(|seen| seen.updated_seq > item.updated_seq)
        {
            return false;
        }
        let changed = self.items.get(&agent.session_id) != Some(item);
        self.items.insert(agent.session_id.clone(), item.clone());
        changed
    }

    /// Metadata that changes the roster immediately: a count or a listed
    /// agent's lifecycle status. Activity-only updates are coalesced by the
    /// stream instead of emitting a full roster frame per tool event.
    pub fn roster_signature(&self) -> RosterSignature {
        let agents = self
            .items
            .values()
            .filter_map(|item| {
                let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                    return None;
                };
                let listed = agent.launch_mode == CoordinatorChatAgentLaunchMode::Background
                    || (agent.launch_mode == CoordinatorChatAgentLaunchMode::Unknown
                        && agent.status == CoordinatorChatAgentStatus::Running);
                listed.then(|| {
                    (
                        agent.session_id.clone(),
                        (agent.status, agent.launch_mode, agent.ended_ts_ms),
                    )
                })
            })
            .collect();
        RosterSignature { agents }
    }

    /// Clear chat hides finished agents from the roster while counts and
    /// running agents remain computed over the whole conversation.
    ///
    /// Visibility comes from [`CoordinatorChatView::shows`] over every tracked
    /// agent. Resume fetch is a delta, so membership in the fetched items is
    /// not a substitute for the view.
    pub fn hide_finished_from_roster(&mut self, view: &CoordinatorChatView) {
        self.roster_hidden.retain(|id| {
            self.items
                .values()
                .find(|item| item.id == *id)
                .is_none_or(|item| !view.shows(&item.id, item.ts_ms))
        });
        for item in self.items.values() {
            let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                continue;
            };
            if agent.status != CoordinatorChatAgentStatus::Running && !view.shows(&item.id, item.ts_ms) {
                self.roster_hidden.insert(item.id.clone());
            }
        }
    }

    /// Remember items the current view hides. A hidden running agent stays in
    /// the roster; once it finishes it must not reappear as a recent agent.
    pub fn note_item_visibility(&mut self, item_id: &str, visible: bool) {
        if visible {
            self.roster_hidden.remove(item_id);
        } else {
            self.roster_hidden.insert(item_id.to_owned());
        }
    }

    /// Keep roster frames small even for long conversations or oversized activity text.
    /// Counts remain authoritative when entries exceed this metadata budget.
    pub fn stamp(&self, state: &mut ConversationState, roster_enabled: bool) {
        use prost::Message;
        stamp_running_agent_counts(state, self.counts());
        if !roster_enabled {
            state.agent_roster = None;
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut candidates: Vec<_> = self
            .items
            .values()
            .filter(|item| {
                let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                    return false;
                };
                if agent.status != CoordinatorChatAgentStatus::Running && self.roster_hidden.contains(&item.id) {
                    return false;
                }
                (agent.status == CoordinatorChatAgentStatus::Running
                    && agent.launch_mode != CoordinatorChatAgentLaunchMode::Foreground)
                    || (agent.launch_mode == CoordinatorChatAgentLaunchMode::Background
                        && agent
                            .ended_ts_ms
                            .is_some_and(|end| now_ms <= end.saturating_add(30 * 60 * 1000)))
            })
            .collect();
        candidates.sort_by_key(|item| {
            let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                unreachable!()
            };
            (
                agent.status != CoordinatorChatAgentStatus::Running,
                std::cmp::Reverse(item.updated_seq),
                &item.id,
            )
        });
        let mut roster = AgentRoster::default();
        for item in candidates {
            let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                continue;
            };
            let Some(mut mapped) = chat_item(item.clone()) else {
                continue;
            };
            if let Some(chat_item::Body::Activity(activity)) = &mut mapped.body {
                activity.title = activity.title.chars().take(256).collect();
                activity.text = activity.text.chars().take(512).collect();
            }
            // Include protobuf tag/length overhead in the bound.
            if roster.encoded_len() + mapped.encoded_len() + 16 <= 32 * 1024 {
                roster.items.push(mapped);
            } else if agent.status == CoordinatorChatAgentStatus::Running {
                roster.omitted_running_count += 1;
            } else {
                roster.omitted_recent_count += 1;
            }
        }
        state.agent_roster = Some(roster);
    }

    /// Matches the Mac's `isBackgroundListed` rule: running background agents
    /// and running agents with unknown launch mode are counted separately;
    /// foreground agents are excluded from both.
    pub fn counts(&self) -> RunningAgentCounts {
        let mut background = 0u32;
        let mut unknown = 0u32;
        for item in self.items.values() {
            let CoordinatorChatItemKind::Agent(agent) = &item.kind else {
                continue;
            };
            if agent.status != CoordinatorChatAgentStatus::Running {
                continue;
            }
            match agent.launch_mode {
                CoordinatorChatAgentLaunchMode::Background => background = background.saturating_add(1),
                CoordinatorChatAgentLaunchMode::Unknown => unknown = unknown.saturating_add(1),
                CoordinatorChatAgentLaunchMode::Foreground => {}
            }
        }
        RunningAgentCounts { background, unknown }
    }
}

pub fn stamp_running_agent_counts(state: &mut ConversationState, counts: RunningAgentCounts) {
    state.running_background_agent_count = Some(counts.background);
    state.running_unknown_agent_count = Some(counts.unknown);
}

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
        // Stamped by the service, which knows the instance's view and live agents.
        cleared: false,
        view_revision: 0,
        running_background_agent_count: None,
        running_unknown_agent_count: None,
        agent_roster: None,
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
            text: thought.text,
            ..Default::default()
        }),
        CoordinatorChatItemKind::ToolCall(call) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::ToolCall as i32,
            title: call.title,
            text: call.output.unwrap_or_default(),
            status: tool_status(call.status).to_owned(),
            parent_item_id: call.parent_tool_call_id,
            tool_call_id: Some(call.tool_call_id),
            agent_session_id: call.agent_session_id,
            ..Default::default()
        }),
        CoordinatorChatItemKind::Agent(agent) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Agent as i32,
            title: agent.name,
            text: agent.latest_activity.unwrap_or_default(),
            status: agent_status(agent.status).to_owned(),
            session_id: Some(agent.session_id),
            parent_session_id: agent.parent_session_id,
            launch_mode: Some(agent_launch_mode(agent.launch_mode) as i32),
            ended_ts_ms: agent.ended_ts_ms,
            duration_ms: agent.duration_ms,
            ..Default::default()
        }),
        CoordinatorChatItemKind::Notice(notice) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Notice as i32,
            title: notice_kind(notice.notice_kind).to_owned(),
            text: notice.text,
            ..Default::default()
        }),
        CoordinatorChatItemKind::Usage(usage) => chat_item::Body::Activity(ChatActivity {
            kind: ActivityKind::Usage as i32,
            text: format!("{} tokens", usage.size),
            ..Default::default()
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
    ChatImage {
        image_id: opaque_image_id(&image.path),
        mime_type: image.mime_type,
        filename: image.filename,
        byte_len: image.byte_len,
        pixel_width: image.pixel_width.unwrap_or_default(),
        pixel_height: image.pixel_height.unwrap_or_default(),
    }
}

pub fn prompt_chat_image(image: &PromptImageRef) -> ChatImage {
    ChatImage {
        image_id: opaque_image_id(&image.path),
        mime_type: image.mime_type.clone(),
        filename: image.filename.clone(),
        byte_len: image.byte_len.unwrap_or_default(),
        pixel_width: image.pixel_width.unwrap_or_default(),
        pixel_height: image.pixel_height.unwrap_or_default(),
    }
}

pub fn returned_draft(draft: CoordinatorChatReturnedDraft) -> ReturnedDraft {
    ReturnedDraft {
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

fn agent_launch_mode(mode: CoordinatorChatAgentLaunchMode) -> AgentLaunchMode {
    match mode {
        CoordinatorChatAgentLaunchMode::Foreground => AgentLaunchMode::Foreground,
        CoordinatorChatAgentLaunchMode::Background => AgentLaunchMode::Background,
        CoordinatorChatAgentLaunchMode::Unknown => AgentLaunchMode::Unknown,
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
mod status_mapping_tests {
    use super::*;
    use boss_protocol::{CoordinatorChatToolCallItem, CoordinatorChatToolStatus};

    #[test]
    fn a_tool_call_reaches_the_wire_with_its_status() {
        let call = CoordinatorChatToolCallItem::builder()
            .tool_call_id("call-1")
            .title("touch x")
            .status(CoordinatorChatToolStatus::InProgress)
            .build();
        let item = chat_item(CoordinatorChatItem {
            id: "item-1".into(),
            seq: 1,
            updated_seq: 2,
            ts_ms: 0,
            kind: CoordinatorChatItemKind::ToolCall(call),
        });
        let Some(chat_item::Body::Activity(activity)) = item.and_then(|item| item.body) else {
            panic!("a tool call maps to an activity");
        };
        assert_eq!(activity.status, "in_progress");
    }

    #[test]
    fn values_unknown_to_this_build_map_as_unknown() {
        let item = |kind| {
            chat_item(CoordinatorChatItem {
                id: "item-1".into(),
                seq: 1,
                updated_seq: 2,
                ts_ms: 0,
                kind,
            })
        };
        assert_eq!(item(CoordinatorChatItemKind::Unknown), None);
        let notice = serde_json::from_value(serde_json::json!({
            "type": "notice", "notice_kind": "from_a_newer_build", "text": "hello",
        }))
        .unwrap();
        assert_eq!(
            item(notice).and_then(|item| item.body),
            Some(chat_item::Body::Activity(ChatActivity {
                kind: ActivityKind::Notice as i32,
                title: "unknown".into(),
                text: "hello".into(),
                status: String::new(),
                parent_item_id: None,
                tool_call_id: None,
                ..Default::default()
            }))
        );
    }

    #[test]
    fn tool_call_and_agent_fields_map_to_proto() {
        use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus};

        let call = CoordinatorChatToolCallItem::builder()
            .tool_call_id("call-9")
            .title("rg foo")
            .status(CoordinatorChatToolStatus::Completed)
            .parent_tool_call_id("parent-call")
            .agent_session_id("agent-1")
            .output("ok")
            .build();
        let mapped_call = chat_item(CoordinatorChatItem {
            id: "tool-9".into(),
            seq: 5,
            updated_seq: 6,
            ts_ms: 100,
            kind: CoordinatorChatItemKind::ToolCall(call),
        })
        .unwrap();
        let Some(chat_item::Body::Activity(call_activity)) = mapped_call.body else {
            panic!("expected tool activity");
        };
        assert_eq!(call_activity.tool_call_id.as_deref(), Some("call-9"));
        assert_eq!(call_activity.parent_item_id.as_deref(), Some("parent-call"));
        assert_eq!(call_activity.agent_session_id.as_deref(), Some("agent-1"));

        for (mode, expected) in [
            (CoordinatorChatAgentLaunchMode::Foreground, AgentLaunchMode::Foreground),
            (CoordinatorChatAgentLaunchMode::Background, AgentLaunchMode::Background),
            (CoordinatorChatAgentLaunchMode::Unknown, AgentLaunchMode::Unknown),
        ] {
            let agent = CoordinatorChatAgentItem::builder()
                .session_id("agent-1")
                .name("CI watcher")
                .launch_mode(mode)
                .status(CoordinatorChatAgentStatus::Completed)
                .parent_session_id("root-agent")
                .ended_ts_ms(5_000)
                .duration_ms(4_200)
                .latest_activity("All checks green")
                .build();
            let mapped = chat_item(CoordinatorChatItem {
                id: "ag-1".into(),
                seq: 1,
                updated_seq: 2,
                ts_ms: 800,
                kind: CoordinatorChatItemKind::Agent(agent),
            })
            .unwrap();
            let Some(chat_item::Body::Activity(activity)) = mapped.body else {
                panic!("expected agent activity");
            };
            assert_eq!(activity.session_id.as_deref(), Some("agent-1"));
            assert_eq!(activity.parent_session_id.as_deref(), Some("root-agent"));
            assert_eq!(activity.launch_mode, Some(expected as i32));
            assert_eq!(activity.ended_ts_ms, Some(5_000));
            assert_eq!(activity.duration_ms, Some(4_200));
            assert_eq!(activity.text, "All checks green");
            assert_eq!(activity.status, "completed");
        }
    }

    #[test]
    fn roster_bounds_metadata_and_accounts_for_every_omitted_agent() {
        use boss_protocol::CoordinatorChatAgentItem;
        use prost::Message;
        let items: Vec<_> = (0..100)
            .map(|seq| CoordinatorChatItem {
                id: format!("agent-{seq}"),
                seq,
                updated_seq: seq,
                ts_ms: 100,
                kind: CoordinatorChatItemKind::Agent(
                    CoordinatorChatAgentItem::builder()
                        .session_id(format!("child-{seq}"))
                        .name("🦀".repeat(2000))
                        .latest_activity("Working ".repeat(2000))
                        .launch_mode(CoordinatorChatAgentLaunchMode::Background)
                        .status(CoordinatorChatAgentStatus::Running)
                        .build(),
                ),
            })
            .collect();
        let tracker = RunningAgentTracker::from_items(&items);
        let mut state = ConversationState::default();
        tracker.stamp(&mut state, true);
        assert_eq!(state.running_background_agent_count, Some(100));
        let roster = state.agent_roster.take().unwrap();
        tracker.stamp(&mut state, false);
        assert!(state.agent_roster.is_none());
        assert_eq!(state.running_background_agent_count, Some(100));
        tracker.stamp(&mut state, true);
        assert_eq!(state.agent_roster.as_ref(), Some(&roster));
        assert!(roster.encoded_len() <= 32 * 1024);
        assert!(roster.omitted_running_count > 0);
        assert_eq!(roster.items.len() + roster.omitted_running_count as usize, 100);
        assert_eq!(roster.items[0].id, "agent-99");
        let Some(chat_item::Body::Activity(activity)) = &roster.items[0].body else {
            panic!("agent")
        };
        assert_eq!(activity.title, "🦀".repeat(256));
        assert!(activity.text.len() <= 512);
    }

    #[test]
    fn running_agent_tracker_counts_lifecycle_modes_and_ignores_stale_updates() {
        use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus};

        let make = |session_id: &str,
                    updated_seq: u64,
                    mode: CoordinatorChatAgentLaunchMode,
                    status: CoordinatorChatAgentStatus| {
            CoordinatorChatItem {
                id: format!("item-{session_id}"),
                seq: 1,
                updated_seq,
                ts_ms: 100,
                kind: CoordinatorChatItemKind::Agent(
                    CoordinatorChatAgentItem::builder()
                        .session_id(session_id)
                        .name(session_id)
                        .launch_mode(mode)
                        .status(status)
                        .build(),
                ),
            }
        };

        let mut tracker = RunningAgentTracker::default();
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 0,
                unknown: 0
            }
        );

        assert!(tracker.observe_item(&make(
            "bg1",
            1,
            CoordinatorChatAgentLaunchMode::Background,
            CoordinatorChatAgentStatus::Running
        )));
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 1,
                unknown: 0
            }
        );

        // Foreground agents never count as background or unknown.
        assert!(tracker.observe_item(&make(
            "fg1",
            2,
            CoordinatorChatAgentLaunchMode::Foreground,
            CoordinatorChatAgentStatus::Running
        )));
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 1,
                unknown: 0
            }
        );

        // Unknown launch mode counts separately while running.
        assert!(tracker.observe_item(&make(
            "unk1",
            3,
            CoordinatorChatAgentLaunchMode::Unknown,
            CoordinatorChatAgentStatus::Running
        )));
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 1,
                unknown: 1
            }
        );

        // Stale update cannot flip a running agent back to finished or vice versa.
        assert!(tracker.observe_item(&make(
            "bg1",
            5,
            CoordinatorChatAgentLaunchMode::Background,
            CoordinatorChatAgentStatus::Completed
        )));
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 0,
                unknown: 1
            }
        );
        assert!(!tracker.observe_item(&make(
            "bg1",
            4,
            CoordinatorChatAgentLaunchMode::Background,
            CoordinatorChatAgentStatus::Running
        )));
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 0,
                unknown: 1
            }
        );

        // Failed and stopped also decrement running counts.
        assert!(tracker.observe_item(&make(
            "bg2",
            6,
            CoordinatorChatAgentLaunchMode::Background,
            CoordinatorChatAgentStatus::Running
        )));
        assert!(tracker.observe_item(&make(
            "bg2",
            7,
            CoordinatorChatAgentLaunchMode::Background,
            CoordinatorChatAgentStatus::Failed
        )));
        assert!(tracker.observe_item(&make(
            "unk1",
            8,
            CoordinatorChatAgentLaunchMode::Unknown,
            CoordinatorChatAgentStatus::Stopped
        )));
        assert_eq!(
            tracker.counts(),
            RunningAgentCounts {
                background: 0,
                unknown: 0
            }
        );
    }

    #[test]
    fn roster_signature_ignores_activity_only_updates() {
        use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus};

        let mut item = CoordinatorChatItem {
            id: "agent-item".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 100,
            kind: CoordinatorChatItemKind::Agent(
                CoordinatorChatAgentItem::builder()
                    .session_id("child")
                    .name("Check build")
                    .launch_mode(CoordinatorChatAgentLaunchMode::Background)
                    .status(CoordinatorChatAgentStatus::Running)
                    .build(),
            ),
        };
        let mut tracker = RunningAgentTracker::from_items(&[item.clone()]);
        let before = tracker.roster_signature();

        item.updated_seq = 2;
        let CoordinatorChatItemKind::Agent(agent) = &mut item.kind else {
            unreachable!()
        };
        agent.latest_activity = Some("bazel test · running".into());
        assert!(tracker.observe_item(&item));
        assert_eq!(tracker.roster_signature(), before);

        item.updated_seq = 3;
        let CoordinatorChatItemKind::Agent(agent) = &mut item.kind else {
            unreachable!()
        };
        agent.status = CoordinatorChatAgentStatus::Completed;
        agent.ended_ts_ms = Some(1_000);
        assert!(tracker.observe_item(&item));
        assert_ne!(tracker.roster_signature(), before);
    }

    #[test]
    fn clear_hides_finished_agents_but_keeps_running_counts_and_roster() {
        use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus};

        let make =
            |id: &str, session: &str, status: CoordinatorChatAgentStatus, ended: Option<u64>| CoordinatorChatItem {
                id: id.into(),
                seq: 1,
                updated_seq: 1,
                ts_ms: 100,
                kind: CoordinatorChatItemKind::Agent(
                    CoordinatorChatAgentItem::builder()
                        .session_id(session)
                        .name(session)
                        .launch_mode(CoordinatorChatAgentLaunchMode::Background)
                        .status(status)
                        .maybe_ended_ts_ms(ended)
                        .build(),
                ),
            };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let running = make("running-item", "running", CoordinatorChatAgentStatus::Running, None);
        let finished = make(
            "finished-item",
            "finished",
            CoordinatorChatAgentStatus::Completed,
            Some(now_ms),
        );

        let cleared = CoordinatorChatView {
            point: Some(boss_protocol::CoordinatorChatClearPoint {
                cleared_before_ms: 100,
                kept: vec![],
            }),
            ..Default::default()
        };
        let mut tracker = RunningAgentTracker::from_items(&[running.clone(), finished.clone()]);
        tracker.hide_finished_from_roster(&cleared);
        let mut state = ConversationState::default();
        tracker.stamp(&mut state, true);
        assert_eq!(state.running_background_agent_count, Some(1));
        let roster = state.agent_roster.unwrap();
        assert_eq!(roster.items.len(), 1);
        assert_eq!(roster.items[0].id, "running-item");

        // A running agent hidden by Clear chat must not reappear as a recent
        // finish when it completes after the snapshot.
        let mut live = RunningAgentTracker::from_items(&[running.clone(), finished.clone()]);
        live.note_item_visibility("running-item", false);
        live.note_item_visibility("finished-item", false);
        let mut completed = running.clone();
        completed.updated_seq = 2;
        let CoordinatorChatItemKind::Agent(agent) = &mut completed.kind else {
            unreachable!()
        };
        agent.status = CoordinatorChatAgentStatus::Completed;
        agent.ended_ts_ms = Some(now_ms);
        assert!(live.observe_item(&completed));
        let mut state = ConversationState::default();
        live.stamp(&mut state, true);
        assert_eq!(state.running_background_agent_count, Some(0));
        assert!(state.agent_roster.unwrap().items.is_empty());

        let mut visible = RunningAgentTracker::from_items(&[running, finished]);
        visible.hide_finished_from_roster(&CoordinatorChatView::default());
        let mut state = ConversationState::default();
        visible.stamp(&mut state, true);
        assert_eq!(
            state
                .agent_roster
                .unwrap()
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<std::collections::HashSet<_>>(),
            std::collections::HashSet::from(["running-item", "finished-item"])
        );
    }
}
