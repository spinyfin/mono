//! Boss-owned vocabulary for the native SwiftUI coordinator chat panel.
//!
//! These types define the engine-to-app conversation projection: connection
//! state, ordered chat items, and the in-progress streaming snapshot/delta
//! shapes. They are Boss's own vocabulary rather than ACP's schema so the
//! wire contract with the app stays stable if the underlying backend changes.

use serde::{Deserialize, Serialize};

/// Authentication state reported by the coordinator's agent backend.
///
/// Account notifications from the adapter carry signed-in identity details
/// (email, organization, plan). Only the coarse state crosses into Boss's
/// vocabulary; account content is never stored here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatAuthState {
    #[default]
    Unknown,
    Authenticated,
    Authenticating,
    Unauthenticated,
    #[serde(other)]
    Other,
}

/// High-level activity phase of the coordinator chat session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum CoordinatorChatConnectionPhase {
    #[default]
    Starting,
    Initializing,
    Idle,
    Working,
    WaitingForPermission,
    Failed {
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

/// Connection and session state reduced from the coordinator's wire journal.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatConnectionState {
    #[serde(default)]
    #[builder(default)]
    pub auth_state: CoordinatorChatAuthState,
    #[serde(default)]
    #[builder(default)]
    pub cancel_requested: bool,
    #[serde(default)]
    #[builder(default)]
    pub last_seq: u64,
    #[serde(default)]
    #[builder(default)]
    pub phase: CoordinatorChatConnectionPhase,
    #[serde(default)]
    #[builder(default)]
    pub supports_async_tasks: bool,
    #[serde(default)]
    #[builder(default)]
    pub supports_background_subagents: bool,
    #[serde(default)]
    #[builder(default)]
    pub supports_native_subagent_launch_mode: bool,
    #[serde(default)]
    #[builder(default)]
    pub supports_session_context_limit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<CoordinatorChatUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_retry: Option<CoordinatorChatApiRetry>,
}

/// Latest API retry during an open coordinator turn; cleared on progress or completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatApiRetry {
    pub attempt: u64,
    pub max_retries: u64,
    pub retry_delay_ms: u64,
    pub message: String,
}

/// The "show from here" point of a cleared chat. Clearing changes only what
/// the chat shows: every record stays on disk and in the running session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatClearPoint {
    /// Items created at or before this time are hidden.
    pub cleared_before_ms: u64,
    /// Items that were still live when the chat was cleared (an unanswered
    /// question, a reply still arriving, a running agent) and so stay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<CoordinatorChatKeptItem>,
}

/// One item a [`CoordinatorChatClearPoint`] does not hide. Item ids repeat
/// across sessions, so the creation time is part of the identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatKeptItem {
    pub item_id: String,
    pub ts_ms: u64,
}

impl CoordinatorChatClearPoint {
    pub fn shows(&self, item_id: &str, ts_ms: u64) -> bool {
        ts_ms > self.cleared_before_ms
            || self
                .kept
                .iter()
                .any(|kept| kept.ts_ms == ts_ms && kept.item_id == item_id)
    }
}

/// What one conversation currently shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoordinatorChatView {
    /// Moves on every clear and restore, so a client can tell that what it
    /// holds no longer matches.
    pub revision: u64,
    /// `None` while the whole history is shown.
    pub point: Option<CoordinatorChatClearPoint>,
}

impl CoordinatorChatView {
    pub fn cleared(&self) -> bool {
        self.point.is_some()
    }

    pub fn shows(&self, item_id: &str, ts_ms: u64) -> bool {
        self.point.as_ref().is_none_or(|point| point.shows(item_id, ts_ms))
    }

    pub fn retain(&self, items: &mut Vec<CoordinatorChatItem>) {
        items.retain(|item| self.shows(&item.id, item.ts_ms));
    }

    pub fn state(&self) -> CoordinatorChatClearState {
        CoordinatorChatClearState {
            cleared: self.cleared(),
            revision: self.revision,
        }
    }
}

/// The part of a [`CoordinatorChatView`] an app needs to draw it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatClearState {
    pub cleared: bool,
    pub revision: u64,
}

