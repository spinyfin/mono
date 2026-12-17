//! Token waste: the window's spend sorted into categories that never overlap.
//!
//! Carried by [`crate::TokenUsageStageBreakdownReport::waste`], so it shares
//! that report's window, coverage, denominator (`overall`) and pricing gaps.
//! The engine picks every category, label and note; a client only lays them
//! out.

use serde::{Deserialize, Serialize};

use crate::{CostMeasurement, UsageNote};

/// Every waste category over one window. A run is counted in at most one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWasteBreakdown {
    /// All wasted runs, folded from the runs rather than summed from rows.
    pub total: CostMeasurement,
    /// `total`'s fraction of the window's measured tokens; `None` when nothing
    /// wasted was measured or the window has no measured tokens.
    #[serde(default)]
    pub share_of_total_tokens: Option<f64>,
    /// In priority order, every category present even when it has no runs.
    pub categories: Vec<UsageWasteCategoryRow>,
    /// Limits on what the categories can see.
    #[serde(default)]
    pub notes: Vec<UsageNote>,
}

/// One waste category.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageWasteCategoryRow {
    pub id: String,
    pub label: String,
    /// What the category counts, and how far to trust it.
    pub note: String,
    /// The figure includes work that may have been useful.
    #[serde(default)]
    #[builder(default)]
    pub soft: bool,
    pub measurement: CostMeasurement,
    /// Same rule as [`UsageWasteBreakdown::share_of_total_tokens`].
    #[serde(default)]
    pub share_of_total_tokens: Option<f64>,
    /// The category split by execution end reason, highest spend first. Only
    /// the failed-executions category is split.
    #[serde(default)]
    #[builder(default)]
    pub end_reasons: Vec<UsageWasteEndReasonRow>,
    /// The costliest cards in the category, highest spend first.
    #[serde(default)]
    #[builder(default)]
    pub items: Vec<UsageWasteItemRow>,
    /// Cards in the category, including those past the listed `items`.
    #[serde(default)]
    #[builder(default)]
    pub items_total: u32,
}

/// One execution end reason within a category.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWasteEndReasonRow {
    /// A value of the `end_reason` usage dimension.
    pub value: String,
    pub label: String,
    pub measurement: CostMeasurement,
}

/// One card's runs within a category. A revision's runs are listed under the
/// card that owns its PR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsageWasteItemRow {
    /// `None` for runs that belong to no work item; there is no card to open.
    pub task_id: Option<String>,
    pub product_id: Option<String>,
    pub short_id: Option<i64>,
    pub name: String,
    /// The card was soft-deleted, so it cannot be opened.
    #[serde(default)]
    #[builder(default)]
    pub deleted: bool,
    pub measurement: CostMeasurement,
}
