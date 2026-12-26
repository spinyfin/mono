//! Unified chronological work-item history wire types — backs the macOS
//! History timeline and engine history queries (`GetWorkItemHistory`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::TaskCostReport;

/// Complete chronological history for a work item, its revision family, and
/// its bound PR.
///
/// `events` are ordered deterministically in ascending chronological order
/// (`occurred_at_epoch_s` ascending, with unknown-timestamp legacy events last
/// and, within one second, ledger rows in the order they were recorded). Clients
/// rendering newest-first reverse the list and group known timestamps by local
/// calendar day while keeping `occurred_at_epoch_s == None` in an undated
/// group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemHistory {
    /// Canonical id of the requested work item.
    pub work_item_id: String,
    /// Canonical id of the revision family's chain root (equals
    /// `work_item_id` when the requested item is not a revision).
    pub root_work_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_id: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub events: Vec<WorkItemHistoryEvent>,
    pub generated_at_epoch_s: i64,
    pub kind: String,
    pub name: String,
    pub summary: WorkItemHistorySummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

/// One normalized event in a work item's chronological timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemHistoryEvent {
    /// Stable, deterministic identity for this event across repeated reads.
    pub id: String,
    /// Work item within the family that this event pertains to (chain root or
    /// a specific revision).
    pub work_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_short_id: Option<i64>,
    pub kind: WorkItemHistoryEventKind,
    #[serde(default)]
    #[builder(default)]
    pub links: Vec<WorkItemHistoryLink>,
    /// Technical details kept separate from presentation sentences for
    /// expandable inspector UIs.
    #[serde(default)]
    #[builder(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// True when the stored timestamp is a migration backfill lower bound
    /// rather than the exact instant of the transition.
    #[serde(default)]
    #[builder(default)]
    pub timestamp_is_lower_bound: bool,
    /// Concise, human-readable sentence describing what happened.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<i64>,
    /// Normalized Unix epoch seconds. `None` when a legacy record has no
    /// trustworthy timestamp or an unparseable value (never fabricated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at_epoch_s: Option<i64>,
    /// UTC RFC 3339 representation of `occurred_at_epoch_s`, present if and
    /// only if `occurred_at_epoch_s` is `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at_rfc3339: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

// Keep iteration and the wire enum generated from the same declaration.
macro_rules! history_event_kinds {
    ($($kind:ident),+ $(,)?) => {
        /// Typed event classification for timeline icons, badges, and filtering.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum WorkItemHistoryEventKind { $($kind),+ }

        impl WorkItemHistoryEventKind {
            /// Every event kind, derived from the wire enum's source of truth.
            pub const ALL: &[Self] = &[$(Self::$kind),+];
        }
    };
}

history_event_kinds! {
   AttentionRaised,
   AttentionResolved,
   CiResult,
   DecisionRecorded,
   ExecutionAbandoned,
   MergeDeferred,
   MergeEnded,
   MergeNote,
   MergeQueued,
   MergeRequested,
   ParkScheduleChanged,
   PrDrafted,
   PrHeadUpdated,
   PrMerged,
   PrOpened,
   PrPublished,
   PrReturnedToDraft,
   ReviewCompleted,
   ReviewGuideFailed,
   ReviewGuideGenerated,
   ReviewGuideViewed,
   RevisionCreated,
   RevisionDelivered,
   RunFinished,
   RunStarted,
   WorkItemArchived,
   WorkItemCreated,
   WorkItemRestored,
}

/// Typed deep link attached to a timeline event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemHistoryLink {
    pub kind: WorkItemHistoryLinkKind,
    pub label: String,
    pub target: String,
}

/// Destination type for a [`WorkItemHistoryLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemHistoryLinkKind {
    Document,
    Origin,
    PullRequest,
    ReviewGuide,
    Transcript,
    WorkItem,
}

/// Header summary for the work item's history view: current state, elapsed
/// time, run/revision counts, and full token/USD cost breakdown from the
/// shared cost-report builder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemHistorySummary {
    pub cost: TaskCostReport,
    pub current_status: String,
    #[serde(default)]
    #[builder(default)]
    pub deleted: bool,
    pub revision_count: u64,
    pub run_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_epoch_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_epoch_s: Option<i64>,
    /// Elapsed wall-clock seconds from creation to completion (or to
    /// `generated_at_epoch_s` while open). `None` when `created_at_epoch_s` is
    /// unknown/malformed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<i64>,
}
