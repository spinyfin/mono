//! Retain binary inventory in the review explanation without requiring a text patch.
use std::collections::BTreeMap;

use boss_protocol::MergeRepairReviewItem;

use crate::{Decision, source::RangeDiff};

pub(super) fn record_changes(mut decision: Decision, comparison: &RangeDiff) -> Decision {
    let files: BTreeMap<_, _> = comparison
        .before
        .files
        .iter()
        .chain(&comparison.after.files)
        .filter_map(|file| file.evidence.binary.as_ref().map(|binary| (&file.path, (file, binary))))
        .collect();
    for (path, (file, binary)) in files {
        let size = binary
            .size_bytes
            .map(|size| format!(", {size} bytes"))
            .unwrap_or_default();
        let description = format!("Binary change ({status}{size})", status = file.status);
        match &mut decision {
            Decision::ReviewPending
            | Decision::AwaitingMainSnapshot(_)
            | Decision::CannotVerifyRebase(_)
            | Decision::ComparisonUnavailable { .. } => {}
            Decision::Equivalent(detail) | Decision::NeedsReview(detail) => {
                detail.push_str(&format!("\n- `{path}`: {description}"));
            }
            Decision::StructuredNeedsReview(review) => {
                review.detail.push_str(&format!("\n- `{path}`: {description}"));
                if !review.items.iter().any(|item| item.file == *path) {
                    review.items.push(MergeRepairReviewItem {
                        file: path.clone(),
                        description,
                    });
                }
            }
            Decision::NeedsOwnerJudgement(escalation) => {
                escalation.detail.push_str(&format!("\n- `{path}`: {description}"));
                if let Some(review) = escalation.review.as_mut() {
                    review.detail.push_str(&format!("\n- `{path}`: {description}"));
                    if !review.items.iter().any(|item| item.file == *path) {
                        review.items.push(MergeRepairReviewItem {
                            file: path.clone(),
                            description,
                        });
                    }
                }
            }
        }
    }
    decision
}
