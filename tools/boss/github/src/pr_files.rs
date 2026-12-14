//! Shared `gh pr view --json ...` fetch/parse helpers for callers that only
//! need a PR's changed-file paths (or a superset that includes them).
//!
//! Before this module existed, three call sites in `boss-engine`
//! (`design_detector`, `runner`, `stacked_pr_structuring`) each hand-rolled
//! their own `gh pr view <url> --json <fields>` shellout, exit-code check,
//! and JSON parse. `fetch_pr_view_json` centralizes the shellout (on top of
//! [`crate::gh_runner::run_gh`]'s existing spawn/exit-code boilerplate) for
//! any field set; [`parse_changed_file_paths`] and [`fetch_pr_changed_files`]
//! cover the common paths-only case.

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::gh_runner::{gh_output, run_gh};
use crate::pr_url::parse_pr_url_parts;

/// Immutable endpoints and presentation fields returned by GitHub's pull
/// request REST resource. Source collectors must use these SHAs rather than a
/// branch name or an ambient worker checkout.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PrComparisonMetadata {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub base_repository: String,
    pub head_repository: String,
    pub head_ref_name: String,
    pub base_sha: String,
    pub head_sha: String,
    pub changed_files: u64,
}

/// One file from GitHub's paginated `pulls/{number}/files` REST endpoint.
/// The API's `patch` is intentionally optional: omission is meaningful (for
/// example a binary or an API size cap) and callers must never equate it with
/// an empty diff.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PrFileInventoryEntry {
    pub filename: String,
    pub previous_filename: Option<String>,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
    pub patch: Option<String>,
    /// Commit ref carried by the Contents URL (merge-base ref for removed files).
    pub contents_ref: Option<String>,
}

/// One commit from GitHub's paginated `pulls/{number}/commits` REST endpoint.
/// `message` is the raw `commit.message` (headline plus body); the source
/// packet splits and size-caps it.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PrCommitInventoryEntry {
    pub sha: String,
    pub message: String,
}

/// Run `gh pr view <pr_url> --json <fields>` and parse stdout as JSON.
/// `fields` is a comma-separated list, e.g. `"files"` or
/// `"files,headRefName,baseRefName"` — callers that need more than the
/// changed-file paths (e.g. ref names, PR body, commits) use this directly
/// and pick their own fields out of the returned [`Value`].
pub async fn fetch_pr_view_json(pr_url: &str, fields: &str) -> Result<Value> {
    let display = format!("gh pr view {pr_url} --json {fields}");
    let stdout = run_gh(&["pr", "view", pr_url, "--json", fields], &display).await?;
    serde_json::from_str(&stdout).with_context(|| format!("failed to parse `{display}` JSON"))
}

