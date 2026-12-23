//! A worker run's conversation, in the coordinator chat's item vocabulary.
//!
//! The engine serves it for runs that have no terminal interface of their own.
//! Messages to the worker and interrupts use `ProbeRun` and
//! `InterruptWorkerPane`; nothing here writes to the worker.

use serde::{Deserialize, Serialize};

use super::{CoordinatorChatConnectionState, CoordinatorChatInProgressMessage, CoordinatorChatItem};

/// A page of history, or a live update to merge into one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkerConversationView {
    /// In `seq` order. A live update carries only new or changed items; merge
    /// them by `id`.
    #[serde(default)]
    #[builder(default)]
    pub items: Vec<CoordinatorChatItem>,
    #[serde(default)]
    #[builder(default)]
    pub state: CoordinatorChatConnectionState,
    /// Live updates only: the run started a new journal, so discard the items
    /// held before merging these.
    #[serde(default)]
    #[builder(default)]
    pub reset: bool,
    /// The message the worker is streaming now. Replaces the previous one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress: Option<CoordinatorChatInProgressMessage>,
    /// History pages only: items older than the first one here exist. Ask for
    /// them with `before_seq` set to that item's `seq`.
    #[serde(default)]
    #[builder(default)]
    pub has_older: bool,
    /// The run's execution status, such as `running` or `completed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_status: Option<String>,
    /// Why there is no conversation to show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}
