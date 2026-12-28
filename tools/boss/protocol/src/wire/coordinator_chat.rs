//! Coordinator-chat RPC surface: the one request, its result, and the
//! topic-update body published on [`crate::TOPIC_COORDINATOR_CHAT`].
//!
//! Re-exported from `wire`. Chat *items* (messages, tool calls, notices) live
//! in [`crate::types::coordinator_chat`]; this module is the engine-to-app
//! control and push envelope around them.

use serde::{Deserialize, Serialize};

use crate::{
    CoordinatorChatConnectionState, CoordinatorChatHistoricalItem, CoordinatorChatInProgressMessage,
    CoordinatorChatItem, CoordinatorChatItemThreadTags, CoordinatorChatMessageDelta, CoordinatorChatSessionDivider,
    CoordinatorThreadSummary,
};

/// One operation on [`crate::FrontendRequest::CoordinatorChat`].
///
/// Flattened onto the request with tag `op`, so the wire form is
/// `{"type":"coordinator_chat","op":"send",…}` rather than a nested
/// `operation` object. App-only at the tier gate and again in the handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CoordinatorChatOperation {
    /// Queue an operator message. `client_message_id` is the app's idempotency
    /// key for this send; attachments are local file paths, not base64.
    Send {
        text: String,
        client_message_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<CoordinatorChatSendAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_thread_id: Option<String>,
        /// Explicitly wait for the active turn to finish instead of steering it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queue_only: bool,
    },
    /// Cancel the in-flight coordinator turn (`session/cancel`).
    Cancel,
    /// Hide everything the chat shows now (`cleared: true`), or bring the
    /// hidden history back. The session itself is not touched.
    SetCleared {
        cleared: bool,
    },
    /// Withdraw only this generation's still-queued operator message. Safe to retry.
    WithdrawMessage {
        generation: String,
        client_message_id: String,
    },
    /// Choose one option on a pending permission request.
    AnswerPermission {
        request_id: String,
        option_id: String,
    },
    /// Return the conversation items created or changed after journal record
    /// `after_seq` (items with `updated_seq > after_seq`, so a tool call
    /// started before that record and finished after it is included), plus the
    /// current connection state and any in-progress streaming snapshot.
    /// Local send-failure notices are always included with stable ids because
    /// they do not advance the host journal cursor.
    Fetch {
        after_seq: u64,
    },
    /// Return a cursor-paginated page of durable cross-session history from
    /// `WorkDb` strictly older than `before_cursor`, optionally scoped to
    /// `product_id`.
    FetchHistory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default)]
        limit: u32,
    },
    /// Omitted product defaults to the app's selected product.
    ListThreads {
        #[serde(default)]
        product_id: Option<String>,
        #[serde(default)]
        include_closed: bool,
        #[serde(default)]
        search: Option<String>,
    },
    CloseThread {
        thread_id: String,
    },
    ReopenThread {
        thread_id: String,
    },
    /// With no thread id, mark threads in the selected product seen.
    MarkThreadSeen {
        thread_id: Option<String>,
        seen_ts_ms: u64,
    },
}

/// A file the app named in a send. The engine validates and stores it; the
/// existing work-item attachment store is not used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatSendAttachment {
    pub path: String,
}

/// An operator message Stop took out of the queue so the app can put it
/// back in the composer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatReturnedDraft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    pub text: String,
    /// Images stored with this message, in attachment order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::CoordinatorChatMessageImage>,
}

/// Snapshot returned by [`CoordinatorChatOperation::Fetch`].
///
/// Boxed inside [`CoordinatorChatOutcome::Fetch`] so that enum stays within
/// clippy's `large_enum_variant` budget; serde output is identical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorChatFetchOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_queue: Option<CoordinatorChatMessageQueue>,
    pub generation: String,
    pub items: Vec<CoordinatorChatItem>,
    pub last_seq: u64,
    pub state: CoordinatorChatConnectionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress: Option<CoordinatorChatInProgressMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub threads: Vec<CoordinatorThreadSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub item_threads: Vec<CoordinatorChatItemThreadTags>,
    /// Absent when the engine cannot clear the chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear: Option<crate::CoordinatorChatClearState>,
}

/// Authoritative queue reconciliation, including durable cancellation tombstones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatMessageQueue {
    pub withdrawal_enabled: bool,
    pub queued_client_message_ids: Vec<String>,
    pub withdrawn_client_message_ids: Vec<String>,
}