/// Pure extraction of `files[].path` from a `gh pr view --json files...`
/// response. A missing or non-array `files` key yields an empty vec.
pub fn parse_changed_file_paths(root: &Value) -> Vec<String> {
    root.get("files")
        .and_then(|v| v.as_array())
        .map(|files| {
            files
                .iter()
                .filter_map(|f| f.get("path").and_then(|p| p.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Fetch a PR's changed-file paths: `gh pr view <pr_url> --json files` plus
/// [`parse_changed_file_paths`]. The paths-only convenience wrapper for
/// callers that don't need any other `gh pr view` field.
pub async fn fetch_pr_changed_files(pr_url: &str) -> Result<Vec<String>> {
    let root = fetch_pr_view_json(pr_url, "files").await?;
    Ok(parse_changed_file_paths(&root))
}

/// Transport failures preserve I/O errors (including the traffic gate) and
/// stderr so callers can classify retryable, authorization and quota failures.
#[derive(Debug, thiserror::Error)]
pub enum PrFetchError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("`gh api {endpoint}` failed (exit {exit}): {stderr}", exit = code.map_or_else(|| "signal".to_owned(), |code| code.to_string()))]
    Stderr {
        endpoint: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("invalid GitHub response: {0}")]
    InvalidResponse(String),
}

async fn fetch_pr_api_json(endpoint: &str, args: &[&str]) -> std::result::Result<Value, PrFetchError> {
    let output = gh_output(args).await?;
    parse_pr_api_output(endpoint, output)
}

fn parse_pr_api_output(endpoint: &str, output: std::process::Output) -> std::result::Result<Value, PrFetchError> {
    if !output.status.success() {
        return Err(PrFetchError::Stderr {
            endpoint: endpoint.to_owned(),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|err| PrFetchError::InvalidResponse(format!("failed to parse `gh api {endpoint}` JSON: {err}")))
}

/// Fetch current PR metadata, requesting revalidation rather than cached metadata.
pub async fn fetch_pr_metadata_json(pr_url: &str) -> std::result::Result<Value, PrFetchError> {
    let (owner, repo, number) = parse_pr_url_parts(pr_url)
        .ok_or_else(|| PrFetchError::InvalidResponse(format!("invalid PR URL `{pr_url}`")))?;
    let endpoint = format!("repos/{owner}/{repo}/pulls/{number}");
    fetch_pr_api_json(&endpoint, &["api", "-H", "Cache-Control: no-cache", &endpoint]).await
}

/// Fetch every page without checking coverage; callers choose when to validate
/// the count against comparison metadata.
pub async fn fetch_pr_files_json(repository: &str, number: u64) -> std::result::Result<Value, PrFetchError> {
    if !repository
        .split_once('/')
        .is_some_and(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
    {
        return Err(PrFetchError::InvalidResponse(format!(
            "invalid PR repository identity `{repository}`"
        )));
    }
    let endpoint = format!("repos/{repository}/pulls/{number}/files?per_page=100");
    fetch_pr_api_json(&endpoint, &["api", "--paginate", "--slurp", &endpoint]).await
}

/// Comparison fields needed even when a historical source fork was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrComparisonRevision {
    pub base_sha: String,
    pub head_sha: String,
    pub changed_files: u64,
}

/// Parse only the immutable endpoints and count, without requiring a live fork.
pub fn parse_pr_comparison_revision(value: &Value) -> Result<PrComparisonRevision> {
    let sha = |pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .with_context(|| format!("PR metadata is missing required `{pointer}`"))
    };
    Ok(PrComparisonRevision {
        base_sha: sha("/base/sha")?,
        head_sha: sha("/head/sha")?,
        changed_files: value
            .get("changed_files")
            .and_then(Value::as_u64)
            .context("PR metadata is missing required `changed_files`")?,
    })
}

fn into_anyhow(err: PrFetchError) -> anyhow::Error {
    match err {
        PrFetchError::Io(io_err) => anyhow::Error::new(io_err),
        other => anyhow::Error::new(other),
    }
}

/// Fetch canonical comparison metadata for a PR through the same `gh`
/// transport used elsewhere in Boss. A missing fork head repository or any
/// missing SHA is an error: source collection must not fall back to the
/// mutable base repository or branch tip.
///
/// Sends `Cache-Control: no-cache` to request revalidation of the pulls response.
/// Completion capture cross-checks `head.sha` against the delivered revision
/// head or the live head from the head-ref fetch before pinning a packet.
pub async fn fetch_pr_comparison_metadata(pr_url: &str) -> Result<PrComparisonMetadata> {
    let value = fetch_pr_metadata_json(pr_url).await.map_err(into_anyhow)?;
    parse_pr_comparison_metadata(&value)
}

/// Fetch every changed-file entry and reject partial coverage. GitHub's REST
/// endpoint is paginated and `gh --paginate --slurp` returns one nested array
/// per page; flattening only after checking the top-level shape keeps a
/// missing/changed response from looking like an empty comparison.
pub async fn fetch_complete_pr_file_inventory(
    repository: &str,
    number: u64,
    expected_changed_files: u64,
) -> Result<Vec<PrFileInventoryEntry>> {
    let value = fetch_pr_files_json(repository, number).await.map_err(into_anyhow)?;
    let entries = parse_paginated_pr_file_inventory(&value)?;
    if entries.len() as u64 != expected_changed_files {
        bail!(
            "GitHub changed-file coverage is incomplete: metadata reported {expected_changed_files} files but paginated inventory returned {}",
            entries.len(),
        );
    }
    Ok(entries)
}

/// Fetch every commit on a PR through the paginated REST endpoint. GitHub
/// returns commits oldest-first and caps the list at 250; callers size-cap
/// messages themselves. There is no `changed_files`-style expected count on
/// the PR resource, so completeness is "every page parsed".
pub async fn fetch_complete_pr_commit_inventory(repository: &str, number: u64) -> Result<Vec<PrCommitInventoryEntry>> {
    let (owner, repo) = repository
        .split_once('/')
        .filter(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
        .with_context(|| format!("invalid PR repository identity `{repository}`"))?;
    let endpoint = format!("repos/{owner}/{repo}/pulls/{number}/commits?per_page=100");
    let output = gh_output(&["api", "--paginate", "--slurp", &endpoint]).await?;
    if !output.status.success() {
        bail!(
            "`gh api --paginate {endpoint}` failed (exit {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("failed to parse paginated `gh api {endpoint}` JSON"))?;
    parse_paginated_pr_commit_inventory(&value)
}

/// Strict pure parser for the PR metadata contract used by source capture.
pub fn parse_pr_comparison_metadata(value: &Value) -> Result<PrComparisonMetadata> {
    let string = |pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .with_context(|| format!("PR metadata is missing required `{pointer}`"))
    };
    let revision = parse_pr_comparison_revision(value)?;
    Ok(PrComparisonMetadata {
        number: value
            .get("number")
            .and_then(Value::as_u64)
            .context("PR metadata is missing required `number`")?,
        title: string("/title")?,
        body: value.get("body").and_then(Value::as_str).map(str::to_owned),
        base_repository: string("/base/repo/full_name")?,
        head_repository: string("/head/repo/full_name")?,
        head_ref_name: string("/head/ref")?,
        base_sha: revision.base_sha,
        head_sha: revision.head_sha,
        changed_files: revision.changed_files,
    })
}

/// Parse `gh api --paginate --slurp` output without silently accepting a
/// missing page, a malformed file entry, or an unexpected response shape.
pub fn parse_paginated_pr_file_inventory(value: &Value) -> Result<Vec<PrFileInventoryEntry>> {
    let pages = value
        .as_array()
        .context("paginated PR file inventory must be an array of pages")?;
    let mut entries = Vec::new();
    for (page_index, page) in pages.iter().enumerate() {
        let page = page
            .as_array()
            .with_context(|| format!("PR file inventory page {page_index} is not an array"))?;
        for (entry_index, entry) in page.iter().enumerate() {
            let required = |name: &str| {
                entry
                    .get(name)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .with_context(|| {
                        format!("PR file inventory page {page_index} entry {entry_index} is missing `{name}`")
                    })
            };
            entries.push(PrFileInventoryEntry {
                filename: required("filename")?,
                previous_filename: entry
                    .get("previous_filename")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                status: required("status")?,
                additions: entry.get("additions").and_then(Value::as_u64).with_context(|| {
                    format!("PR file inventory page {page_index} entry {entry_index} is missing `additions`")
                })?,
                deletions: entry.get("deletions").and_then(Value::as_u64).with_context(|| {
                    format!("PR file inventory page {page_index} entry {entry_index} is missing `deletions`")
                })?,
                patch: entry.get("patch").and_then(Value::as_str).map(str::to_owned),
                contents_ref: entry
                    .get("contents_url")
                    .and_then(Value::as_str)
                    .and_then(|url| url.split_once('?'))
                    .and_then(|(_, query)| query.split('&').find_map(|part| part.strip_prefix("ref=")))
                    .filter(|sha| !sha.is_empty())
                    .map(str::to_owned),
            });
        }
    }
    Ok(entries)
}

/// Parse `gh api --paginate --slurp` output for PR commits. A missing `sha`
/// or `commit.message` is an error rather than a silently skipped entry.
pub fn parse_paginated_pr_commit_inventory(value: &Value) -> Result<Vec<PrCommitInventoryEntry>> {
    let pages = value
        .as_array()
        .context("paginated PR commit inventory must be an array of pages")?;
    let mut entries = Vec::new();
    for (page_index, page) in pages.iter().enumerate() {
        let page = page
            .as_array()
            .with_context(|| format!("PR commit inventory page {page_index} is not an array"))?;
        for (entry_index, entry) in page.iter().enumerate() {
            let sha = entry
                .get("sha")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .with_context(|| {
                    format!("PR commit inventory page {page_index} entry {entry_index} is missing `sha`")
                })?;
            let message = entry
                .pointer("/commit/message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .with_context(|| {
                    format!("PR commit inventory page {page_index} entry {entry_index} is missing `commit.message`")
                })?;
            entries.push(PrCommitInventoryEntry { sha, message });
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_changed_file_paths_extracts_paths() {
        let root = serde_json::json!({
            "files": [
                {"path": "src/a.rs", "changeType": "MODIFIED"},
                {"path": "src/b.rs", "changeType": "ADDED"},
            ]
        });
        assert_eq!(parse_changed_file_paths(&root), vec!["src/a.rs", "src/b.rs"]);
    }

    #[test]
    fn parse_changed_file_paths_missing_files_key_is_empty() {
        let root = serde_json::json!({"headRefName": "foo"});
        assert!(parse_changed_file_paths(&root).is_empty());
    }

    #[test]
    fn parse_changed_file_paths_non_array_files_is_empty() {
        let root = serde_json::json!({"files": "not-an-array"});
        assert!(parse_changed_file_paths(&root).is_empty());
    }

    #[test]
    fn parse_changed_file_paths_skips_entries_without_path() {
        let root = serde_json::json!({"files": [{"changeType": "MODIFIED"}, {"path": "src/c.rs"}]});
        assert_eq!(parse_changed_file_paths(&root), vec!["src/c.rs"]);
    }

    #[test]
    fn comparison_metadata_requires_immutable_repositories_and_endpoints() {
        let value = serde_json::json!({
            "number": 8,
            "title": "Pin sources",
            "body": null,
            "changed_files": 2,
            "base": {"repo": {"full_name": "acme/widget"}, "sha": "a"},
            "head": {"repo": {"full_name": "fork/widget"}, "ref": "review-guide-sources", "sha": "b"},
        });
        assert_eq!(
            parse_pr_comparison_metadata(&value).unwrap(),
            PrComparisonMetadata {
                number: 8,
                title: "Pin sources".to_owned(),
                body: None,
                base_repository: "acme/widget".to_owned(),
                head_repository: "fork/widget".to_owned(),
                head_ref_name: "review-guide-sources".to_owned(),
                base_sha: "a".to_owned(),
                head_sha: "b".to_owned(),
                changed_files: 2,
            }
        );
        let no_head_repo = serde_json::json!({
            "number": 8, "title": "Pin sources", "changed_files": 0,
            "base": {"repo": {"full_name": "acme/widget"}, "sha": "a"},
            "head": {"repo": null, "sha": "b"},
        });
        assert!(parse_pr_comparison_metadata(&no_head_repo).is_err());
        assert_eq!(
            parse_pr_comparison_revision(&no_head_repo).unwrap(),
            PrComparisonRevision {
                base_sha: "a".into(),
                head_sha: "b".into(),
                changed_files: 0,
            }
        );
    }

    #[test]
    fn paginated_inventory_preserves_rename_and_missing_patch() {
        let pages = serde_json::json!([[
            {"filename": "new.rs", "previous_filename": "old.rs", "status": "renamed", "additions": 1, "deletions": 1},
            {"filename": "image.png", "status": "modified", "additions": 0, "deletions": 0, "patch": null}
        ]]);
        assert_eq!(
            parse_paginated_pr_file_inventory(&pages).unwrap(),
            vec![
                PrFileInventoryEntry {
                    filename: "new.rs".to_owned(),
                    previous_filename: Some("old.rs".to_owned()),
                    status: "renamed".to_owned(),
                    additions: 1,
                    deletions: 1,
                    patch: None,
                    contents_ref: None,
                },
                PrFileInventoryEntry {
                    filename: "image.png".to_owned(),
                    previous_filename: None,
                    status: "modified".to_owned(),
                    additions: 0,
                    deletions: 0,
                    patch: None,
                    contents_ref: None,
                },
            ]
        );
    }

    #[test]
    fn paginated_inventory_rejects_missing_file_keys() {
        let pages = serde_json::json!([[{"filename": "a.rs", "status": "modified", "additions": 1}]]);
        assert!(parse_paginated_pr_file_inventory(&pages).is_err());
    }

    #[test]
    fn paginated_commits_preserve_headline_and_body() {
        let pages = serde_json::json!([[
            {"sha": "abc", "commit": {"message": "Fix retry\n\nRegression from #12."}},
            {"sha": "def", "commit": {"message": "single line"}}
        ]]);
        assert_eq!(
            parse_paginated_pr_commit_inventory(&pages).unwrap(),
            vec![
                PrCommitInventoryEntry {
                    sha: "abc".to_owned(),
                    message: "Fix retry\n\nRegression from #12.".to_owned(),
                },
                PrCommitInventoryEntry {
                    sha: "def".to_owned(),
                    message: "single line".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn paginated_commits_reject_missing_sha_or_message() {
        let no_sha = serde_json::json!([[{"commit": {"message": "x"}}]]);
        assert!(parse_paginated_pr_commit_inventory(&no_sha).is_err());
        let no_message = serde_json::json!([[{"sha": "abc", "commit": {}}]]);
        assert!(parse_paginated_pr_commit_inventory(&no_message).is_err());
        let not_pages = serde_json::json!({"sha": "abc"});
        assert!(parse_paginated_pr_commit_inventory(&not_pages).is_err());
    }

    #[test]
    fn inventory_retains_contents_ref_for_live_and_removed_files() {
        let entries = parse_paginated_pr_file_inventory(&serde_json::json!([[
            {"filename":"live.rs", "status":"modified", "additions":1, "deletions":0,
             "contents_url":"https://api.github.com/repos/acme/repo/contents/live.rs?ref=head"},
            {"filename":"gone.rs", "status":"removed", "additions":0, "deletions":1,
             "contents_url":"https://api.github.com/repos/acme/repo/contents/gone.rs?ref=merge_base"}
        ]]))
        .unwrap();
        assert_eq!(entries[0].contents_ref.as_deref(), Some("head"));
        assert_eq!(entries[1].contents_ref.as_deref(), Some("merge_base"));
    }

    #[tokio::test]
    async fn anyhow_wrappers_preserve_typed_io_error_when_github_traffic_is_paused() {
        crate::with_github_traffic_enabled_for_test(false, async {
            let meta_err = fetch_pr_comparison_metadata("https://github.com/acme/repo/pull/1")
                .await
                .expect_err("metadata fetch must fail fast while paused");
            assert!(
                crate::is_github_paused(&meta_err),
                "metadata error must be recognized as paused: {meta_err:#}"
            );
            assert!(meta_err.downcast_ref::<std::io::Error>().is_some());

            let files_err = fetch_complete_pr_file_inventory("acme/repo", 1, 1)
                .await
                .expect_err("file inventory fetch must fail fast while paused");
            assert!(
                crate::is_github_paused(&files_err),
                "inventory error must be recognized as paused: {files_err:#}"
            );
            assert!(files_err.downcast_ref::<std::io::Error>().is_some());
        })
        .await;
    }
}

#[cfg(all(test, unix))]
mod transport_diagnostics_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn failures_preserve_endpoint_exit_status_and_cause() {
        let endpoint = "repos/o/r/pulls/1/files?per_page=100";
        let output = |status, stdout: &[u8], stderr: &[u8]| std::process::Output {
            status: std::process::ExitStatus::from_raw(status),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        };
        let err = parse_pr_api_output(endpoint, output(256, b"", b"quota exhausted")).unwrap_err();
        assert!(matches!(&err, PrFetchError::Stderr { code: Some(1), stderr, .. } if stderr == "quota exhausted"));
        assert!(err.to_string().contains(endpoint));
        assert!(err.to_string().contains("quota exhausted"));
        assert!(err.to_string().contains("exit 1"));
        let err = parse_pr_api_output(endpoint, output(0, b"not JSON", b"")).unwrap_err();
        assert!(matches!(&err, PrFetchError::InvalidResponse(_)));
        assert!(err.to_string().contains(endpoint));
        assert!(err.to_string().contains("expected ident"));
    }
}
