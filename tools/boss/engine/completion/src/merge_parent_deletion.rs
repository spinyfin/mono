//! Deterministic both-parents deletion tripwire.
//!
//! Incident 002 (`tools/boss/docs/postmortems/incident-002-merge-conflict-\
//! deletion-blessed-by-review.md`): a merge-conflict / forward-port resolution
//! **deleted a feature a merged parent had just added** (flunge
//! `RecommendationBadge.tsx`, merged eight minutes earlier), rationalised it as
//! "supersedes", and the automated reviewer — anchored on the worker's *stated
//! purpose* — blessed the removal.
//!
//! The structural safeguard is a check
//! that never asks "did the worker mean to?" and only asks "did a merged parent
//! lose functionality?". For a PR that resolves a merge / forward-port, diff the
//! resolution against **both merge parents** — the PR's prior head AND the moved
//! base — not just `main`. Any file a **merged** parent added and the resolution
//! removes is a finding **regardless of the worker's stated rationale**.
//!
//! This module owns the deterministic, rename/move-aware computation. It is
//! anchored on the *fact* of the deletion, so a confident "supersedes" narrative
//! cannot walk through it (unlike a keyword- or prompt-only check). Diffing is
//! done through GitHub's compare API (`.files[]` with `status` and
//! `previous_filename`), so no local checkout is required.
//!
//! Symbol-level detection ("exported surface") is left to the reviewer rubric;
//! this engine-side tripwire is file-level, which is what caught the incident
//! (`RecommendationBadge.tsx` returned 404) and is deterministic without a
//! language-aware parser.

use anyhow::Result;
use boss_engine_gh_invocation::gh_compare_jq_blocking;
use boss_gh_telemetry::{callers, scope as gh_scope, scope_blocking};
use std::collections::BTreeSet;

/// One entry from GitHub's compare `.files[]` array.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CompareFile {
    pub filename: String,
    /// `added` | `removed` | `modified` | `renamed` | `copied` | `changed` |
    /// `unchanged`.
    pub status: String,
    /// Present for `renamed` / `copied` entries: the path before the move.
    #[serde(default)]
    pub previous_filename: Option<String>,
}

/// The set of files **added** between the two compared refs (`status == added`).
pub fn added_filenames(files: &[CompareFile]) -> BTreeSet<String> {
    files
        .iter()
        .filter(|f| f.status == "added")
        .map(|f| f.filename.clone())
        .collect()
}

/// The set of files **removed** between the two compared refs
/// (`status == removed`), rename/move-aware: a path that appears as some
/// entry's `previous_filename` was *moved*, not deleted, so it is excluded even
/// if GitHub also surfaced it as removed. This is what keeps a genuine refactor
/// (rename/relocate a file) from tripping the wire.
pub fn removed_filenames(files: &[CompareFile]) -> BTreeSet<String> {
    let moved_from: BTreeSet<&str> = files.iter().filter_map(|f| f.previous_filename.as_deref()).collect();
    files
        .iter()
        .filter(|f| f.status == "removed")
        .map(|f| f.filename.as_str())
        .filter(|p| !moved_from.contains(p))
        .map(str::to_owned)
        .collect()
}

/// The tripwire set: files a merged parent **added** since the fork AND the
/// resolution **removed**. Sorted, deduped. An empty result means the
/// resolution preserved every surface the merged parent contributed.
pub fn merged_parent_deletions(
    added_on_base: &BTreeSet<String>,
    removed_by_resolution: &BTreeSet<String>,
) -> Vec<String> {
    added_on_base.intersection(removed_by_resolution).cloned().collect()
}

/// Render the tripwire file set as reviewer/operator-facing description lines.
pub fn describe_deletions(files: &[String]) -> Vec<String> {
    files
        .iter()
        .map(|f| format!("`{f}` — added by a merged parent, removed by this resolution"))
        .collect()
}

