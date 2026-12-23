//! Wire types for routing non-blocking automated PR review findings into
//! revisions on the open PR or dependent follow-up work after merge.

use super::common::is_false;
use super::task::{TaskKind, TaskStatus};
use serde::{Deserialize, Serialize};

/// Destination action chosen by the owner for non-blocking review findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonBlockingFindingRouteAction {
    FixInPr,
    FollowUpAfterMerge,
}

impl NonBlockingFindingRouteAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FixInPr => "fix_in_pr",
            Self::FollowUpAfterMerge => "follow_up_after_merge",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "fix_in_pr" => Some(Self::FixInPr),
            "follow_up_after_merge" => Some(Self::FollowUpAfterMerge),
            _ => None,
        }
    }
}

/// Summary of one destination work item created or reused for routed
/// non-blocking review findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct NonBlockingFindingDestination {
    pub work_item_id: String,
    pub action: NonBlockingFindingRouteAction,
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub created: bool,
    pub finding_ids: Vec<String>,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub title: String,
}

/// Persisted routing assignment attached to one selectable finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct NonBlockingFindingRouteRef {
    pub destination_task_id: String,
    pub action: NonBlockingFindingRouteAction,
    pub destination_status: TaskStatus,
    pub destination_title: String,
    pub routed_at: String,
}

/// Verdict-level routing summary projected onto `AiReviewBadge` and returned
/// by routing mutations so cards can display routed/remaining counts and
/// destination summaries without loading every finding's full body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct NonBlockingReviewRoutingSummary {
    pub verdict_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub destinations: Vec<NonBlockingFindingDestination>,
    pub head_sha: String,
    pub remaining_count: u32,
    pub routed_count: u32,
    pub total_count: u32,
}

/// Structured selectable finding returned by `GetNonBlockingReviewFindings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct SelectableReviewFinding {
    pub id: String,
    pub category: String,
    pub confidence: String,
    pub detail: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "is_false")]
    #[builder(default)]
    pub legacy_identity: bool,
    pub severity: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<NonBlockingFindingRouteRef>,
}

/// Typed refusal reasons for non-blocking review finding routing mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonBlockingReviewRoutingRejectionReason {
    FeatureDisabled,
    NotFound,
    ForeignVerdict,
    NotNonBlockingReview,
    StaleHead,
    SupersededVerdict,
    LegacyVerdictUnsupported,
    EmptySelection,
    InvalidFindingSelection,
    ConflictingRoute,
    PrNotOpen,
    NoPr,
}
