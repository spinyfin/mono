//! Read model for the Merge click history: every press of a Merge control the
//! macOS app recorded in its durable click journal, joined with the engine's
//! own `requested` merge receipts. Served by
//! `FrontendRequest::GetMergeClickHistory` to `boss report merge-clicks` and
//! `bossctl merge-clicks`.

use serde::{Deserialize, Serialize};

/// What to read. `work_item_id` and `pr` narrow the scope; with neither, every
/// recorded click in the window is returned.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeClickHistoryFilter {
    /// Work item selector (canonical id or short id). The engine resolves it
    /// and widens the scope to that item's pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// Pull request: a github.com PR URL or `owner/repo#n`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    /// Window start (inclusive), milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_epoch_ms: Option<i64>,
    /// Window end (exclusive), milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_ms: Option<i64>,
    /// Most clicks to return (newest kept). The engine applies a default and
    /// a ceiling; the report says when clicks were left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One journal event belonging to a click.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeClickEvent {
    pub ts_epoch_ms: i64,
    /// `press`, `blocked_press`, `confirmation_shown`, `confirmation_confirmed`,
    /// `confirmation_cancelled`, `confirmation_dismissed`, `dropped`, `sent`,
    /// `send_failed`, `reply`, `timed_out`, `connection_lost`, `settled`, …
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Stable machine-readable reason (drop reason, reply outcome, dialog).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Human-readable detail; not stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One distinct press of a Merge control.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeClick {
    /// Stable id the app assigned at the press, before any confirmation or
    /// guard ran. Legacy clicks carry a synthesized `legacy:` id.
    pub click_id: String,
    /// `journal` (recorded by the click journal) or `legacy_ipc`
    /// (reconstructed from the app's older merge diagnostics in its IPC log).
    pub source: String,
    /// `recorded` for journal clicks; `inferred` for legacy clicks, whose
    /// grouping of events into one press is a best guess. `press_missing` means
    /// the surviving events do not establish a press and are excluded from totals.
    pub certainty: String,
    /// `press` (the control was enabled) or `blocked_press` (a press on a
    /// disabled control; nothing was activated); `programmatic_request` and
    /// `orphan_events` do not count as physical presses.
    pub kind: String,
    pub pressed_at_epoch_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Head the app last knew had been reviewed, when it knew one. The
    /// linked engine receipts carry the engine's own head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_head_sha: Option<String>,
    /// Control the press landed on (`board_card`, `merge_popover`,
    /// `navigator_header`, `review_guide_viewer`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    /// `pointer`, `keyboard`, `accessibility`, or `accessibility_or_programmatic`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// Last thing that happened to the press, e.g. `reply:accepted`,
    /// `dropped:request_in_flight`, `confirmation_cancelled`.
    pub outcome: String,
    /// Merge requests this press put on the wire (zero, one, or several when
    /// an open-revisions confirmation resent it).
    #[builder(default)]
    pub request_ids: Vec<String>,
    /// The subset of `request_ids` the engine recorded a `requested` receipt for.
    #[builder(default)]
    pub engine_receipts: Vec<String>,
    #[builder(default)]
    pub events: Vec<MergeClickEvent>,
}

/// One `requested` receipt from the engine's merge lifecycle ledger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeEngineRequest {
    pub received_at_epoch_ms: i64,
    pub work_item_id: String,
    /// `app_button` or `cli_or_socket`.
    pub surface: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// The click this request came from, when the journal linked it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub click_id: Option<String>,
}

/// Counts over the returned window. Clicks and engine requests are counted
/// separately: one click can send zero or several requests.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
pub struct MergeClickTotals {
    /// Distinct presses of an enabled control recorded by the journal.
    pub clicks: u64,
    /// Distinct presses of a disabled control recorded by the journal.
    pub blocked_presses: u64,
    /// Presses reconstructed from legacy diagnostics (uncertain).
    pub legacy_clicks: u64,
    /// Distinct merge requests the app sent for the counted clicks.
    pub requests_sent: u64,
    /// Engine `requested` receipts in scope and window.
    pub engine_requests: u64,
    /// Engine receipts matched to a recorded click by request id.
    pub engine_requests_linked: u64,
}

/// A period or condition the history cannot vouch for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeClickCoverageGap {
    /// `before_journal`, `recording_failed`, `recording_disabled`,
    /// `journal_unavailable`, `legacy_retention`, `unreadable_file`, ….
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_epoch_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_epoch_ms: Option<i64>,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeClickCoverage {
    /// Earliest record in the click journal, if any exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_starts_at_epoch_ms: Option<i64>,
    pub journal_files_scanned: u64,
    pub legacy_files_scanned: u64,
    /// Journal or legacy lines that could not be parsed and were skipped.
    pub unparseable_lines: u64,
    pub gaps: Vec<MergeClickCoverageGap>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
pub struct MergeClickHistoryReport {
    pub filter: MergeClickHistoryFilter,
    /// Work items the scope resolved to (empty for an unscoped read).
    pub work_item_ids: Vec<String>,
    /// PRs the scope resolved to, as `owner/repo#n`.
    pub prs: Vec<String>,
    /// Oldest first.
    pub clicks: Vec<MergeClick>,
    pub engine_requests: Vec<MergeEngineRequest>,
    #[builder(default)]
    pub totals: MergeClickTotals,
    pub coverage: MergeClickCoverage,
    /// Clicks in scope before `limit` was applied.
    pub matching_clicks: u64,
    /// `true` when older clicks were left out to honour `limit`.
    pub truncated: bool,
}