/// Compute the both-parents deletion tripwire for a forward-port / merge
/// resolution.
///
/// - `head_before` — the PR head **before** the resolution (parent 1).
/// - `base_sha` — the moved base (`main`) at conflict-detection time; it has
///   absorbed the merged sibling's additions (parent 2).
/// - `head_after` — the resolved PR head.
///
/// Uses two GitHub compare calls with three-dot (merge-base) semantics:
/// 1. `compare/{head_before}...{base_sha}` → files the base gained since the
///    fork = what a merged parent added.
/// 2. `compare/{base_sha}...{head_after}` → files the resolution dropped from
///    the base (rename/move-aware).
///
/// The tripwire is their intersection: merged-parent-added files the resolution
/// removed. Returns rendered description lines; empty when clean.
///
/// **Fail-open:** any `gh` error returns an empty set (logged). A transient
/// GitHub failure must not false-halt a legitimate resolution; the reviewer
/// rubric is the backstop. This is a deliberate, operator-visible trade-off:
/// availability over a hard-closed gate on infra flakiness.
///
/// The policy body lives in [`compute_merged_parent_deletions_blocking`]; this
/// wrapper runs it on the blocking pool so async callers do not duplicate it.
pub async fn compute_merged_parent_deletions(
    repo_slug: &str,
    head_before: &str,
    base_sha: &str,
    head_after: &str,
) -> Vec<String> {
    let repo_slug = repo_slug.to_owned();
    let head_before = head_before.to_owned();
    let base_sha = base_sha.to_owned();
    let head_after = head_after.to_owned();
    tokio::task::spawn_blocking(move || {
        compute_merged_parent_deletions_blocking(&repo_slug, &head_before, &base_sha, &head_after)
    })
    .await
    .unwrap_or_default()
}

/// Single implementation of the both-parents deletion tripwire. Used directly
/// by the review-verdict applier (already inside `spawn_blocking`) and by
/// [`compute_merged_parent_deletions`] via the blocking pool. Same fail-open
/// contract: any `gh` error returns an empty set (logged).
pub fn compute_merged_parent_deletions_blocking(
    repo_slug: &str,
    head_before: &str,
    base_sha: &str,
    head_after: &str,
) -> Vec<String> {
    if head_before.is_empty() || base_sha.is_empty() || head_after.is_empty() {
        return Vec::new();
    }

    let added = match fetch_compare_files_blocking(repo_slug, head_before, base_sha) {
        Ok(files) => added_filenames(&files),
        Err(err) => {
            tracing::warn!(
                repo_slug,
                head_before,
                base_sha,
                error = %format!("{err:#}"),
                "merge_parent_deletion: compare(head_before...base) failed; \
                 tripwire fails open (no gate) for this pass",
            );
            return Vec::new();
        }
    };
    if added.is_empty() {
        return Vec::new();
    }

    let removed = match fetch_compare_files_blocking(repo_slug, base_sha, head_after) {
        Ok(files) => removed_filenames(&files),
        Err(err) => {
            tracing::warn!(
                repo_slug,
                base_sha,
                head_after,
                error = %format!("{err:#}"),
                "merge_parent_deletion: compare(base...head_after) failed; \
                 tripwire fails open (no gate) for this pass",
            );
            return Vec::new();
        }
    };

    describe_deletions(&merged_parent_deletions(&added, &removed))
}

pub use boss_engine_storage_values::attention_kinds::MERGED_PARENT_DELETION_SIGNOFF_ATTENTION_KIND as SIGNOFF_ATTENTION_KIND;
// The sign-off presentation is shared with storage, which files the attention
// item for the review-verdict applier; it lives below both so storage does not
// import this service. Re-exported so completion and the conflict ladder keep
// their existing paths.
pub use boss_engine_storage_values::merge_parent_signoff::{SIGNOFF_ATTENTION_TITLE, render_signoff_attention_body};

