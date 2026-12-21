use serde::{Deserialize, Serialize};

/// Why approval of an older PR head cannot authorize the current head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeHeadBounceReason {
    ReviewedCommitsRewritten,
    CommitsAppended,
    /// Proven automatic publications changed the head, but GitHub did not
    /// establish whether that was a rewrite or an append.
    AutomaticFixesChangedReviewedHead,
    HumanOrUnknownChanges,
}

/// Pinned evidence for a merge bounce. Provenance comes from recorded engine
/// publications, never the Git commit author's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeHeadBounce {
    pub approved_head: String,
    pub current_head: String,
    pub reason: MergeHeadBounceReason,
}

impl MergeHeadBounce {
    pub fn explanation(&self) -> String {
        let approved = self.approved_head.get(..8).unwrap_or(&self.approved_head);
        let current = self.current_head.get(..8).unwrap_or(&self.current_head);
        match self.reason {
            MergeHeadBounceReason::ReviewedCommitsRewritten => format!(
                "Automatic fixes rewrote the reviewed commits. Approval covered {approved}; the current head is {current}."
            ),
            MergeHeadBounceReason::CommitsAppended => {
                format!("Automatic fixes added commits after approved head {approved}. The current head is {current}.")
            }
            MergeHeadBounceReason::AutomaticFixesChangedReviewedHead => format!(
                "Automatic fixes changed the reviewed head. Approval covered {approved}; the current head is {current}."
            ),
            MergeHeadBounceReason::HumanOrUnknownChanges => format!(
                "The pull request changed from approved head {approved} to {current}. Human changes or changes with unknown authorship are not covered by the automatic-fix record."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_fixes_changed_reviewed_head_names_both_short_shas() {
        let bounce = MergeHeadBounce {
            approved_head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            current_head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            reason: MergeHeadBounceReason::AutomaticFixesChangedReviewedHead,
        };
        let text = bounce.explanation();
        assert!(text.contains("aaaaaaaa"), "{text}");
        assert!(text.contains("bbbbbbbb"), "{text}");
        assert!(text.contains("Automatic fixes changed the reviewed head"), "{text}");
    }
}