/// Snapshot of a message currently being streamed by the coordinator.
///
/// Streaming text is not stored per chunk in the completed item list; this
/// snapshot carries only the redacted prefix that is safe to expose (excluding
/// any held-back credential-redaction tail).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatInProgressMessage {
    /// Stable item id that the finalized message item will carry once complete.
    pub item_id: String,
    /// Journal sequence number of the first chunk in this message.
    pub started_seq: u64,
    /// Latest journal sequence number that contributed to this snapshot.
    pub updated_seq: u64,
    /// Role of the streaming message (typically `Coordinator`).
    pub role: CoordinatorChatMessageRole,
    /// Redacted text accumulated so far that is safe to display.
    pub text: String,
}

/// One ordered item in the coordinator conversation projection.
///
/// Item ids and ordering derive from journal sequence numbers (`seq`), so a
/// fetch after a sequence number is stable across engine restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorChatItem {
    /// Deterministic id derived from the journal sequence number that created the item.
    pub id: String,
    /// Journal sequence number that created this item (ordering key).
    pub seq: u64,
    /// Latest journal sequence number that created or mutated this item.
    pub updated_seq: u64,
    /// Wall-clock milliseconds from the creating journal record (display only).
    pub ts_ms: u64,
    /// Typed payload for this item.
    pub kind: CoordinatorChatItemKind,
}

/// Declares [`CoordinatorChatItemKind`] and a payload-free
/// [`CoordinatorChatItemKindTag`] `ALL` list from one variant list, so a new
/// item kind cannot be left out of iteration used by redaction tests.
macro_rules! coordinator_chat_item_kind {
    (@emit
        [$($kind_vars:tt)*]
        [$($tag_vars:tt)*]
        [$($all:tt)*]
        [$($match_arms:tt)*]
    ) => {
        /// Discriminated payload for a [`CoordinatorChatItem`].
        ///
        /// Unrecognized item types deserialize to [`Self::Unknown`] so an older
        /// app renders a future item kind as a collapsed generic row without
        /// failing decode.
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum CoordinatorChatItemKind {
            $($kind_vars)*
        }

        /// Payload-free discriminator for [`CoordinatorChatItemKind`].
        ///
        /// `ALL` is generated from the same variant list as the payload enum,
        /// so adding a chat item kind is a compile error until every consumer
        /// that iterates kinds (credential redaction in particular) covers it.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum CoordinatorChatItemKindTag {
            $($tag_vars)*
        }

        impl CoordinatorChatItemKindTag {
            /// Every item kind, generated from the enum definition.
            pub const ALL: &'static [Self] = &[$($all)*];
        }

        impl CoordinatorChatItemKind {
            /// Payload-free discriminator for this item.
            pub fn tag(&self) -> CoordinatorChatItemKindTag {
                match self {
                    $($match_arms)*
                }
            }
        }
    };

    (@parse
        [$($kind_vars:tt)*]
        [$($tag_vars:tt)*]
        [$($all:tt)*]
        [$($match_arms:tt)*]
        $(#[$vm:meta])* $variant:ident ( $payload:ty ), $($rest:tt)*
    ) => {
        coordinator_chat_item_kind! {
            @parse
            [$($kind_vars)* $(#[$vm])* $variant($payload),]
            [$($tag_vars)* $variant,]
            [$($all)* Self::$variant,]
            [$($match_arms)* Self::$variant(_) => CoordinatorChatItemKindTag::$variant,]
            $($rest)*
        }
    };

    (@parse
        [$($kind_vars:tt)*]
        [$($tag_vars:tt)*]
        [$($all:tt)*]
        [$($match_arms:tt)*]
        $(#[$vm:meta])* $variant:ident, $($rest:tt)*
    ) => {
        coordinator_chat_item_kind! {
            @parse
            [$($kind_vars)* $(#[$vm])* $variant,]
            [$($tag_vars)* $variant,]
            [$($all)* Self::$variant,]
            [$($match_arms)* Self::$variant => CoordinatorChatItemKindTag::$variant,]
            $($rest)*
        }
    };

    (@parse
        [$($kind_vars:tt)*]
        [$($tag_vars:tt)*]
        [$($all:tt)*]
        [$($match_arms:tt)*]
    ) => {
        coordinator_chat_item_kind! {
            @emit
            [$($kind_vars)*]
            [$($tag_vars)*]
            [$($all)*]
            [$($match_arms)*]
        }
    };

    ( $($input:tt)* ) => {
        coordinator_chat_item_kind! {
            @parse [] [] [] [] $($input)*
        }
    };
}

coordinator_chat_item_kind! {
    Message(CoordinatorChatMessageItem),
    Thought(CoordinatorChatThoughtItem),
    ToolCall(CoordinatorChatToolCallItem),
    Agent(CoordinatorChatAgentItem),
    PermissionRequest(CoordinatorChatPermissionRequestItem),
    TurnBoundary(CoordinatorChatTurnBoundaryItem),
    Notice(CoordinatorChatNoticeItem),
    Usage(CoordinatorChatUsage),
    #[serde(other)]
    Unknown,
}

/// Incremental redacted text delta for an in-progress streamed message.
///
/// `offset` is the UTF-8 byte offset within the accumulated safe redacted text
/// at which `text` appends, letting the app detect dropped pushes and re-fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatMessageDelta {
    /// Stable item id matching [`CoordinatorChatInProgressMessage::item_id`].
    pub item_id: String,
    /// Journal sequence number of the record that produced this delta.
    pub seq: u64,
    /// UTF-8 byte offset in the accumulated safe text where `text` starts.
    pub offset: usize,
    /// Newly safe-to-display redacted UTF-8 text appended at `offset`.
    pub text: String,
}

/// An image stored beneath a coordinator generation directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatMessageImage {
    /// Path relative to the coordinator generation directory.
    pub path: String,
    /// Validated image MIME type.
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Original filename, with credentials redacted.
    pub filename: Option<String>,
    /// Size of the stored image in raw bytes.
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Validated image width in pixels.
    pub pixel_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Validated image height in pixels.
    pub pixel_height: Option<u32>,
}

/// A completed conversational message block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatMessageItem {
    pub role: CoordinatorChatMessageRole,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Images stored with this message, in attachment order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub images: Vec<CoordinatorChatMessageImage>,
    /// True for engine control messages (reset request, handoff
    /// authorization) that are delivered to the coordinator session but are
    /// not meant for the human reader. Set from the engine's own record of the
    /// prompt's origin, never from the message text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub hidden_from_chat: bool,
}

/// Who produced a conversational message item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatMessageRole {
    Operator,
    Coordinator,
    Engine,
    Peer,
    #[serde(other)]
    Unknown,
}

/// One-line or divider notice in the conversation timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatNoticeItem {
    pub notice_kind: CoordinatorChatNoticeKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
}

/// Category of a [`CoordinatorChatNoticeItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatNoticeKind {
    SessionStarted,
    Compaction,
    Error,
    LoginRequired,
    Info,
    #[serde(other)]
    Unknown,
}

/// One selectable option presented on a permission request card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatPermissionOption {
    pub option_id: String,
    pub option_kind: CoordinatorChatPermissionOptionKind,
    pub name: String,
}

/// Semantic category of a [`CoordinatorChatPermissionOption`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatPermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    #[default]
    #[serde(other)]
    Other,
}

/// A permission request issued by the agent, together with its resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatPermissionRequestItem {
    /// Agent-assigned JSON-RPC request id (stringified for wire transport).
    pub request_id: String,
    pub options: Vec<CoordinatorChatPermissionOption>,
    pub resolution: CoordinatorChatPermissionResolution,
    pub title: String,
    #[serde(default)]
    #[builder(default)]
    pub tool_kind: CoordinatorChatToolKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Lifecycle state of a [`CoordinatorChatPermissionRequestItem`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CoordinatorChatPermissionResolution {
    #[default]
    Pending,
    Selected {
        option_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_name: Option<String>,
    },
    /// Resolved without an operator choice, either because the turn was
    /// cancelled by the client or because the agent withdrew the request with
    /// `$/cancel_request` (`withdrawn = true`). Both render as cancelled.
    Cancelled {
        #[serde(default)]
        withdrawn: bool,
    },
    #[serde(other)]
    Unknown,
}

/// A collapsed reasoning / thought block produced by the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatThoughtItem {
    pub text: String,
}