/// One page of durable cross-session conversation history returned by
/// [`CoordinatorChatOperation::FetchHistory`].
///
/// Boxed inside [`CoordinatorChatOutcome::History`] so that enum stays within
/// clippy's `large_enum_variant` budget; serde output is identical.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorChatHistoryPage {
    #[serde(default)]
    pub items: Vec<CoordinatorChatHistoricalItem>,
    #[serde(default)]
    pub session_dividers: Vec<CoordinatorChatSessionDivider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_threads: Vec<CoordinatorChatItemThreadTags>,
}

/// Outcome of [`crate::FrontendRequest::CoordinatorChat`], carried on
/// [`crate::FrontendEvent::CoordinatorChatResult`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordinatorChatOutcome {
    /// The chat backend is not running. The panel shows `reason` and offers
    /// switching to the terminal coordinator.
    BackendNotRunning { reason: String },
    /// The send was accepted into the intent log under `client_message_id`.
    Sent { client_message_id: String },
    MessageWithdrawal {
        generation: String,
        client_message_id: String,
        status: CoordinatorChatWithdrawalStatus,
    },
    /// No part of the send was queued; the indices identify rejected composer chips.
    AttachmentsRejected {
        client_message_id: String,
        rejections: Vec<CoordinatorChatAttachmentRejection>,
    },
    /// The in-flight turn was cancelled, or there was nothing to cancel.
    /// Operator messages that were still queued are in `returned_to_composer`
    /// so the app can put them back in the composer; the field is omitted
    /// when there are none, so an empty cancel stays `{"type":"cancelled"}`.
    Cancelled {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        returned_to_composer: Vec<CoordinatorChatReturnedDraft>,
    },
    /// The named permission request was answered with the chosen option.
    PermissionAnswered { request_id: String },
    /// Snapshot of items after the requested sequence number.
    Fetch(Box<CoordinatorChatFetchOutcome>),
    /// Cursor-paginated page of durable cross-session conversation history.
    History(Box<CoordinatorChatHistoryPage>),
    /// What the chat shows after [`CoordinatorChatOperation::SetCleared`].
    ClearState(crate::CoordinatorChatClearState),
    /// Thread list or the snapshots changed by a thread mutation.
    Threads {
        threads: Vec<CoordinatorThreadSummary>,
        threads_enabled: bool,
    },
}

/// A withdrawal never interrupts a dispatched prompt or reports it as cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorChatWithdrawalStatus {
    Withdrawn,
    AlreadyDispatched,
    NotFound,
}

impl CoordinatorChatOutcome {
    /// Stop outcome carrying the operator drafts that were still queued.
    pub fn cancelled(drafts: impl IntoIterator<Item = (Option<String>, String)>) -> Self {
        Self::Cancelled {
            returned_to_composer: drafts
                .into_iter()
                .map(|(client_message_id, text)| CoordinatorChatReturnedDraft {
                    images: Vec::new(),
                    client_message_id,
                    text,
                })
                .collect(),
        }
    }
}

/// Body of a [`crate::TopicEventPayload::CoordinatorChat`] push: one
/// generation plus either a completed item, a streaming delta, or a
/// connection-state change.
///
/// A failed start is a state change whose phase is
/// [`crate::CoordinatorChatConnectionPhase::Failed`] with the reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordinatorChatTopicUpdate {
    Item {
        item: CoordinatorChatItem,
    },
    Delta {
        delta: CoordinatorChatMessageDelta,
    },
    State {
        state: CoordinatorChatConnectionState,
    },
    /// The chat was cleared or restored, possibly on another device.
    ClearState {
        clear: crate::CoordinatorChatClearState,
    },
    Threads {
        upserted: Vec<CoordinatorThreadSummary>,
        removed_ids: Vec<String>,
        /// Each removed id that was merged away, mapped to the surviving thread.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        merged_ids: std::collections::BTreeMap<String, String>,
        item_threads: Vec<CoordinatorChatItemThreadTags>,
        threads_enabled: bool,
    },
}

/// One invalid attachment, identified by its index in the submitted list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatAttachmentRejection {
    /// Zero-based position in the submitted attachment list.
    pub attachment_index: usize,
    pub reason: CoordinatorChatAttachmentRejectionReason,
}

/// Typed errors for inline composer feedback. No local paths are exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordinatorChatAttachmentRejectionReason {
    /// The submitted batch exceeds the attachment count limit.
    TooManyAttachments {
        max_attachments: usize,
    },
    /// The batch exceeds the raw or encoded message budget.
    TotalTooLarge {
        max_bytes: u64,
    },
    FileAccess,
    NotRegularFile,
    UnsupportedFormat,
    TooLarge {
        max_bytes: u64,
    },
    InvalidDimensions {
        max_dimension: u32,
    },
}