/// What the pr_review finalize pass should do after computing merge-parent
/// deletions. The attention is filed whenever the tripwire fired; the pass
/// stops only for a live item. Done/Archived items file the warning and
/// continue so revision-failure recording, the below-bar comment, and the
/// PR reconcile request still run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletionSignoffPostCompletion {
    pub file_attention: bool,
    pub stop_pass: bool,
}

/// Post-completion filing and return decision for a merge-parent deletion
/// tripwire. `already_terminal_item` is true when the producing card is
/// already Done or Archived (the blocking step is skipped in that case).
pub fn deletion_signoff_post_completion(
    has_deletions: bool,
    already_terminal_item: bool,
) -> DeletionSignoffPostCompletion {
    if !has_deletions {
        return DeletionSignoffPostCompletion {
            file_attention: false,
            stop_pass: false,
        };
    }
    DeletionSignoffPostCompletion {
        file_attention: true,
        stop_pass: !already_terminal_item,
    }
}

/// Fetch a PR's current head commit sha via the shared REST head reader.
/// Used by the escalation ladder's rung 0/1 result-gate (see
/// `CubeClient::verify_deletion_tripwire` in `coordinator.rs`) to learn
/// the sha a mechanical rung just pushed — `push_resolution` /
/// `rebase_workspace` don't return one (see their doc comments in
/// `coordinator.rs`).
///
/// Fail-open: any `gh` error or unparseable/empty response returns
/// `None`, matching [`compute_merged_parent_deletions`]'s own fail-open
/// contract — a transient GitHub failure must not block a legitimate
/// mechanical resolution. Attributed under
/// [`callers::MERGE_PARENT_DELETION`] so the call is visible to the same
/// GitHub-call accounting the merge poller budgets against.
pub async fn fetch_pr_head_sha(repo_slug: &str, pr_number: u64) -> Option<String> {
    gh_scope(
        callers::MERGE_PARENT_DELETION,
        git_utils::gh_cli::fetch_pr_head_sha_rest(repo_slug, pr_number, /* no_cache */ false),
    )
    .await
    .inspect_err(|err| {
        tracing::warn!(
            repo_slug,
            pr_number,
            error = %format!("{err:#}"),
            "merge_parent_deletion: fetch_pr_head_sha failed; tripwire fails open for this rung",
        );
    })
    .ok()
}

/// Fetch and parse the `.files[]` array of a GitHub compare between two refs.
fn fetch_compare_files_blocking(repo_slug: &str, base: &str, head: &str) -> Result<Vec<CompareFile>> {
    let trimmed = scope_blocking(callers::MERGE_PARENT_DELETION, || {
        gh_compare_jq_blocking(repo_slug, base, head, ".files // []")
    })?;
    parse_compare_files(&trimmed)
}

