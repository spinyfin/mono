//! Done history is a paged resource, independent of live board snapshots.
use serde::{Deserialize, Serialize};

pub const DONE_HISTORY_PAGE_SIZE: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneHistoryCursor {
    pub completed_epoch_s: i64,
    pub id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct DoneHistoryQuery {
    pub product_id: String,
    #[serde(default)]
    #[builder(default)]
    pub search: String,
    #[serde(default)]
    #[builder(default)]
    pub project_ids: Vec<String>,
    #[serde(default)]
    #[builder(default)]
    pub unprojected: bool,
    #[serde(default)]
    pub before: Option<DoneHistoryCursor>,
    /// Direct reveals load only this item's family, regardless of the page.
    #[serde(default)]
    pub reveal_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoneHistoryPage {
    pub product_id: String,
    pub root_ids: Vec<String>,
    pub items: Vec<crate::WorkRuntimePatchItem>,
    pub next_cursor: Option<DoneHistoryCursor>,
}
