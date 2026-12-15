//! Wire types for [`crate::FrontendRequest::GetPrDiff`] /
//! [`crate::FrontendEvent::PrDiffResult`] — read-only cached PR diff snapshot
//! fetched on demand from GitHub (no persistent Boss-side content mirror).

use serde::{Deserialize, Serialize};

/// Normalized file change status in a PR diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrDiffFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// Explicit reason why [`PrDiffFile::patch`] is omitted (`None`) instead of
/// silently rendering as an empty diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrDiffPatchOmissionReason {
    /// Reserved; not currently emitted. Binary and non-UTF-8 files arrive as
    /// `NoTextPatch` because GitHub does not identify their content type.
    Binary,
    /// GitHub provided no text patch; the content type is unknown (also used
    /// for empty text files, pure renames, and mode-only changes).
    NoTextPatch,
    /// Patch exceeded GitHub's inline patch size limit or Boss's per-file
    /// size cap.
    Oversized,
    /// Patch was truncated, malformed, failed hunk-count validation, or was
    /// otherwise incomplete.
    Incomplete,
}

/// One changed file in a [`PrDiffView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct PrDiffFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub status: PrDiffFileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omission_reason: Option<PrDiffPatchOmissionReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_path: Option<String>,
}

/// Read-only PR diff snapshot returned by [`crate::FrontendRequest::GetPrDiff`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct PrDiffView {
    pub pr_url: String,
    pub base_sha: String,
    /// Fetch time in ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
    pub fetched_at: String,
    #[serde(default)]
    #[builder(default)]
    pub files: Vec<PrDiffFile>,
    pub head_sha: String,
}