/// A generic tool call row with bounded, redacted input and output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatToolCallItem {
    pub tool_call_id: String,
    #[serde(default)]
    #[builder(default)]
    pub blocked_by_auto_mode: bool,
    #[serde(default)]
    #[builder(default)]
    pub status: CoordinatorChatToolStatus,
    pub title: String,
    #[serde(default)]
    #[builder(default)]
    pub tool_kind: CoordinatorChatToolKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_execution_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
}

/// Broad category of a tool invocation for icon and row treatment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    #[default]
    #[serde(other)]
    Other,
}

/// Execution status of a [`CoordinatorChatToolCallItem`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatToolStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
    #[serde(other)]
    Unknown,
}

/// Marks the completion of a prompt turn or an agent-started autonomous turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatTurnBoundaryItem {
    /// True when the turn was opened by the adapter's `async_task_spawned`
    /// (`taskType: "turn"`) extension rather than a client `session/prompt`.
    #[serde(default)]
    pub agent_initiated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Populated from the turn's last `usage_update` (`_meta._claude/origin`),
    /// which may arrive after the turn closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CoordinatorChatTurnOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Redacted source metadata, including sender and message body, encoded as JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_detail: Option<String>,
}

/// What triggered a coordinator turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatTurnOrigin {
    Human,
    Engine,
    Peer,
    TaskNotification,
    #[serde(other)]
    Unknown,
}

/// Provenance of [`CoordinatorChatUsage::size`] when reported by the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatContextLimitKind {
    /// Point at which automatic context compaction fires (e.g. Claude Code's
    /// `autoCompactThreshold`).
    AutoCompact,
    /// Raw context window size when no auto-compaction threshold applies or is
    /// reported (e.g. auto-compaction disabled, or only model window known).
    ContextWindow,
    #[serde(other)]
    Unknown,
}

/// Context window and cost snapshot reported by the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatUsage {
    pub size: u64,
    pub used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_kind: Option<CoordinatorChatContextLimitKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// A native child session, updated in place by the adapter's lifecycle events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatAgentItem {
    pub session_id: String,
    pub name: String,
    #[serde(default)]
    #[builder(default)]
    pub launch_mode: CoordinatorChatAgentLaunchMode,
    pub status: CoordinatorChatAgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ts_ms: Option<u64>,
    /// Authoritative SDK duration, independent of wire delivery latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_activity: Option<String>,
}

/// Launch mode reported by the adapter; never inferred from child lifetime.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatAgentLaunchMode {
    Foreground,
    Background,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Lifecycle status; Unknown covers non-terminal or unrecognised adapter states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatAgentStatus {
    Running,
    Completed,
    Failed,
    Stopped,
    #[serde(other)]
    Unknown,
}

/// Query parameters for [`crate::FrontendRequest::GetCoordinatorConversation`].
/// Serialized flat beside `type` on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorConversationRequest {
    /// Opaque pagination cursor returned as `next_cursor` by a previous page
    /// to fetch older entries within the same `--since` window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// Optional case-insensitive substring filter applied after redaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grep: Option<String>,
    /// Maximum number of entries in this page (default 50, capped at 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Optional response text byte ceiling (capped by the engine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u32>,
    /// Start of the window as Unix epoch seconds. Defaults to 24 hours ago.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_secs: Option<i64>,
}

/// Speaker role for a redacted interactive coordinator conversation entry
/// returned by [`crate::FrontendRequest::GetCoordinatorConversation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorConversationRole {
    Owner,
    Coordinator,
    #[serde(other)]
    Unknown,
}

impl CoordinatorConversationRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Coordinator => "coordinator",
            Self::Unknown => "unknown",
        }
    }
}

/// One redacted owner or coordinator conversational message returned to the
/// background coordinator. Never carries tool calls, tool output, or system/hook text.
///
/// `text` is kept in-memory so the engine can build the nonce-fenced body; JSON
/// omits it so `--json` cannot emit an unfenced copy of the message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorConversationEntry {
    pub role: CoordinatorConversationRole,
    #[serde(default, skip_serializing)]
    pub text: String,
    pub timestamp: String,
    #[serde(default)]
    #[builder(default)]
    pub truncated: bool,
    pub ts_ms: u64,
}

