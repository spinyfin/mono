//! Paging for [`crate::FrontendRequest::GetTokenUsageRows`]: the aggregates a
//! token usage window draws, plus one page of row detail at a time.
//!
//! A request without [`UsagePageRequest`] is answered with the whole
//! task → execution → run tree. A request with one is answered with either
//!
//! * an **overview** (`node` absent): the window's totals and groups, the first
//!   `limit` task rows without their executions, and a [`UsageListing`] that
//!   says what was left out; or
//! * one **page** (`node` present): [`crate::TokenUsageRowsReport::page`] holds
//!   the rows under that node and the report's own lists are empty.
//!
//! A [`UsageRowDigest`] stands in for rows the client has not fetched: it holds
//! the facts a client derives from a row's runs (its driver and model labels,
//! dominant caveat, input convention), so an unexpanded row reads the same as
//! an expanded one.

use serde::{Deserialize, Serialize};

use super::{DriverSource, ExecutionUsageNode, InputConvention, TaskUsageNode, UsageCaveatCount};

fn ascending_by_default() -> bool {
    true
}

/// The column task and execution pages are ordered by, so the first page holds
/// the rows the client would have drawn first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSortColumn {
    #[default]
    Name,
    Driver,
    Model,
    Effort,
    Reasoning,
    Status,
    Runs,
    Input,
    Output,
    CacheWrite,
    CacheRead,
    Total,
    Credits,
    Active,
    Usd,
    Rounds,
    TokensPerRound,
    FirstContext,
    MedianPeak,
    PeakContext,
    Compactions,
    InboundTurns,
    Coverage,
}

/// A row of the usage tree whose children can be fetched. `group` is the path
/// of [`crate::UsageGroupKey::value`]s of the leaf group the row sits under,
/// empty for an ungrouped report.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UsageNodeRef {
    /// The task rows of a leaf group (or of the ungrouped report).
    Tasks {
        #[serde(default)]
        group: Vec<String>,
    },
    /// The executions of one task or revision.
    Executions {
        #[serde(default)]
        group: Vec<String>,
        task_id: String,
    },
    /// The executions of one kind that have no task, coordinator kinds included.
    Kind {
        #[serde(default)]
        group: Vec<String>,
        execution_kind: String,
    },
    /// The one execution holding a run.
    Run { run_id: String },
}

/// Ask for part of the usage tree rather than all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsagePageRequest {
    /// Absent for the overview.
    #[serde(default)]
    pub node: Option<UsageNodeRef>,
    #[serde(default)]
    #[builder(default)]
    pub offset: u32,
    /// Rows to return. Zero in an overview returns aggregates only.
    #[serde(default)]
    #[builder(default)]
    pub limit: u32,
    #[serde(default)]
    #[builder(default)]
    pub sort: UsageSortColumn,
    #[serde(default = "ascending_by_default")]
    #[builder(default = ascending_by_default())]
    pub ascending: bool,
    /// Overview only: a work item whose row must be present even when it sorts
    /// beyond the first page.
    #[serde(default)]
    pub focus_work_item_id: Option<String>,
    /// Overview only: the [`UsageListing::snapshot`] on screen, sent when only
    /// the order changed so the engine may re-sort that build.
    #[serde(default)]
    pub snapshot: Option<u64>,
}

/// One distinct driver of a row's executions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDriverRef {
    pub driver: Option<String>,
    pub source: DriverSource,
}

/// What a client would have derived from the executions and runs under a row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct UsageRowDigest {
    /// Distinct drivers of the executions.
    #[serde(default)]
    #[builder(default)]
    pub drivers: Vec<UsageDriverRef>,
    /// Distinct observed and launched models.
    #[serde(default)]
    #[builder(default)]
    pub models: Vec<String>,
    /// The single input convention the row itself reports, when it has one.
    #[serde(default)]
    pub input_convention: Option<InputConvention>,
    /// Every input convention among the runs.
    #[serde(default)]
    #[builder(default)]
    pub conventions: Vec<InputConvention>,
    /// Whether any run reports gross input.
    #[serde(default)]
    #[builder(default)]
    pub contains_gross: bool,
    /// Whether any run or execution carries provider credits.
    #[serde(default)]
    #[builder(default)]
    pub has_credits: bool,
    /// Runs carrying each caveat code.
    #[serde(default)]
    #[builder(default)]
    pub caveat_runs: Vec<UsageCaveatCount>,
    /// Distinct unpriceable causes of the runs, `""` standing for a run with
    /// none. Empty when there are no runs.
    #[serde(default)]
    #[builder(default)]
    pub run_causes: Vec<String>,
}

/// The executions of one kind that have no task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageKindStub {
    pub kind: String,
    pub total: u32,
    /// Whether any of them is still active.
    pub active: bool,
    pub digest: UsageRowDigest,
}

/// The rows an overview left out, for a group or for the ungrouped report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageListing {
    /// Which build of the rows this is; zero when the engine kept none.
    #[serde(default)]
    pub snapshot: u64,
    /// Task rows at this level, fetched or not.
    pub tasks_total: u32,
    /// Over every run at this level.
    pub digest: UsageRowDigest,
    /// Task-less executions by kind, sorted by kind.
    #[serde(default)]
    pub kinds: Vec<UsageKindStub>,
}

/// One page of the rows under `node`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct UsagePage {
    pub node: UsageNodeRef,
    pub offset: u32,
    /// The build these rows were cut from. It differs from the overview's
    /// [`UsageListing::snapshot`] when the engine had to rebuild.
    #[serde(default)]
    pub snapshot: u64,
    /// Rows under the node, on every page.
    pub total: u32,
    /// Filled for [`UsageNodeRef::Tasks`].
    #[serde(default)]
    pub tasks: Vec<TaskUsageNode>,
    /// Filled for every other node.
    #[serde(default)]
    pub executions: Vec<ExecutionUsageNode>,
}
