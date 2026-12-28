//! Durable turn attribution: the active-thread filter a send was made under,
//! and a pure projection of the reduced conversation into turn spans, subagent
//! launches and foreground execution evidence.
//!
//! Turn boundaries follow [`crate::history_import`] so spans and durable
//! history turns agree on item grouping, with boundary-only autonomous turns
//! also retained here so their origin metadata survives in attribution
//! snapshots. Item and turn ids are local to one generation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use boss_protocol::{
    CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorChatMessageRole, CoordinatorChatToolKind, CoordinatorChatToolStatus, CoordinatorChatTurnOrigin,
};
use serde::{Deserialize, Serialize};

use crate::history_import::{build_segments_with_redaction, is_work_notice};

const HEADER_PREFIX: &str = "[Active UI thread filter: ";
/// Prefix of a sibling handoff delta header attached to an outbound wire prompt.
pub const SIBLING_HANDOFF_DELTA_PREFIX: &str = "[Boss handoff update write_id=";
/// Prefix of a structured shared-facts / carry-over delta header attached to an outbound wire prompt.
pub const STRUCTURED_HANDOFF_DELTA_PREFIX: &str = "[Boss shared facts update";
/// Opening delimiter around structured fact and carry-over delta content.
pub const STRUCTURED_DELTA_BEGIN_MARKER: &str = "\n--- updates begin ---\n";
/// Closing delimiter around structured fact and carry-over delta content.
pub const STRUCTURED_DELTA_END_MARKER: &str = "\n--- updates end ---\n";
/// Closing sentence of a sibling handoff delta notice.
pub const SIBLING_HANDOFF_DELTA_FOOTER: &str = "This notice needs no reply and is not a reason to write the handoff.";
const MAX_HEADER_TITLE_CHARS: usize = 120;
const MAX_HEADER_REF_CHARS: usize = 80;
const MAX_HEADER_LINKS: usize = 8;

/// The UI thread filter that was active when a message was sent. Persisted with
/// the queued intent so a recovered dispatch reproduces the same wire prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveThreadFilter {
    pub thread_id: String,
    pub title: String,
    /// Linked work, already rendered as `<kind> <id>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked: Vec<String>,
}

impl ActiveThreadFilter {
    /// The one-line header prepended to the dispatched wire prompt only.
    pub fn wire_header(&self) -> String {
        let title = sanitize(&self.title, MAX_HEADER_TITLE_CHARS);
        let id = sanitize(&self.thread_id, MAX_HEADER_REF_CHARS);
        let linked = self
            .linked
            .iter()
            .take(MAX_HEADER_LINKS)
            .map(|link| sanitize(link, MAX_HEADER_REF_CHARS))
            .collect::<Vec<_>>()
            .join(", ");
        if linked.is_empty() {
            format!("{HEADER_PREFIX}\"{title}\" ({id})]")
        } else {
            format!("{HEADER_PREFIX}\"{title}\" ({id}, linked: {linked})]")
        }
    }
}

/// Collapses `value` to one line that cannot close or forge a header.
fn sanitize(value: &str, max_chars: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| match c {
            '[' | ']' | '"' | '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

/// Removes leading engine-injected wire headers (active thread filter and/or
/// sibling handoff delta notice) from text read back out of a driver
/// transcript, which records the wire prompt rather than the operator's text.
pub fn strip_wire_header(mut text: &str) -> &str {
    loop {
        if let Some(rest) = strip_thread_filter_header(text) {
            text = rest;
            continue;
        }
        if let Some(rest) = strip_sibling_handoff_delta(text) {
            text = rest;
            continue;
        }
        return text;
    }
}

fn strip_thread_filter_header(text: &str) -> Option<&str> {
    if !text.starts_with(HEADER_PREFIX) {
        return None;
    }
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    first.ends_with(']').then_some(rest)
}

fn strip_sibling_handoff_delta(text: &str) -> Option<&str> {
    let is_structured = text.starts_with(STRUCTURED_HANDOFF_DELTA_PREFIX);
    if !is_structured && !text.starts_with(SIBLING_HANDOFF_DELTA_PREFIX) {
        return None;
    }
    let first_footer = text.find(SIBLING_HANDOFF_DELTA_FOOTER)?;
    let footer_search = if is_structured
        && let Some(begin) = text.find(STRUCTURED_DELTA_BEGIN_MARKER)
        && begin < first_footer
    {
        let diff = &text[begin..];
        &diff[diff.find(STRUCTURED_DELTA_END_MARKER)? + STRUCTURED_DELTA_END_MARKER.len()..]
    } else if let Some(begin) = text.find("\n--- diff begins ---\n")
        && begin < first_footer
    {
        let end = "\n--- diff ends ---\n";
        let diff = &text[begin..];
        &diff[diff.find(end)? + end.len()..]
    } else {
        text
    };
    let footer_idx = footer_search.find(SIBLING_HANDOFF_DELTA_FOOTER)?;
    let after_footer = &footer_search[footer_idx + SIBLING_HANDOFF_DELTA_FOOTER.len()..];
    if let Some(rest) = after_footer.strip_prefix("\n\n") {
        Some(rest)
    } else if let Some(rest) = after_footer.strip_prefix('\n') {
        Some(rest)
    } else if after_footer.is_empty() {
        Some("")
    } else {
        None
    }
}

/// Runtime switch consulted at dispatch, including for already queued input.
#[derive(Clone)]
pub struct RuntimeGate(Arc<dyn Fn() -> bool + Send + Sync>);

impl RuntimeGate {
    pub fn new(enabled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(enabled))
    }

    pub fn enabled(&self) -> bool {
        (self.0)()
    }
}

impl Default for RuntimeGate {
    fn default() -> Self {
        Self::new(|| true)
    }
}

impl fmt::Debug for RuntimeGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RuntimeGate").field(&self.enabled()).finish()
    }
}

