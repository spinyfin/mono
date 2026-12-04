//! Native AIR child sessions are separate from coordinator turns. The bundled
//! adapter announces each child before routing its traffic to that session.
use super::*;
use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus};

impl ConversationReducer {
    /// Only newly inserted root launches without usable lifecycle facts need a
    /// diagnostic. Call this on live traffic, never during journal recovery.
    pub(crate) fn unresolved_legacy_agent_call(&self, seq: u64, delta: &ReduceDelta) -> Option<&str> {
        if self
            .items
            .items
            .iter()
            .any(|item| matches!(item.kind, CoordinatorChatItemKind::Agent(_)))
        {
            return None;
        }
        delta.upserted_item_ids.iter().find_map(|id| {
            let item = self.item_by_id(id)?;
            let CoordinatorChatItemKind::ToolCall(tool) = &item.kind else {
                return None;
            };
            if item.seq != seq
                || tool.parent_tool_call_id.is_some()
                || tool.agent_session_id.is_some()
                || !matches!(tool.tool_name.as_deref(), Some("Agent" | "Task"))
            {
                return None;
            }
            let input = tool
                .input
                .as_deref()
                .and_then(|input| serde_json::from_str::<Value>(input).ok());
            let foreground = input.as_ref().and_then(Value::as_object).is_some_and(|input| {
                input
                    .get("run_in_background")
                    .is_none_or(|value| value.as_bool() == Some(false))
            });
            (!foreground).then_some(tool.tool_call_id.as_str())
        })
    }

    pub(super) fn is_child_session(&self, session_id: &str) -> bool {
        self.agent_index(session_id).is_some()
            || self.state.session_id.as_deref().is_some_and(|root| root != session_id)
    }

    pub(super) fn agent_index(&self, session_id: &str) -> Option<usize> {
        self.items.items.iter().position(
            |item| matches!(&item.kind, CoordinatorChatItemKind::Agent(agent) if agent.session_id == session_id),
        )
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
        if matches!(
            kind,
            "subagent_spawned" | "subagent_state_update" | "subagent_launch_update"
        ) {
            let Some(session_id) = update["subagentSessionId"].as_str() else {
                tracing::warn!(seq = record.seq, kind, fields = ?update.as_object().map(|value| value.keys().collect::<Vec<_>>()),
                    "unrecognized coordinator subagent lifecycle shape: missing session id");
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
                    _ => {
                        tracing::warn!(seq = record.seq, state = %self.redact_and_bound(&update["state"].to_string()),
                            "unrecognized coordinator subagent lifecycle state");
                        CoordinatorChatAgentStatus::Unknown
                    }
                };
                let item = &mut self.items.items[idx];
                if let CoordinatorChatItemKind::Agent(agent) = &mut item.kind {
                    agent.status = status;
                    let terminal = matches!(
                        status,
                        CoordinatorChatAgentStatus::Completed
                            | CoordinatorChatAgentStatus::Failed
                            | CoordinatorChatAgentStatus::Stopped
                    );
                    if terminal {
                        agent.ended_ts_ms.get_or_insert(record.ts_ms);
                        if let Some(duration) = update["durationMs"].as_u64() {
                            agent.duration_ms = Some(duration);
                        }
                    } else {
                        agent.ended_ts_ms = None;
                        agent.duration_ms = None;
                    }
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
