//! Read model for recorded review-finding dispositions: the rows themselves
//! (shown on a work item) and the rejection statistics (`boss report findings`).

use serde::{Deserialize, Serialize};

/// What to read. Every field narrows the result; an empty filter reads all
/// recorded dispositions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct FindingDispositionFilter {
    /// Only dispositions recorded by this work item (canonical id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// Only dispositions on work items of this product (canonical id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<String>,
    /// Window start (inclusive), seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_secs: Option<i64>,
    /// Window end (exclusive), seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_secs: Option<i64>,
    /// Only findings of this severity (`critical`, `high`, `medium`, `low`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    /// Only this disposition (`rejected_premise`, `not_reproducible`,
    /// `already_handled`, or `scope_disposition`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<String>,
    /// Only findings this reviewer source raised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// When `work_item_id` is set, also include dispositions (and sent
    /// findings) on revisions in that item's chain. Used by `boss task show`
    /// on a PR's chain-root task or chore so rejections recorded on its
    /// revisions are visible on the PR's own work item.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub include_chain_revisions: bool,
    /// Skip the sent-finding scan and rejection statistics. `boss task show`
    /// only needs the disposition rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub rows_only: bool,
}

/// One recorded disposition, with the work item it came from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct FindingDispositionRow {
    pub id: String,
    pub work_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_short_id: Option<i64>,
    pub work_item_name: String,
    pub product_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    pub review_round: i64,
    pub finding_id: String,
    pub severity: String,
    pub reviewer_sources: Vec<String>,
    pub disposition: String,
    pub evidence: String,
    /// This rejection is part of a decision raised for the repo owner.
    pub triggered_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_question_id: Option<String>,
    /// `confirmed` or `overturned`, once the repo owner has answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_answered_at: Option<String>,
    pub created_at: String,
}

/// One bucket of the rejection statistics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FindingRejectionGroup {
    /// The product id, severity, disposition or reviewer source the bucket is for.
    pub key: String,
    /// Findings sent to revision workers in the bucket (or in the matching
    /// cohort for `by_disposition`, where each disposition's rate is its share
    /// of reviewed findings). `None` only when no denominator is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings: Option<i64>,
    pub rejected: i64,
    /// `rejected / findings`, `None` when the bucket has no findings to divide by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_rate: Option<f64>,
}

/// The decisions raised for the repo owner to confirm or overturn rejections.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FindingConfirmationStats {
    /// Decisions raised (distinct linked operator questions).
    pub raised: i64,
    pub confirmed: i64,
    pub overturned: i64,
    /// Raised but not yet answered.
    pub pending: i64,
    /// `overturned / (confirmed + overturned)`; `None` before any answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overturn_rate: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct FindingDispositionStats {
    /// Findings sent to revision workers in the window (the denominator).
    pub findings_total: i64,
    pub rejected_total: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_rate: Option<f64>,
    pub by_product: Vec<FindingRejectionGroup>,
    pub by_severity: Vec<FindingRejectionGroup>,
    pub by_disposition: Vec<FindingRejectionGroup>,
    pub by_source: Vec<FindingRejectionGroup>,
    pub confirmations: FindingConfirmationStats,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FindingDispositionReport {
    pub filter: FindingDispositionFilter,
    pub rows: Vec<FindingDispositionRow>,
    pub stats: FindingDispositionStats,
}