/// Runtime switch for thread-filter headers.
pub type ThreadFilterGate = RuntimeGate;

/// What a turn span was started by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    Operator,
    Engine,
    /// A peer message or a turn the agent started on its own.
    Autonomous,
    /// A standalone system notice.
    Notice,
}

/// One turn of the reduced conversation.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct TurnSpan {
    /// Id of the first item in the span.
    pub turn_id: String,
    pub item_ids: Vec<String>,
    /// False only for the newest span while its turn is still running.
    pub completed: bool,
    pub kind: TurnKind,
    pub client_message_id: Option<String>,
    pub active_thread_id: Option<String>,
    pub origin: Option<CoordinatorChatTurnOrigin>,
    /// Redacted origin metadata (task-notification ids, sender, body).
    pub origin_detail: Option<String>,
    /// Session that sent the first peer message in this span.
    pub peer_sender_session_id: Option<String>,
    /// Every `(item_id, sender_session_id)` pair for peer messages in this span,
    /// in item order. Preserves all senders when consecutive peer reports share
    /// a span.
    #[builder(default)]
    pub peer_senders: Vec<(String, String)>,
}

/// A native subagent and the turn that launched it.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct SubagentSnapshot {
    pub item_id: String,
    pub session_id: String,
    pub name: String,
    pub launch_mode: CoordinatorChatAgentLaunchMode,
    pub status: CoordinatorChatAgentStatus,
    pub parent_session_id: Option<String>,
    pub launch_turn_id: Option<String>,
}

/// An `Agent`/`Task` tool call that launched work in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundLaunch {
    pub item_id: String,
    pub tool_call_id: String,
    pub launch_turn_id: Option<String>,
}

/// A completed foreground `Execute` call made by the coordinator itself.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RootExecution {
    pub item_id: String,
    pub tool_call_id: String,
    pub turn_id: Option<String>,
    pub tool_name: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
    /// The item's `updated_seq`: changes whenever the call's payload does, so
    /// change detection need not read `input` / `output`.
    #[builder(default)]
    pub updated_seq: u64,
}

/// Point-in-time attribution view of one generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttributionSnapshot {
    pub turns: Vec<TurnSpan>,
    pub subagents: Vec<SubagentSnapshot>,
    pub background_launches: Vec<BackgroundLaunch>,
    pub root_executions: Vec<RootExecution>,
    pub bindings: ThreadBindings,
}

/// Which thread each filtered send belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadBindings {
    /// Prompt item id to thread id, for prompts already on the wire.
    pub by_prompt_item: BTreeMap<String, String>,
    /// Client message id to thread id, for prompts still waiting to be echoed.
    pub by_pending_message: BTreeMap<String, String>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct ProjectionInputs<'a> {
    pub(crate) items: &'a [CoordinatorChatItem],
    pub(crate) bindings: ThreadBindings,
    pub(crate) peer_senders: &'a BTreeMap<String, String>,
    pub(crate) background_tool_calls: &'a BTreeSet<String>,
    pub(crate) active_turn: bool,
    pub(crate) current_origin: Option<CoordinatorChatTurnOrigin>,
    pub(crate) current_origin_detail: Option<&'a str>,
}

