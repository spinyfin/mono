//! Native AIR child sessions are separate from coordinator turns. The bundled
//! adapter announces each child before routing its traffic to that session.
use super::*;
use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus};

impl ConversationReducer {
    pub(super) fn is_child_session(&self, session_id: &str) -> bool {
        self.agent_index(session_id).is_some()
            || self.state.session_id.as_deref().is_some_and(|root| root != session_id)
    }

    pub(super) fn agent_index(&self, session_id: &str) -> Option<usize> {
        self.items.items.iter().position(
            |item| matches!(&item.kind, CoordinatorChatItemKind::Agent(agent) if agent.session_id == session_id),
        )
    }

    fn handle_incoming_agent_message(&mut self, record: &WireRecord, update: &Value, delta: &mut ReduceDelta) {
        let sender_id = update["senderSessionId"].as_str().filter(|id| !id.trim().is_empty());
        let sender = sender_id.map(|id| {
            self.agent_index(id)
                .and_then(|idx| match &self.items.items[idx].kind {
                    CoordinatorChatItemKind::Agent(agent) => Some(agent.name.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| self.redactor.redact_str(id))
        });
        let text = update["content"]
            .as_array()
            .map(|content| {
                content
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        if sender.is_none() {
            tracing::warn!("Incoming coordinator session message has no senderSessionId");
        }
        self.flush_streams(record.seq, delta);
        let id = format!("peer-{}", record.seq);
        self.insert_item(CoordinatorChatItem {
            id: id.clone(),
            seq: record.seq,
            updated_seq: record.seq,
            ts_ms: record.ts_ms,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Peer)
                    .text(self.redact_and_bound(&text))
                    .maybe_message_id(update["messageId"].as_str().map(|id| self.redactor.redact_str(id)))
                    .maybe_sender(sender)
                    .build(),
            ),
        });
        delta.upserted_item_ids.push(id);
    }

    pub(super) fn handle_agent_session_update(
        &mut self,
        record: &WireRecord,
        params: &Value,
        delta: &mut ReduceDelta,
    ) -> bool {
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        let owner = params["sessionId"].as_str().unwrap_or_default();
        // Unannounced sessions cannot own coordinator activity or lifecycle events.
        if self.is_child_session(owner) && self.agent_index(owner).is_none() {
            return true;
        }
        // Native reports have an outgoing child view and an incoming parent
        // view. Only the incoming root view belongs in the main transcript.
        if kind == "session_message" {
            if !self.is_child_session(owner)
                && update["recipientSessionId"].as_str() == Some(owner)
                && update["senderSessionId"].as_str() != Some(owner)
            {
                self.handle_incoming_agent_message(record, update, delta);
            }
            return true;
        }
        if matches!(
            kind,
            "subagent_spawned" | "subagent_state_update" | "subagent_launch_update"
        ) {
            let Some(session_id) = update["subagentSessionId"].as_str() else {
                return true;
            };
            let launch_mode = if self.state.supports_native_subagent_launch_mode {
                match update["launchMode"].as_str() {
                    Some("foreground") => CoordinatorChatAgentLaunchMode::Foreground,
                    Some("background") => CoordinatorChatAgentLaunchMode::Background,
                    _ => CoordinatorChatAgentLaunchMode::Unknown,
                }
            } else {
                CoordinatorChatAgentLaunchMode::Unknown
            };
            if kind == "subagent_spawned" && self.agent_index(session_id).is_none() {
                let parent = self.agent_index(owner).map(|_| owner.to_owned());
                if parent.is_none() {
                    self.flush_streams(record.seq, delta);
                }
                let id = format!("agent-{}", record.seq);
                self.insert_item(CoordinatorChatItem {
                    id: id.clone(),
                    seq: record.seq,
                    updated_seq: record.seq,
                    ts_ms: record.ts_ms,
                    kind: CoordinatorChatItemKind::Agent(
                        CoordinatorChatAgentItem::builder()
                            .session_id(session_id)
                            .name(self.redact_and_bound(update["name"].as_str().unwrap_or("Agent")))
                            .status(CoordinatorChatAgentStatus::Running)
                            .launch_mode(launch_mode)
                            .maybe_parent_session_id(parent)
                            .build(),
                    ),
                });
                delta.upserted_item_ids.push(id);
            } else if kind == "subagent_launch_update"
                && let Some(idx) = self.agent_index(session_id)
            {
                let item = &mut self.items.items[idx];
                if let CoordinatorChatItemKind::Agent(agent) = &mut item.kind {
                    agent.launch_mode = launch_mode;
                    item.updated_seq = record.seq;
                    delta.upserted_item_ids.push(item.id.clone());
                }
            } else if kind == "subagent_state_update"
                && let Some(idx) = self.agent_index(session_id)
            {
                let status = match update["state"].as_str() {
                    Some("running") => CoordinatorChatAgentStatus::Running,
                    Some("completed") => CoordinatorChatAgentStatus::Completed,
                    Some("failed") => CoordinatorChatAgentStatus::Failed,
                    Some("stopped" | "cancelled") => CoordinatorChatAgentStatus::Stopped,
                    _ => CoordinatorChatAgentStatus::Unknown,
                };
                let item = &mut self.items.items[idx];
                if let CoordinatorChatItemKind::Agent(agent) = &mut item.kind {
                    agent.status = status;
                    agent.ended_ts_ms = matches!(
                        status,
                        CoordinatorChatAgentStatus::Completed
                            | CoordinatorChatAgentStatus::Failed
                            | CoordinatorChatAgentStatus::Stopped
                    )
                    .then_some(record.ts_ms);
                    item.updated_seq = record.seq;
                    delta.upserted_item_ids.push(item.id.clone());
                }
            }
            return true;
        }

        let Some(agent_idx) = self.agent_index(owner) else {
            // Legacy child text also carries attribution. It must never become
            // coordinator prose; legacy tool calls retain their parent id.
            return self.is_child_session(owner)
                || !matches!(kind, "tool_call" | "tool_call_update")
                    && update
                        .pointer("/_meta/claudeCode/parentToolUseId")
                        .and_then(Value::as_str)
                        .is_some();
        };
        // Child model/config/usage/text updates do not mutate the coordinator's
        // state or streaming buffers. Latest activity comes from its tool rows.
        if !matches!(kind, "tool_call" | "tool_call_update") {
            return true;
        }
        let Ok(notification) = SessionNotification::parse_message("session/update", params) else {
            return true;
        };
        let mut child_update = update.clone();
        // Partial updates need not repeat parentToolUseId. The native session
        // provides attribution even for an orphan update, without inventing a
        // parent tool id or flushing the coordinator's streaming buffers.
        child_update["_meta"]["boss"] = serde_json::json!({"agentSessionId": owner});
        self.handle_typed_session_update(record, &notification.update, &child_update, delta);
        let Some(tool_id) = update["toolCallId"].as_str() else {
            return true;
        };
        if let Some(&idx) = self.items.indices.tool.get(tool_id)
            && let CoordinatorChatItemKind::ToolCall(tool) = &mut self.items.items[idx].kind
        {
            tool.agent_session_id = Some(owner.to_owned());
            let activity = format!("{} · {}", tool.title, tool_status_label(tool.status));
            let item = &mut self.items.items[agent_idx];
            if let CoordinatorChatItemKind::Agent(agent) = &mut item.kind {
                agent.latest_activity = Some(activity);
                item.updated_seq = record.seq;
                delta.upserted_item_ids.push(item.id.clone());
            }
        }
        true
    }
}

fn tool_status_label(status: CoordinatorChatToolStatus) -> &'static str {
    match status {
        CoordinatorChatToolStatus::Pending => "pending",
        CoordinatorChatToolStatus::InProgress => "running",
        CoordinatorChatToolStatus::Completed => "completed",
        CoordinatorChatToolStatus::Failed => "failed",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests;
