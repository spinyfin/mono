//! Parsing helpers for Trunk (trunk.io) merge-queue branch names.
//!
//! Trunk creates ephemeral construction and assembly branches shaped
//! `trunk-<kind>/pr-<N>/<rest>` — for example:
//! - `trunk-merge/pr-42/<uuid>` (gating construction branch)
//! - `trunk-temp/pr-42/<uuid>` (assembly branch)
//! - `trunk-conflict-investigation/pr-42/<uuid>/<sha>` (conflict probe branch)
//!
//! Unlike GitHub's `gh-readonly-queue/<target>/...` branches, Trunk branches do
//! not guarantee a `HEAD^1` merge-commit layout, so they deliberately remain
//! classified as `Scenario::PushToBranch` (using `merge-base(origin/<default>, HEAD)`)
//! rather than `Scenario::MergeQueue`. This module is used only for recovering
//! the PR number for PR-description lookups, skipping pointless branch-to-PR
//! API searches, and selecting the SARIF upload ref.

/// Return the pull-request number encoded in a Trunk merge-queue branch name.
///
/// Matches the generic shape `^trunk-[^/]+/pr-(\d+)/` and returns the digits
/// of `<N>`. Returns `None` for ordinary branches (including developer branches
/// that merely start with `trunk-`, such as `trunk-migration/foo`).
pub fn pr_number_from_branch(branch: &str) -> Option<String> {
    let after_prefix = branch.strip_prefix("trunk-")?;
    let (kind, rest) = after_prefix.split_once('/')?;
    if kind.is_empty() {
        return None;
    }
    let (pr_segment, _tail) = rest.split_once('/')?;
    let digits = pr_segment.strip_prefix("pr-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.parse::<u64>().is_err() {
        return None;
    }
    Some(digits.to_owned())
}

/// Whether `branch` is a synthetic Trunk merge-queue branch carrying an
/// encoded PR number.
pub fn is_trunk_queue_branch(branch: &str) -> bool {
    pr_number_from_branch(branch).is_some()
}

#[cfg(test)]
mod tests {
    use super::{is_trunk_queue_branch, pr_number_from_branch};

    #[test]
    fn parses_all_trunk_queue_branch_flavours() {
        let cases = [
            ("trunk-merge/pr-42/550e8400-e29b-41d4-a716-446655440000", "42"),
            ("trunk-temp/pr-978/550e8400-e29b-41d4-a716-446655440000", "978"),
            (
                "trunk-conflict-investigation/pr-1234/550e8400-e29b-41d4-a716-446655440000/deadbeef",
                "1234",
            ),
            ("trunk-merge/pr-7/preflight", "7"),
            ("trunk-merge/pr-1/", "1"),
        ];

        for (branch, expected) in cases {
            assert!(is_trunk_queue_branch(branch), "expected trunk branch: {branch}");
            assert_eq!(pr_number_from_branch(branch).as_deref(), Some(expected), "{branch}");
        }
    }

    #[test]
    fn rejects_non_trunk_and_malformed_branch_names() {
        let cases = [
            "main",
            "boss/exec_abc123",
            "gh-readonly-queue/main/pr-42-abc",
            "trunk-cutover",
            "trunk-cutover/docs",
            "trunk-/pr-42/uuid",
            "trunk-merge/pr-42",
            "trunk-merge/pr-/uuid",
            "trunk-merge/pr-abc/uuid",
            "trunk-merge/pr-+42/uuid",
            "trunk-merge/pr-42a/uuid",
            "trunk-merge/notapr-42/uuid",
            "other/trunk-merge/pr-42/uuid",
        ];

        for branch in cases {
            assert!(!is_trunk_queue_branch(branch), "unexpected match: {branch}");
            assert_eq!(pr_number_from_branch(branch), None, "{branch}");
        }
    }
}
