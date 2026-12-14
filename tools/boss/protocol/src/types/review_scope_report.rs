//! Shared read model for scope-decision CLI statistics and Token Usage.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewScopeStatsFilter {
    /// Optional product id or slug filter.
    pub product: Option<String>,
    /// Inclusive lower bound on `raised_at` (Unix epoch seconds).
    pub since_epoch_s: Option<i64>,
    /// Inclusive upper bound on `raised_at` (Unix epoch seconds).
    pub until_epoch_s: Option<i64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReviewScopeTriggerCounts {
    pub a: u64,
    pub b: u64,
    pub c: u64,
    pub d: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReviewScopeAnswerCounts {
    pub in_scope: u64,
    pub dropped: u64,
    pub follow_up: u64,
    pub unanswered: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewScopeStatsBucket {
    pub decisions_raised: u64,
    pub findings_held: u64,
    pub by_trigger: ReviewScopeTriggerCounts,
    pub by_answer: ReviewScopeAnswerCounts,
    pub by_trigger_answer: BTreeMap<String, ReviewScopeAnswerCounts>,
    pub median_time_to_answer_secs: Option<i64>,
    /// Shares of held findings, not of all review findings. None for an empty cohort.
    #[serde(default)]
    #[builder(default)]
    pub trigger_rates: BTreeMap<String, Option<f64>>,
    #[serde(default)]
    #[builder(default)]
    pub answer_rates: BTreeMap<String, Option<f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewScopeProductStats {
    pub product_id: String,
    pub product_name: String,
    pub product_slug: String,
    #[serde(flatten)]
    pub stats: ReviewScopeStatsBucket,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewScopeStatsReport {
    pub since_epoch_s: Option<i64>,
    pub until_epoch_s: Option<i64>,
    pub products: Vec<ReviewScopeProductStats>,
    pub totals: ReviewScopeStatsBucket,
    #[serde(default)]
    pub rows: Vec<ReviewScopeFindingRow>,
}

/// A held finding and its recorded decision; missing answer time is unknown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewScopeFindingRow {
    pub id: String,
    pub product_id: String,
    pub work_item_id: String,
    pub work_item_name: String,
    pub pr_url: Option<String>,
    pub finding_id: String,
    pub finding_title: String,
    pub scope_reason: String,
    pub answer: String,
    pub raised_at: i64,
    pub time_to_answer_secs: Option<i64>,
}
