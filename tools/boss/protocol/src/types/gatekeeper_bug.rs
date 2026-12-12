//! Narrow authority for reporting observed Boss defects during an active turn.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatekeeperBugAction {
    /// Search open Boss items before deciding whether the defect is new.
    /// `query` uses the same case-insensitive name/description matching as
    /// `boss task list --match`; an omitted query returns a bounded first page.
    Search {
        #[serde(default)]
        query: Option<String>,
    },

    /// Reference an existing open Boss item without changing it.
    Duplicate { task_id: String, reason: String },
    /// File one evidenced defect; the engine selects the product and dispatch policy.
    File { report: Box<GatekeeperBugReport> },
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct GatekeeperBugReport {
    pub name: String,
    pub component: BossBugComponent,
    pub observed: String,
    pub expected: String,
    /// Verbatim payload fields, canonical ids, and error text, with source attribution.
    pub evidence: String,
    pub dedup_reason: String,
    pub effort: EffortLevel,
    pub effort_matched_rule: String,
    pub effort_reasons: String,
    pub reasoning: ReasoningMode,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BossBugComponent {
    Engine,
    Cli,
    App,
    Drivers,
}