pub(crate) fn project(inputs: ProjectionInputs<'_>) -> AttributionSnapshot {
    // Segmentation only: items here are already credential-redacted, and the
    // identity callback cannot fail. Retain boundary-only autonomous turns so
    // their origin metadata is preserved in the attribution snapshot.
    let segments =
        build_segments_with_redaction("", inputs.items, true, |raw| Ok(Some(raw.clone()))).unwrap_or_default();
    let count = segments.len();
    // Work notices are numbered after the turn they arrived in, which is still
    // the newest model turn.
    let newest = segments
        .iter()
        .rposition(|segment| !segment.items.first().is_some_and(|first| is_work_notice(&first.item)));
    let mut turns = Vec::with_capacity(count);
    let mut turn_of_item: BTreeMap<String, String> = BTreeMap::new();
    for (index, segment) in segments.into_iter().enumerate() {
        let Some(first) = segment.items.first() else {
            continue;
        };
        let turn_id = first.item_id.clone();
        let kind = match &first.item.kind {
            CoordinatorChatItemKind::Message(message) if message.role == CoordinatorChatMessageRole::Operator => {
                TurnKind::Operator
            }
            CoordinatorChatItemKind::Message(message) if message.role == CoordinatorChatMessageRole::Engine => {
                TurnKind::Engine
            }
            CoordinatorChatItemKind::Notice(_) if segment.items.len() == 1 => TurnKind::Notice,
            _ => TurnKind::Autonomous,
        };
        let boundary = segment.items.iter().find_map(|item| match &item.item.kind {
            CoordinatorChatItemKind::TurnBoundary(boundary) => Some(boundary),
            _ => None,
        });
        let completed = boundary.is_some()
            || kind == TurnKind::Notice
            || newest.is_some_and(|newest| index < newest)
            || !inputs.active_turn;
        let peer_senders: Vec<(String, String)> = segment
            .items
            .iter()
            .filter_map(|item| {
                inputs
                    .peer_senders
                    .get(&item.item_id)
                    .map(|sender| (item.item_id.clone(), sender.clone()))
            })
            .collect();
        let peer_sender = peer_senders.first().map(|(_, sender)| sender.clone());
        let (mut origin, origin_detail) = match boundary {
            Some(boundary) => (boundary.origin, boundary.origin_detail.clone()),
            None if !completed => (inputs.current_origin, inputs.current_origin_detail.map(str::to_owned)),
            None => (None, None),
        };
        if origin.is_none() {
            origin = match kind {
                TurnKind::Operator => Some(CoordinatorChatTurnOrigin::Human),
                TurnKind::Engine => Some(CoordinatorChatTurnOrigin::Engine),
                _ => peer_sender.as_ref().map(|_| CoordinatorChatTurnOrigin::Peer),
            };
        }
        let active_thread_id = segment
            .items
            .iter()
            .find_map(|item| inputs.bindings.by_prompt_item.get(&item.item_id).cloned());
        let item_ids = segment
            .items
            .iter()
            .map(|item| item.item_id.clone())
            .collect::<Vec<_>>();
        turn_of_item.extend(item_ids.iter().map(|id| (id.clone(), turn_id.clone())));
        turns.push(
            TurnSpan::builder()
                .turn_id(turn_id)
                .item_ids(item_ids)
                .completed(completed)
                .kind(kind)
                .maybe_client_message_id(segment.client_message_id)
                .maybe_active_thread_id(active_thread_id)
                .maybe_origin(origin)
                .maybe_origin_detail(origin_detail)
                .maybe_peer_sender_session_id(peer_sender)
                .peer_senders(peer_senders)
                .build(),
        );
    }

    let mut subagents = Vec::new();
    let mut background_launches = Vec::new();
    let mut root_executions = Vec::new();
    for item in inputs.items {
        let turn_id = turn_of_item.get(&item.id).cloned();
        match &item.kind {
            CoordinatorChatItemKind::Agent(agent) => subagents.push(
                SubagentSnapshot::builder()
                    .item_id(item.id.clone())
                    .session_id(agent.session_id.clone())
                    .name(agent.name.clone())
                    .launch_mode(agent.launch_mode)
                    .status(agent.status)
                    .maybe_parent_session_id(agent.parent_session_id.clone())
                    .maybe_launch_turn_id(turn_id)
                    .build(),
            ),
            CoordinatorChatItemKind::ToolCall(tool) => {
                let background = inputs.background_tool_calls.contains(&tool.tool_call_id);
                if background && matches!(tool.tool_name.as_deref(), Some("Agent" | "Task")) {
                    background_launches.push(BackgroundLaunch {
                        item_id: item.id.clone(),
                        tool_call_id: tool.tool_call_id.clone(),
                        launch_turn_id: turn_id.clone(),
                    });
                }
                if !background
                    && tool.tool_kind == CoordinatorChatToolKind::Execute
                    && !matches!(tool.tool_name.as_deref(), Some("BashOutput" | "TaskOutput"))
                    && tool.status == CoordinatorChatToolStatus::Completed
                    && tool.agent_session_id.is_none()
                    && tool.parent_tool_call_id.is_none()
                {
                    root_executions.push(
                        RootExecution::builder()
                            .item_id(item.id.clone())
                            .tool_call_id(tool.tool_call_id.clone())
                            .maybe_turn_id(turn_id)
                            .maybe_tool_name(tool.tool_name.clone())
                            .maybe_input(tool.input.clone())
                            .maybe_output(tool.output.clone())
                            .updated_seq(item.updated_seq)
                            .build(),
                    );
                }
            }
            _ => {}
        }
    }

    AttributionSnapshot {
        turns,
        subagents,
        background_launches,
        root_executions,
        bindings: inputs.bindings,
    }
}
