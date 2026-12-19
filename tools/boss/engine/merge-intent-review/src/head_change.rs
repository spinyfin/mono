use crate::TransientFailure;
use crate::source::{GithubFetcher, SourceFetcher};
use boss_protocol::MergeHeadBounceReason;

/// Compare pinned heads with the shared GitHub transport. A missing comparison
/// is a retryable evidence failure, never proof of a rewrite or append.
pub(crate) async fn classify(
    pr: &str,
    approved: &str,
    current: &str,
) -> Result<MergeHeadBounceReason, TransientFailure> {
    let metadata = GithubFetcher
        .metadata(pr)
        .await
        .map_err(|err| TransientFailure(err.to_string()))?;
    if metadata.head_sha != current {
        return Err(TransientFailure(
            "PR head moved while classifying the merge bounce.".into(),
        ));
    }
    let value = GithubFetcher
        .compare(&metadata.base_repository, approved, current)
        .await
        .map_err(|err| TransientFailure(err.to_string()))?;
    from_comparison(&value, approved)
}

fn from_comparison(value: &serde_json::Value, approved: &str) -> Result<MergeHeadBounceReason, TransientFailure> {
    match (
        value["status"].as_str(),
        value
            .pointer("/merge_base_commit/sha")
            .and_then(serde_json::Value::as_str),
    ) {
        (Some("ahead"), Some(base)) if base == approved => Ok(MergeHeadBounceReason::CommitsAppended),
        (Some("diverged" | "behind"), Some(base)) if base != approved => {
            Ok(MergeHeadBounceReason::ReviewedCommitsRewritten)
        }
        _ => Err(TransientFailure(
            "GitHub did not establish whether the reviewed commits were rewritten or extended.".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_intent_bounce_ancestry_distinguishes_rewrite_from_append_without_counting_commits() {
        assert_eq!(
            from_comparison(
                &json!({"status": "diverged", "merge_base_commit": {"sha": "main"}}),
                "approved"
            )
            .unwrap(),
            MergeHeadBounceReason::ReviewedCommitsRewritten
        );
        assert_eq!(
            from_comparison(
                &json!({"status": "ahead", "merge_base_commit": {"sha": "approved"}}),
                "approved"
            )
            .unwrap(),
            MergeHeadBounceReason::CommitsAppended
        );
        assert!(from_comparison(&json!({"status": "ahead"}), "approved").is_err());
    }
}
