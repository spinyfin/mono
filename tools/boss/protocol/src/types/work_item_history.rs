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
   MergeCancelled,
   MergeDeferred,
   MergeDequeued,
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
   ReviewStarted,
   ReviewGuideFailed,
   ReviewGuideGenerated,
   ReviewGuideViewed,
   RevisionCreated,
   RevisionDelivered,
   RunFinished,
   RunStarted,
   WorkItemArchived,
   WorkItemCreated,
   WorkItemDeleted,
   WorkItemFailed,
   WorkItemResumed,
   WorkItemRestored,
   WorkItemStarted,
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
    CoordinatorChat,
    Document,
    Origin,
    PullRequest,
    ReviewGuide,
    Thread,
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

/// Cursor epoch for the task-status ledger. The shape matches the
/// `boss.client.v1` `{epoch_id, seq}` cursor; a future gRPC surface can map
/// this value straight through.
pub const ACTIVITY_CURSOR_EPOCH: &str = "task_status_audit_v1";

/// Whether an Activity-feed event is one of the few things a person must not
/// miss (`key`) or routine progress (`normal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityImportance {
    Key,
    Normal,
}

/// A named group of Activity-feed event kinds. The engine owns the grouping so
/// every client offers the same filters and none has to copy the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityCategory {
    Created,
    Started,
    Failed,
    Attention,
    PullRequest,
    Review,
    Merge,
    Removed,
}

impl WorkItemHistoryEventKind {
    /// The Activity-feed type filter this kind belongs to. `None` for kinds the
    /// feed does not emit. Exhaustive so a new kind must pick a category or
    /// explicitly stay out of the feed.
    pub fn activity_category(self) -> Option<ActivityCategory> {
        use ActivityCategory as C;
        match self {
            Self::WorkItemCreated => Some(C::Created),
            Self::WorkItemStarted | Self::WorkItemResumed => Some(C::Started),
            Self::WorkItemFailed => Some(C::Failed),
            Self::AttentionRaised | Self::AttentionResolved | Self::DecisionRecorded | Self::CiResult => {
                Some(C::Attention)
            }
            Self::PrOpened | Self::PrDrafted | Self::PrPublished | Self::PrReturnedToDraft => Some(C::PullRequest),
            Self::ReviewStarted | Self::ReviewCompleted => Some(C::Review),
            Self::MergeRequested | Self::MergeCancelled | Self::MergeDequeued | Self::PrMerged => Some(C::Merge),
            Self::WorkItemArchived | Self::WorkItemDeleted | Self::WorkItemRestored => Some(C::Removed),
            Self::ExecutionAbandoned
            | Self::MergeDeferred
            | Self::MergeEnded
            | Self::MergeNote
            | Self::MergeQueued
            | Self::ParkScheduleChanged
            | Self::PrHeadUpdated
            | Self::ReviewGuideFailed
            | Self::ReviewGuideGenerated
            | Self::ReviewGuideViewed
            | Self::RevisionCreated
            | Self::RevisionDelivered
            | Self::RunFinished
            | Self::RunStarted => None,
        }
    }
}

/// The product an Activity-feed event belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityProduct {
    pub id: String,
    pub name: String,
    pub slug: String,
}

/// One Activity-feed entry: the shared work-item history event plus the
/// cross-item context a feed needs. The engine owns selection, grouping,
/// importance and wording; clients only display these fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityEvent {
    #[serde(flatten)]
    pub event: WorkItemHistoryEvent,
    /// The ledger row this event is identified by. For a grouped event this
    /// is the oldest row in the group, so the id stays stable as later
    /// duplicate observations arrive.
    pub ledger_id: i64,
    pub importance: ActivityImportance,
    pub product: ActivityProduct,
    /// The characters clearly behind this entry, in display order. Empty when
    /// none is recorded for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actors: Vec<ActivityActor>,
}

/// One character shown on an Activity entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityActor {
    /// The crew persona recorded for the run, or the coordinator's.
    pub name: String,
    /// What this character did here, in words: `reviewed`, `filed it`.
    pub role: String,
    /// Combined the reviews of the entries listed before it.
    #[serde(default)]
    pub reconciler: bool,
    /// The agent type (driver) the run used, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// The run whose transcript shows this work. Absent for the coordinator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<ActivityActorRun>,
}

/// Where to find the transcript of an [`ActivityActor`]'s run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityActorRun {
    /// The work item the execution belongs to, which may be a revision.
    pub work_item_id: String,
    pub execution_id: String,
    pub run_id: String,
}

/// Resume a feed read after `seq`, in the ledger epoch `epoch_id`.
///
/// The shape mirrors the `boss.client.v1` `Cursor { epoch_id, seq }` so the
/// same paged feed can be exposed over gRPC later without remapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityCursor {
    pub epoch_id: String,
    pub seq: i64,
}

/// One newest-first page of the Activity feed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityFeed {
    #[serde(default)]
    pub events: Vec<ActivityEvent>,
    /// Present when older ledger rows remain. A sparse page still returns it:
    /// callers keep reading until it is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<ActivityCursor>,
}

/// Filters and paging for the engine's Activity feed query. `product_id` is
/// the canonical product id; the RPC resolves slug/id selectors before
/// building this.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityFeedQuery {
    pub product_id: Option<String>,
    pub kinds: Vec<WorkItemHistoryEventKind>,
    /// Keep events whose emitted kind maps to one of these categories. Combined
    /// with `kinds` as a union; empty on both sides means no kind restriction.
    pub categories: Vec<ActivityCategory>,
    pub importance: Option<ActivityImportance>,
    /// Maximum events to return. The scan limit is independent.
    pub limit: usize,
}
