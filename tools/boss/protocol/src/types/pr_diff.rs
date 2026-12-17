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

/// Select only the inputs the viewer needs; a patch normally needs only Old.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFileContentsSides {
    Old,
    New,
    Both,
}

/// Identifies a file in a previously returned diff snapshot. Paths and rename
/// metadata are checked against that snapshot, not supplied by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFileContentsQuery {
    pub pr_url: String,
    pub base_sha: String,
    pub head_sha: String,
    pub path: String,
    pub sides: PrFileContentsSides,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFileContentMissingReason {
    Absent,
    NotText,
    TooLarge,
}

/// Empty text is a successful read, distinct from a missing side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PrFileContent {
    Text { text: String },
    Missing { reason: PrFileContentMissingReason },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct PrFileContents {
    pub pr_url: String,
    pub base_sha: String,
    pub head_sha: String,
    pub path: String,
    /// Resolved only when the old side is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base_sha: Option<String>,
    /// None means unrequested; a requested but absent side is Missing(Absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<PrFileContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<PrFileContent>,
}

#[cfg(test)]
mod contents_wire_tests {
    use super::*;

    #[test]
    fn requested_side_round_trips_without_conflating_absent_and_unrequested() {
        let wire = serde_json::json!({
            "type": "get_pr_file_contents", "pr_url": "https://github.com/o/r/pull/1",
            "base_sha": "base", "head_sha": "head", "path": "new.rs", "sides": "old"
        });
        let request: crate::FrontendRequest = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
        let contents = PrFileContents::builder()
            .pr_url("https://github.com/o/r/pull/1")
            .base_sha("base")
            .head_sha("head")
            .path("new.rs")
            .old(PrFileContent::Missing {
                reason: PrFileContentMissingReason::Absent,
            })
            .build();
        let encoded = serde_json::to_value(&contents).unwrap();
        assert!(encoded.get("new").is_none());
        assert_eq!(
            encoded["old"],
            serde_json::json!({"type": "missing", "reason": "absent"})
        );
        assert_eq!(serde_json::from_value::<PrFileContents>(encoded).unwrap(), contents);
    }
}
