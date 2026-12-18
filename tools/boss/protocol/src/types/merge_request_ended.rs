//! Head-specific explanation for an automatic repair that ended a merge request.

use serde::{Deserialize, Serialize};

/// Explanation shown when a rebased PR could not be checked against main.
pub const MISSING_MAIN_SNAPSHOT_DETAIL: &str = "The PR was rebased, but main's comparison snapshot was unavailable. Review the changed PR contributions before requesting the merge again.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeRequestEndReason {
    OutsideScope,
    ReversedOwnerDecision,
    MissingMainSnapshot,
}

impl MergeRequestEndReason {
    pub fn code(&self) -> &'static str {
        match self {
            Self::OutsideScope => crate::MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE,
            Self::ReversedOwnerDecision => crate::MERGE_INTENT_REASON_REPAIR_REVERSED_OWNER_DECISION,
            Self::MissingMainSnapshot => crate::MERGE_INTENT_REASON_REPAIR_MISSING_MAIN_SNAPSHOT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeRequestEnded {
    pub reason: MergeRequestEndReason,
    pub files: Vec<String>,
    pub approved_head: String,
    pub repaired_head: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<MergeRepairComparison>,
}

impl MergeRequestEnded {
    pub fn summary(&self) -> String {
        let cause = match self.reason {
            MergeRequestEndReason::OutsideScope if self.files.is_empty() => {
                "an automatic fix changed files outside this PR’s scope".to_owned()
            }
            MergeRequestEndReason::OutsideScope => format!(
                "an automatic fix also changed {} {} outside this PR’s scope",
                self.files.len(),
                if self.files.len() == 1 { "file" } else { "files" }
            ),
            MergeRequestEndReason::ReversedOwnerDecision => {
                "an automatic fix appears to reverse your recorded decision".to_owned()
            }
            MergeRequestEndReason::MissingMainSnapshot => "the rebased PR could not be checked against main".to_owned(),
        };
        format!("Merge request ended: {cause} — review and merge again")
    }
}

/// Compare each pinned PR contribution against its own base. A direct
/// approved-head..repaired-head comparison would also show main's changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRepairComparison {
    pub approved_base: String,
    pub repaired_base: String,
    pub files: Vec<MergeRepairFileComparison>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRepairFileComparison {
    pub file: String,
    pub approved_patch: String,
    pub repaired_patch: String,
}