/// One durable coordinator chat item projected from perpetual `WorkDb` history.
///
/// Keyed by stable cross-session `item_uid` (`<session_id>:<item_id>`) so
/// scrolling back across restarts, resets, rotations, and driver switches
/// preserves identity independently of `GenerationStore` pruning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatHistoricalItem {
    pub item_uid: String,
    pub session_id: String,
    pub turn_uid: String,
    /// True on the first item of a turn that began immediately after a context
    /// compaction boundary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub compaction_before: bool,
    /// Creation timestamp (Unix epoch milliseconds).
    pub created_at_ms: u64,
    /// Redacted chat item payload.
    pub item: CoordinatorChatItem,
    /// Monotonic item sequence within `session_id`.
    pub item_seq: u64,
    /// Product ids attributed to the owning turn (empty when unscoped).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub product_ids: Vec<String>,
    /// Primary product attributed to the owning turn, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_product_id: Option<String>,
}

/// Canonical instance id of the primary desktop coordinator (`boss-coordinator`).
pub const MAIN_COORDINATOR_INSTANCE_ID: &str = "main";

/// Prefix of every paired device's coordinator instance id (`device:<id>`).
pub const DEVICE_INSTANCE_PREFIX: &str = "device:";

fn default_coordinator_instance_id() -> String {
    MAIN_COORDINATOR_INSTANCE_ID.to_owned()
}

/// Session-boundary metadata for one session appearing in a history page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatSessionDivider {
    pub session_id: String,
    /// Coordinator instance id owning this session (`"main"` or `"device:<id>"`).
    #[serde(default = "default_coordinator_instance_id")]
    #[builder(default = default_coordinator_instance_id())]
    pub instance_id: String,
    /// Coordinator driver (`"claude"` or `"codex"`).
    pub driver: String,
    /// Origin of this session (`"chat_generation"`, `"claude_transcript"`, or `"codex_transcript"`).
    pub source_kind: String,
    /// Session start timestamp (Unix epoch milliseconds).
    pub started_at_ms: u64,
    /// Session end timestamp (Unix epoch milliseconds), if ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    /// Native chat generation directory id, when `source_kind == "chat_generation"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    /// Active `coordinator.handoff` write id recorded at session start, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_write_id: Option<String>,
    /// Durable coordinator spawn token matching `CoordinatorTmuxRecord.spawn_token`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_token: Option<String>,
    /// `CoordinatorStartReason` slug recorded when this session started, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_reason: Option<String>,
}