fn parse_compare_files(trimmed: &str) -> Result<Vec<CompareFile>> {
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    Ok(serde_json::from_str(trimmed)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf(filename: &str, status: &str, prev: Option<&str>) -> CompareFile {
        CompareFile {
            filename: filename.to_owned(),
            status: status.to_owned(),
            previous_filename: prev.map(str::to_owned),
        }
    }

    #[test]
    fn incident_002_deletion_is_flagged() {
        // The base gained RecommendationBadge.tsx (the merged sibling); the
        // resolution removed it.
        let added = added_filenames(&[
            cf("components/RecommendationBadge.tsx", "added", None),
            cf("backend/recommendations.ts", "modified", None),
        ]);
        let removed = removed_filenames(&[
            cf("components/RecommendationBadge.tsx", "removed", None),
            cf("components/PlanPageV2.tsx", "modified", None),
        ]);
        let deletions = merged_parent_deletions(&added, &removed);
        assert_eq!(deletions, vec!["components/RecommendationBadge.tsx".to_owned()]);
    }

    #[test]
    fn genuine_rename_is_not_flagged() {
        // The base added foo.rs; the resolution *renamed* it to bar.rs — a
        // move, not a deletion. GitHub reports the new path as `renamed` with
        // previous_filename=foo.rs and does not emit a `removed foo.rs`; but
        // even if it did (aggressive threshold), we exclude moved-from paths.
        let added = added_filenames(&[cf("src/foo.rs", "added", None)]);
        let removed = removed_filenames(&[
            cf("src/bar.rs", "renamed", Some("src/foo.rs")),
            cf("src/foo.rs", "removed", None), // belt-and-suspenders: still excluded
        ]);
        assert!(
            merged_parent_deletions(&added, &removed).is_empty(),
            "a renamed/moved file must not trip the tripwire",
        );
    }

    #[test]
    fn preserved_surface_is_not_flagged() {
        let added = added_filenames(&[cf("a.tsx", "added", None)]);
        // Resolution modified a.tsx but did not remove it.
        let removed = removed_filenames(&[cf("a.tsx", "modified", None)]);
        assert!(merged_parent_deletions(&added, &removed).is_empty());
    }

    #[test]
    fn removal_of_non_merged_parent_file_is_not_flagged() {
        // The resolution removed z.tsx, but z.tsx was NOT something a merged
        // parent added (it's not in `added`), so it is out of scope for this
        // tripwire (the PR's own churn, not merged-parent loss).
        let added = added_filenames(&[cf("a.tsx", "added", None)]);
        let removed = removed_filenames(&[cf("z.tsx", "removed", None)]);
        assert!(merged_parent_deletions(&added, &removed).is_empty());
    }

    #[test]
    fn multiple_deletions_sorted() {
        let added = added_filenames(&[
            cf("b.tsx", "added", None),
            cf("a.tsx", "added", None),
            cf("c.tsx", "added", None),
        ]);
        let removed = removed_filenames(&[cf("a.tsx", "removed", None), cf("b.tsx", "removed", None)]);
        assert_eq!(
            merged_parent_deletions(&added, &removed),
            vec!["a.tsx".to_owned(), "b.tsx".to_owned()],
        );
    }

    #[test]
    fn describe_deletions_is_readable() {
        let lines = describe_deletions(&["components/RecommendationBadge.tsx".to_owned()]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("RecommendationBadge.tsx"));
        assert!(lines[0].contains("merged parent"));
    }

    #[test]
    fn blocking_compute_short_circuits_on_empty_refs() {
        assert!(compute_merged_parent_deletions_blocking("org/repo", "", "base", "head").is_empty());
        assert!(compute_merged_parent_deletions_blocking("org/repo", "before", "", "head").is_empty());
        assert!(compute_merged_parent_deletions_blocking("org/repo", "before", "base", "").is_empty());
    }

    #[test]
    fn done_item_with_deletions_files_signoff_and_continues_the_finalize_pass() {
        let action = deletion_signoff_post_completion(true, true);
        assert!(action.file_attention, "the operator sign-off must still be filed");
        assert!(
            !action.stop_pass,
            "a Done/Archived item must continue through revision-failure recording, \
             the below-bar comment, and PR reconcile"
        );
    }

    #[test]
    fn live_item_with_deletions_files_signoff_and_stops_the_finalize_pass() {
        let action = deletion_signoff_post_completion(true, false);
        assert!(action.file_attention);
        assert!(action.stop_pass, "a live item must not auto-revise deleted merged code");
    }

    #[test]
    fn no_deletions_skips_signoff_and_continues() {
        let action = deletion_signoff_post_completion(false, false);
        assert!(!action.file_attention);
        assert!(!action.stop_pass);
    }

    #[test]
    fn compare_file_parses_github_shape() {
        let json = r#"[
            {"filename":"a.tsx","status":"added"},
            {"filename":"b.tsx","status":"renamed","previous_filename":"old_b.tsx"}
        ]"#;
        let files: Vec<CompareFile> = serde_json::from_str(json).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(added_filenames(&files), BTreeSet::from(["a.tsx".to_owned()]));
        assert_eq!(files[1].previous_filename.as_deref(), Some("old_b.tsx"));
    }
}
