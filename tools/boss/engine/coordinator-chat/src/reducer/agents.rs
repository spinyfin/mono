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
        if let Some(sender_id) = sender_id {
            self.wire
                .peer_senders
                .insert(id.clone(), self.redactor.redact_str(sender_id));
        }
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

    /// Remembers `Agent`/`Task` tool calls launched in the background so a
    /// subsequent `task-notification` / `session-task` autonomous turn can
    /// carry the agent's launch description and tool-call id.
    pub(super) fn track_background_agent_launch(&mut self, item_idx: usize, raw_input: Option<&Value>, meta: &Value) {
        let Some(CoordinatorChatItemKind::ToolCall(tool)) = self.items.items.get(item_idx).map(|item| &item.kind)
        else {
            return;
        };
        let tool_call_id = tool.tool_call_id.clone();
        if raw_input
            .and_then(|value| value.get("run_in_background"))
            .and_then(Value::as_bool)
            == Some(true)
            || meta
                .pointer("/claudeCode/toolResponse/backgroundTaskId")
                .is_some_and(Value::is_string)
            || meta.pointer("/claudeCode/toolResponse/status").and_then(Value::as_str) == Some("async_launched")
            || meta
                .pointer("/claudeCode/toolResponse/isAsync")
                .and_then(Value::as_bool)
                == Some(true)
        {
            self.wire.background_tool_calls.insert(tool_call_id.clone());
        }
        if tool.status == CoordinatorChatToolStatus::Failed {
            self.wire
                .turns
                .pending_background_launches
                .retain(|launch| launch.tool_call_id != tool_call_id);
            return;
        }
        let is_agent_tool = matches!(tool.tool_name.as_deref(), Some("Agent" | "Task"))
            || meta.pointer("/jetbrains/air/subagent").and_then(Value::as_bool) == Some(true);
        let is_background = raw_input
            .and_then(|value| value.get("run_in_background"))
            .and_then(Value::as_bool)
            == Some(true)
            || meta.pointer("/claudeCode/toolResponse/status").and_then(Value::as_str) == Some("async_launched")
            || meta
                .pointer("/claudeCode/toolResponse/isAsync")
                .and_then(Value::as_bool)
                == Some(true);
        let input_desc = raw_input
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|desc| !desc.is_empty())
            .map(|desc| self.redact_and_bound(desc));
        let title_desc = {
            let trimmed = tool.title.trim();
            (!trimmed.is_empty() && !matches!(trimmed, "Task" | "Agent" | "Tool call")).then(|| trimmed.to_owned())
        };
        let description = input_desc.or(title_desc);
        let agent_id = meta
            .pointer("/claudeCode/toolResponse/agentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .or_else(|| tool.output.as_deref().and_then(extract_launched_agent_id))
            .map(|id| self.redactor.redact_str(id));

        if let Some(existing) = self
            .wire
            .turns
            .pending_background_launches
            .iter_mut()
            .find(|launch| launch.tool_call_id == tool_call_id)
        {
            if let Some(desc) = description {
                existing.description = Some(desc);
            }
            if let Some(id) = agent_id {
                existing.agent_id = Some(id);
            }
        } else if is_agent_tool && is_background {
            self.wire
                .turns
                .pending_background_launches
                .push(PendingBackgroundLaunch {
                    tool_call_id,
                    description,
                    agent_id,
                });
        }
    }

    /// Correlates a `task-notification` origin payload with an outstanding
    /// background agent launch, attaching its `toolCallId`, `agentId`, and
    /// launch `name` when matched.
    pub(super) fn correlate_background_launch(&mut self, origin_value: &mut Value) {
        let Some(obj) = origin_value.as_object_mut() else {
            return;
        };
        if self.wire.turns.pending_background_launches.is_empty() {
            return;
        }
        let body = obj
            .get("body")
            .or_else(|| obj.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(task_type) = extract_xml_tag(body, "task-type")
            && task_type != "local_agent"
        {
            return;
        }
        let mut candidate_ids: Vec<String> = [
            "toolCallId",
            "toolUseId",
            "tool-use-id",
            "agentId",
            "agent_id",
            "runId",
            "taskId",
        ]
        .iter()
        .filter_map(|key| non_empty_json_str(obj.get(*key)).map(str::to_owned))
        .collect();
        for tag in ["tool-use-id", "task-id"] {
            if let Some(val) = extract_xml_tag(body, tag) {
                candidate_ids.push(val.to_owned());
            }
        }

        let matched_idx = candidate_ids
            .iter()
            .find_map(|candidate| {
                self.wire.turns.pending_background_launches.iter().position(|launch| {
                    launch.tool_call_id == *candidate || launch.agent_id.as_deref() == Some(candidate.as_str())
                })
            })
            .or_else(|| {
                if self.wire.turns.pending_background_launches.len() != 1 {
                    return None;
                }
                let has_explicit_identity = ["agentId", "agent_id", "name", "sender", "server", "from"]
                    .iter()
                    .any(|key| non_empty_json_str(obj.get(*key)).is_some());
                let has_non_internal_producer = non_empty_json_str(obj.get("producer"))
                    .is_some_and(|producer| !producer.eq_ignore_ascii_case("session-task"));
                (!has_explicit_identity && !has_non_internal_producer).then_some(0)
            });

        let Some(idx) = matched_idx else {
            return;
        };
        let launch = self.wire.turns.pending_background_launches.remove(idx);
        if non_empty_json_str(obj.get("toolCallId")).is_none() {
            obj.insert("toolCallId".to_owned(), Value::String(launch.tool_call_id.clone()));
        }
        if non_empty_json_str(obj.get("agentId")).is_none() && non_empty_json_str(obj.get("agent_id")).is_none() {
            obj.insert("agentId".to_owned(), Value::String(launch.tool_call_id));
        }
        if non_empty_json_str(obj.get("name")).is_none()
            && let Some(desc) = launch.description
        {
            obj.insert("name".to_owned(), Value::String(desc));
        }
    }
}

fn non_empty_json_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn extract_xml_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(&close)?;
    let value = rest[..end].trim();
    (!value.is_empty()).then_some(value)
}

fn extract_launched_agent_id(output: &str) -> Option<&str> {
    output.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("agentId:")?.trim();
        let token = rest.split_whitespace().next()?;
        (!token.is_empty()).then_some(token)
    })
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