/// One paged slice of the interactive coordinator's recent conversation,
/// redacted and framed as untrusted data by the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorConversationPage {
    #[serde(default)]
    #[builder(default)]
    pub entries: Vec<CoordinatorConversationEntry>,
    pub fenced_text: String,
    #[serde(default)]
    #[builder(default)]
    pub has_more: bool,
    pub since_epoch_secs: i64,
    #[serde(default)]
    #[builder(default)]
    pub total_matched: usize,
    #[serde(default)]
    #[builder(default)]
    pub truncated_by_size: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_item_kind_deserializes_to_unknown_variant() {
        let raw = json!({
            "id": "future-99",
            "seq": 99,
            "updated_seq": 99,
            "ts_ms": 1_795_000_000_000u64,
            "kind": {
                "type": "structured_card_v2",
                "work_item_id": "task_123",
            }
        });
        let item: CoordinatorChatItem = serde_json::from_value(raw).expect("unknown item kind must decode");
        assert_eq!(item.id, "future-99");
        assert_eq!(item.seq, 99);
        assert_eq!(item.kind, CoordinatorChatItemKind::Unknown);
        assert_eq!(item.kind.tag(), CoordinatorChatItemKindTag::Unknown);
    }

    #[test]
    fn tool_call_and_permission_items_round_trip() {
        let tool = CoordinatorChatItem {
            id: "tool-10".to_owned(),
            seq: 10,
            updated_seq: 12,
            ts_ms: 1_795_000_000_010,
            kind: CoordinatorChatItemKind::ToolCall(
                CoordinatorChatToolCallItem::builder()
                    .tool_call_id("toolu_1")
                    .title("boss product list --json")
                    .tool_kind(CoordinatorChatToolKind::Execute)
                    .status(CoordinatorChatToolStatus::Completed)
                    .tool_name("Bash")
                    .input(r#"{"command":"boss product list --json"}"#)
                    .output("```json\n[]\n```")
                    .build(),
            ),
        };
        let encoded = serde_json::to_value(&tool).unwrap();
        assert_eq!(encoded["kind"]["type"], "tool_call");
        assert_eq!(encoded["kind"]["tool_kind"], "execute");
        let decoded: CoordinatorChatItem = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, tool);

        let perm = CoordinatorChatItem {
            id: "perm-20".to_owned(),
            seq: 20,
            updated_seq: 22,
            ts_ms: 1_795_000_000_020,
            kind: CoordinatorChatItemKind::PermissionRequest(
                CoordinatorChatPermissionRequestItem::builder()
                    .request_id("0")
                    .title("touch probe.txt")
                    .tool_kind(CoordinatorChatToolKind::Execute)
                    .options(vec![CoordinatorChatPermissionOption {
                        option_id: "allow-once".to_owned(),
                        option_kind: CoordinatorChatPermissionOptionKind::AllowOnce,
                        name: "Yes".to_owned(),
                    }])
                    .resolution(CoordinatorChatPermissionResolution::Cancelled { withdrawn: true })
                    .build(),
            ),
        };
        let encoded = serde_json::to_value(&perm).unwrap();
        assert_eq!(encoded["kind"]["type"], "permission_request");
        assert_eq!(encoded["kind"]["resolution"]["status"], "cancelled");
        assert_eq!(encoded["kind"]["resolution"]["withdrawn"], true);
        let decoded: CoordinatorChatItem = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, perm);
    }

    #[test]
    fn turn_boundary_and_notice_round_trip() {
        let boundary = CoordinatorChatItem {
            id: "turn-44".to_owned(),
            seq: 44,
            updated_seq: 45,
            ts_ms: 1_795_000_000_044,
            kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                origin_detail: None,
                agent_initiated: true,
                error: None,
                origin: Some(CoordinatorChatTurnOrigin::TaskNotification),
                stop_reason: Some("completed".to_owned()),
            }),
        };
        let encoded = serde_json::to_value(&boundary).unwrap();
        assert_eq!(encoded["kind"]["type"], "turn_boundary");
        assert_eq!(encoded["kind"]["origin"], "task_notification");
        assert_eq!(
            serde_json::from_value::<CoordinatorChatItem>(encoded).unwrap(),
            boundary
        );

        let notice = CoordinatorChatItem {
            id: "notice-50".to_owned(),
            seq: 50,
            updated_seq: 51,
            ts_ms: 1_795_000_000_050,
            kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                notice_kind: CoordinatorChatNoticeKind::Compaction,
                text: "Context compacted (manual: 42602 -> 7073 tokens)".to_owned(),
                post_tokens: Some(7073),
                pre_tokens: Some(42602),
                trigger: Some("manual".to_owned()),
            }),
        };
        let encoded = serde_json::to_value(&notice).unwrap();
        assert_eq!(encoded["kind"]["type"], "notice");
        assert_eq!(encoded["kind"]["notice_kind"], "compaction");
        assert_eq!(serde_json::from_value::<CoordinatorChatItem>(encoded).unwrap(), notice);
    }

    #[test]
    fn usage_limit_kind_round_trips_and_tolerates_unknown_variants() {
        let auto_compact = CoordinatorChatUsage::builder()
            .size(367_000)
            .used(161_000)
            .limit_kind(CoordinatorChatContextLimitKind::AutoCompact)
            .model("claude-opus-4-6")
            .build();
        let encoded = serde_json::to_value(&auto_compact).unwrap();
        assert_eq!(encoded["limit_kind"], "auto_compact");
        assert_eq!(
            serde_json::from_value::<CoordinatorChatUsage>(encoded).unwrap(),
            auto_compact
        );

        let omitted = CoordinatorChatUsage::builder().size(0).used(161_000).build();
        let omitted_json = serde_json::to_value(&omitted).unwrap();
        assert!(omitted_json.get("limit_kind").is_none());
        assert_eq!(
            serde_json::from_value::<CoordinatorChatUsage>(omitted_json).unwrap(),
            omitted
        );

        let future: CoordinatorChatUsage = serde_json::from_value(json!({
            "size": 500_000,
            "used": 100_000,
            "limit_kind": "future_runtime_budget",
        }))
        .unwrap();
        assert_eq!(future.limit_kind, Some(CoordinatorChatContextLimitKind::Unknown));
    }
}
