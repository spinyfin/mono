//! Skip settlement shared by both delivery paths.

use crate::{BranchVerifier, work::WorkDb};

/// A pure rebase proves equivalence to its immediate predecessor, which may
/// itself be unreviewed. Compare to the reviewed baseline before inheriting
/// clearance. Small nonempty diffs never count as clean equivalence.
pub(super) async fn clean_skip_baseline(
    verifier: &dyn BranchVerifier,
    repo: &str,
    pr_url: &str,
    reason: &str,
    baseline: Option<&str>,
    head: Option<&str>,
) -> Option<String> {
    let (Some(baseline), Some(head)) = (baseline.filter(|s| !s.is_empty()), head.filter(|s| !s.is_empty())) else {
        return None;
    };
    use boss_work_db::ReviewSkipReason;
    match reason.parse::<ReviewSkipReason>().ok()? {
        ReviewSkipReason::ShaUnchanged => (baseline == head).then(|| baseline.to_owned()),
        // Zero changed lines can still hide a binary or rename-only change.
        // The signature reader rejects missing patches and truncated compares.
        ReviewSkipReason::PureRebase | ReviewSkipReason::EmptyDiff => {
            let repo = crate::parse_repo_slug(repo).ok()?;
            let number = pr_url.rsplit('/').next()?.parse().ok()?;
            let base = verifier.fetch_pr_base_ref(&repo, number).await.ok()?;
            let before = verifier.fetch_diff_signature(&repo, &base, baseline).await.ok()?;
            let after = verifier.fetch_diff_signature(&repo, &base, head).await.ok()?;
            (before == after).then(|| baseline.to_owned())
        }
        ReviewSkipReason::TrivialDiff | ReviewSkipReason::CycleCap => None,
    }
}

/// The DB checks the baseline's verdict atomically with recording the skip.
pub(super) fn record_skip(
    db: &WorkDb,
    enabled: bool,
    execution: &str,
    root: &str,
    head: Option<&str>,
    reason: &'static str,
    clean_baseline: Option<&str>,
) -> anyhow::Result<()> {
    let outcome = reason.parse::<boss_work_db::ReviewSkipReason>()?.gate_outcome();
    if enabled {
        db.record_settled_review_skip(execution, root, head, outcome, clean_baseline, Some(reason))
    } else {
        db.record_skip_review_verdict_with_reason(execution, root, head, outcome, reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::StubBranchVerifier;

    #[tokio::test]
    async fn pure_rebase_compares_to_reviewed_head_not_only_immediate_predecessor() {
        let verifier = StubBranchVerifier::ok("branch");
        verifier.set_base_ref(Ok("main".into())).await;
        verifier
            .set_diff_signature("main", "old", Ok("reviewed diff".into()))
            .await;
        verifier
            .set_diff_signature("main", "new", Ok("unreviewed diff".into()))
            .await;
        let check = || {
            clean_skip_baseline(
                verifier.as_ref(),
                "https://github.com/test/repo",
                "https://github.com/test/repo/pull/7",
                "pure_rebase",
                Some("old"),
                Some("new"),
            )
        };
        assert_eq!(check().await, None);
        verifier
            .set_diff_signature("main", "new", Ok("reviewed diff".into()))
            .await;
        assert_eq!(check().await.as_deref(), Some("old"));
        verifier
            .set_diff_signature("main", "new", Err("unavailable".into()))
            .await;
        assert_eq!(check().await, None);
    }

    #[test]
    fn signature_keeps_rename_source_and_rejects_lossy_equality() {
        let patch = "@@ -1,1 +1,1 @@\n-old\n+new\n";
        let renamed = |from: &str| {
            serde_json::json!([{
                "filename": "dest.rs",
                "previous_filename": from,
                "status": "renamed",
                "patch": patch,
                "additions": 1,
                "deletions": 1
            }])
            .to_string()
        };
        let from_a = crate::diff_signature_from_json(&renamed("a.rs")).unwrap();
        let from_b = crate::diff_signature_from_json(&renamed("b.rs")).unwrap();
        assert_ne!(from_a, from_b, "distinct rename sources must not compare equal");
        assert_eq!(from_a, crate::diff_signature_from_json(&renamed("a.rs")).unwrap());
    }

    #[test]
    fn signature_preserves_content_carriage_returns() {
        let lf = serde_json::json!([{
            "filename": "a.rs",
            "status": "modified",
            "patch": "@@ -1,1 +1,1 @@\n-old\n+new\n",
            "additions": 1,
            "deletions": 1
        }])
        .to_string();
        let cr = serde_json::json!([{
            "filename": "a.rs",
            "status": "modified",
            "patch": "@@ -1,1 +1,1 @@\n-old\r\n+new\n",
            "additions": 1,
            "deletions": 1
        }])
        .to_string();
        let lf_sig = crate::diff_signature_from_json(&lf).unwrap();
        let cr_sig = crate::diff_signature_from_json(&cr).unwrap();
        assert_ne!(lf_sig, cr_sig, "content CR must change the signature");
    }

    #[test]
    fn nonempty_truncated_patch_cannot_authorize_identity() {
        let truncated = serde_json::json!([{
            "filename": "a.rs",
            "status": "modified",
            "patch": "@@ -1,3 +1,3 @@\n+only one line\n",
            "additions": 1,
            "deletions": 0
        }])
        .to_string();
        assert!(crate::diff_signature_from_json(&truncated).is_err());
    }

    #[tokio::test]
    async fn only_verified_empty_changes_can_inherit_clearance() {
        let verifier = StubBranchVerifier::ok("branch");
        for reason in ["sha_unchanged", "empty_diff", "trivial_diff"] {
            let expected = (reason == "sha_unchanged").then_some("old");
            assert_eq!(
                clean_skip_baseline(
                    verifier.as_ref(),
                    "https://github.com/test/repo",
                    "https://github.com/test/repo/pull/7",
                    reason,
                    Some("old"),
                    Some("old")
                )
                .await
                .as_deref(),
                expected
            );
            assert_eq!(
                clean_skip_baseline(
                    verifier.as_ref(),
                    "https://github.com/test/repo",
                    "https://github.com/test/repo/pull/7",
                    reason,
                    None,
                    Some("new")
                )
                .await,
                None
            );
        }
    }
}
