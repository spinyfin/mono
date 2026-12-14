//! GitHub Git-Trees API helper: enumerate a repo's file tree at a ref.
//!
//! Uses `gh api` (same credential path as [`crate::contents`]) so the
//! `gh` CLI installation owns authentication — no second token surface.
//!
//! Three primitives, deliberately kept separate so a caller that already
//! knows the repo's default branch or HEAD sha can skip the calls it does
//! not need:
//!
//! - [`fetch_default_branch`] — one call, `repos/{owner}/{repo}`.
//! - [`fetch_head_sha`] — one *cheap* call. The
//!   `application/vnd.github.sha` media type makes the commits endpoint
//!   return the bare 40-char commit sha instead of the full commit
//!   object, which is what makes cache validation affordable enough to
//!   run on every list.
//! - [`fetch_tree`] — one call with `recursive=1`, the whole tree in a
//!   single round trip (the Contents API would need one call per
//!   directory).
//!
//! Failures are classified into [`TreeApiErrorKind`] rather than
//! collapsed into a single opaque error, because the four cases a UI
//! must distinguish (missing auth, rate limit, missing repo, offline)
//! need four different remedies.

use crate::gh_runner::gh_output;

/// One blob in a repo's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeBlob {
    /// Repo-relative path, e.g. `docs/design-docs/foo.md`.
    pub path: String,
    /// Blob size in bytes as GitHub reports it. `None` when the field
    /// is absent (GitHub omits it for some entry types).
    pub size: Option<u64>,
}

/// A repo's tree at one commit, already filtered to the blobs the
/// caller asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTree {
    /// The commit sha the tree was read at.
    pub sha: String,
    pub blobs: Vec<TreeBlob>,
    /// GitHub's own `truncated` flag: the repo has more entries than a
    /// single recursive response can carry (>100k entries or >7 MB).
    /// Surfaced rather than silently ignored so the UI can say the
    /// listing is partial instead of quietly showing a subset.
    pub truncated: bool,
}

/// One immutable Git-tree entry. Unlike [`TreeBlob`], this preserves object
/// identity and entry kind so source collectors can distinguish ordinary
/// files, symlinks, and submodule pointers without resolving a mutable ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTreeEntry {
    /// Repo-relative path at the requested commit.
    pub path: String,
    /// Git object id from the tree entry.
    pub object_sha: String,
    /// Git file mode, such as `100644`, `120000`, or `160000`.
    pub mode: String,
    /// GitHub tree entry type, normally `blob` or `commit` for a submodule.
    pub object_type: String,
    /// Blob size when GitHub supplies it. Submodule pointers have no size.
    pub size: Option<u64>,
}

/// A selected set of entries from a tree at an immutable commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTree {
    pub sha: String,
    pub entries: Vec<PinnedTreeEntry>,
    /// A truncated recursive response cannot prove that every requested path
    /// was seen, so source collectors must fail closed instead of treating it
    /// as a complete manifest.
    pub truncated: bool,
}

/// Why a GitHub tree/blob read failed, in the terms a UI needs to pick
/// a remedy. Anything that is not recognisably one of the first four
/// is [`Self::Unreachable`] — the catch-all for offline, DNS failure, a
/// missing `gh` binary, or a 5xx.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeApiErrorKind {
    /// 403/429 with rate-limit wording. Retrying immediately will fail
    /// the same way; the remedy is to wait or authenticate.
    RateLimited,
    /// 401/403 without rate-limit wording: the token is missing,
    /// expired, or lacks access to a private repo.
    NotAuthorized,
    /// 404: the repo (or ref) does not exist, or the token cannot see
    /// it. GitHub deliberately returns 404 rather than 403 for private
    /// repos an unauthorized token asks about, so this and
    /// `NotAuthorized` are genuinely ambiguous — the message says so.
    NotFound,
    /// Engine-originated GitHub API traffic is paused. Not a network
    /// failure and not retryable until traffic is resumed.
    Paused,
    /// Everything else: network failure, `gh` not installed, 5xx.
    Unreachable,
}

/// A classified failure from a `gh api` call against the trees/blobs
/// endpoints. Carries `gh`'s own message so the UI can show what
/// actually went wrong under the category headline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeApiError {
    pub kind: TreeApiErrorKind,
    pub message: String,
}

impl std::fmt::Display for TreeApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TreeApiError {}

type TreeResult<T> = std::result::Result<T, TreeApiError>;

/// Classify a failed `gh api` invocation from its stderr.
///
/// Order matters: the rate-limit check runs before the generic
/// 401/403 check because a rate-limit response *is* an HTTP 403, and
/// telling the user to re-authenticate when they are simply throttled
/// sends them down the wrong path entirely.
///
/// Pure (no I/O) so every branch is pinned by unit tests.
fn classify_failure(stderr: &str) -> TreeApiError {
    let message = stderr.trim().to_owned();
    let kind = match git_utils::gh_cli::classify_failure(&message) {
        git_utils::gh_cli::GhFailure::RateLimited => TreeApiErrorKind::RateLimited,
        git_utils::gh_cli::GhFailure::NotAuthorized => TreeApiErrorKind::NotAuthorized,
        git_utils::gh_cli::GhFailure::NotFound => TreeApiErrorKind::NotFound,
        git_utils::gh_cli::GhFailure::Other => TreeApiErrorKind::Unreachable,
    };
    TreeApiError {
        kind,
        // An empty stderr would render as a blank error in the UI. Fall
        // back to the category name so there is always something to show.
        message: if message.is_empty() {
            "GitHub request failed with no diagnostic output".to_owned()
        } else {
            message
        },
    }
}

/// Map a `gh` spawn/`io` failure onto a classified tree error.
///
/// A paused gate is [`TreeApiErrorKind::Paused`] so callers can skip
/// retries and avoid treating the pause as "GitHub is unreachable".
/// A spawn failure (no `gh` on PATH) is [`TreeApiErrorKind::Unreachable`].
fn spawn_error(err: std::io::Error) -> TreeApiError {
    if crate::is_github_paused_io(&err) {
        TreeApiError {
            kind: TreeApiErrorKind::Paused,
            message: crate::GITHUB_PAUSED_MESSAGE.to_owned(),
        }
    } else {
        TreeApiError {
            kind: TreeApiErrorKind::Unreachable,
            message: format!("could not run `gh`: {err}"),
        }
    }
}

/// Run `gh <args>` and return stdout, classifying any failure.
///
/// A spawn failure (no `gh` on PATH) is [`TreeApiErrorKind::Unreachable`]
/// — from the operator's point of view it is the same "can't reach
/// GitHub from here" condition as being offline.
async fn gh_api(args: &[&str]) -> TreeResult<Vec<u8>> {
    let output = gh_output(args).await.map_err(spawn_error)?;
    if !output.status.success() {
        return Err(classify_failure(&String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

/// The repo's default branch name (`main`, `master`, …).
pub async fn fetch_default_branch(owner: &str, repo: &str) -> TreeResult<String> {
    let endpoint = format!("repos/{owner}/{repo}");
    let stdout = gh_api(&["api", &endpoint, "--jq", ".default_branch"]).await?;
    let branch = String::from_utf8_lossy(&stdout).trim().to_owned();
    if branch.is_empty() {
        return Err(TreeApiError {
            kind: TreeApiErrorKind::Unreachable,
            message: format!("`gh api {endpoint}` returned no default_branch"),
        });
    }
    Ok(branch)
}

/// How long [`DefaultBranchCache`] reuses a repository's default branch. The
/// default branch almost never changes, so one lookup per repository per
/// window replaces one per caller pass.
pub const DEFAULT_BRANCH_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// A per-repository cache of default-branch names with a time-to-live. A
/// failed lookup is never cached, so the caller retries on its next pass.
#[derive(Default)]
pub struct DefaultBranchCache {
    entries: std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
}

impl DefaultBranchCache {
    /// The cached default branch for `key` (e.g. `owner/repo`), or the result
    /// of `fetch`, which is then cached.
    pub async fn get_or_fetch<E, F, Fut>(&self, key: &str, fetch: F) -> Result<String, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String, E>>,
    {
        if let Ok(guard) = self.entries.lock()
            && let Some((branch, fetched)) = guard.get(key)
            && fetched.elapsed() < DEFAULT_BRANCH_CACHE_TTL
        {
            return Ok(branch.clone());
        }
        let branch = fetch().await?;
        if let Ok(mut guard) = self.entries.lock() {
            guard.insert(key.to_owned(), (branch.clone(), std::time::Instant::now()));
        }
        Ok(branch)
    }
}

/// [`fetch_default_branch`] served from a process-wide [`DefaultBranchCache`].
pub async fn fetch_default_branch_cached(owner: &str, repo: &str) -> TreeResult<String> {
    static CACHE: std::sync::OnceLock<DefaultBranchCache> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(Default::default)
        .get_or_fetch(&format!("{owner}/{repo}"), || fetch_default_branch(owner, repo))
        .await
}

/// The commit sha at the tip of `git_ref`.
///
/// `Accept: application/vnd.github.sha` makes GitHub return the bare
/// sha as the response body rather than the full commit object — a few
/// dozen bytes instead of a few KB. That is what makes it cheap enough
/// to call on every listing as a cache validator.
pub async fn fetch_head_sha(owner: &str, repo: &str, git_ref: &str) -> TreeResult<String> {
    let endpoint = format!("repos/{owner}/{repo}/commits/{git_ref}");
    let stdout = gh_api(&["api", &endpoint, "-H", "Accept: application/vnd.github.sha"]).await?;
    let sha = String::from_utf8_lossy(&stdout).trim().to_owned();
    if sha.is_empty() {
        return Err(TreeApiError {
            kind: TreeApiErrorKind::Unreachable,
            message: format!("`gh api {endpoint}` returned an empty sha"),
        });
    }
    Ok(sha)
}

/// Shared `gh api` + JSON parse for a Git tree. `recursive` is the
/// whole-repo listing used by document browsers; source capture walks one
/// changed directory at a time without `recursive=1` so GitHub's 100k-entry
/// truncation limit cannot fail a monorepo capture.
fn tree_endpoint(owner: &str, repo: &str, sha: &str, recursive: bool) -> String {
    if recursive {
        format!("repos/{owner}/{repo}/git/trees/{sha}?recursive=1")
    } else {
        format!("repos/{owner}/{repo}/git/trees/{sha}")
    }
}

async fn fetch_tree_body(owner: &str, repo: &str, sha: &str, recursive: bool) -> TreeResult<serde_json::Value> {
    let endpoint = tree_endpoint(owner, repo, sha, recursive);
    let stdout = gh_api(&["api", &endpoint]).await?;
    serde_json::from_slice(&stdout).map_err(|e| TreeApiError {
        kind: TreeApiErrorKind::Unreachable,
        message: format!("could not parse the tree response from `gh api {endpoint}`: {e}"),
    })
}

/// The full recursive tree at `sha`, keeping only blobs whose path
/// satisfies `keep_path`.
///
/// Filtering happens here rather than in the caller so the (large)
/// unfiltered entry list never escapes this function.
pub async fn fetch_tree<F>(owner: &str, repo: &str, sha: &str, keep_path: F) -> TreeResult<RepoTree>
where
    F: Fn(&str) -> bool,
{
    let body = fetch_tree_body(owner, repo, sha, true).await?;
    Ok(parse_tree(sha, &body, keep_path))
}

fn directory_tree_ref(commit_sha: &str, directory: &str) -> String {
    if directory.is_empty() {
        commit_sha.to_owned()
    } else {
        format!("{commit_sha}:{}", encode_repo_path(directory))
    }
}

/// Percent-encode a repository path for a GitHub tree or blob URL.
///
/// Unreserved characters (`A-Z a-z 0-9 - . _ ~`) and `/` pass through;
/// everything else becomes an uppercase `%XX` escape of its UTF-8 bytes.
/// `/` is preserved so this encodes a repo-relative path, not a single
/// path component. A sibling helper,
/// `boss_engine_driver::grok::turn_end_recovery::percent_encode_path_component`,
/// escapes `/` and is the right choice for opaque single segments — do
/// not add a third encoder.
pub fn encode_tree_path(path: &str) -> String {
    encode_repo_path(path)
}

/// Encode a repository path for GitHub URLs, preserving directory separators.
pub fn encode_repo_path(path: &str) -> String {
    path.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => (byte as char).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Immediate children of `directory` at `commit_sha`, without walking the
/// rest of the repository. `directory` is empty for the tree root. Entry
/// paths in the result are GitHub's directory-relative names (the file
/// basename), not repo-relative paths.
pub async fn fetch_pinned_tree_directory<F>(
    owner: &str,
    repo: &str,
    commit_sha: &str,
    directory: &str,
    keep_path: F,
) -> TreeResult<PinnedTree>
where
    F: Fn(&str) -> bool,
{
    let tree_ref = directory_tree_ref(commit_sha, directory);
    let body = fetch_tree_body(owner, repo, &tree_ref, false).await?;
    Ok(parse_pinned_tree(commit_sha, &body, keep_path))
}

/// Map a `git/trees` response body into a [`RepoTree`], keeping only
/// `blob` entries whose path passes `keep_path`.
///
/// Non-blob entries (`tree`, `commit` — the latter is a submodule
/// pointer) are dropped: the caller reconstructs directory structure
/// from the surviving blob paths, and a submodule is not a file we can
/// fetch. Kept as a pure `Value -> RepoTree` function so the filtering
/// is testable without a network call.
fn parse_tree<F>(sha: &str, body: &serde_json::Value, keep_path: F) -> RepoTree
where
    F: Fn(&str) -> bool,
{
    let blobs = body["tree"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| entry["type"].as_str() == Some("blob"))
                .filter_map(|entry| {
                    let path = entry["path"].as_str()?;
                    if !keep_path(path) {
                        return None;
                    }
                    Some(TreeBlob {
                        path: path.to_owned(),
                        size: entry["size"].as_u64(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    RepoTree {
        sha: sha.to_owned(),
        blobs,
        truncated: body["truncated"].as_bool().unwrap_or(false),
    }
}

/// Pure parser for the immutable tree-entry manifest used by source capture.
fn parse_pinned_tree<F>(sha: &str, body: &serde_json::Value, keep_path: F) -> PinnedTree
where
    F: Fn(&str) -> bool,
{
    let entries = body["tree"]
        .as_array()
        .map(|tree| {
            tree.iter()
                .filter_map(|entry| {
                    let path = entry["path"].as_str()?;
                    if !keep_path(path) {
                        return None;
                    }
                    let object_sha = entry["sha"].as_str()?;
                    let mode = entry["mode"].as_str()?;
                    let object_type = entry["type"].as_str()?;
                    Some(PinnedTreeEntry {
                        path: path.to_owned(),
                        object_sha: object_sha.to_owned(),
                        mode: mode.to_owned(),
                        object_type: object_type.to_owned(),
                        size: entry["size"].as_u64(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    PinnedTree {
        sha: sha.to_owned(),
        entries,
        truncated: body["truncated"].as_bool().unwrap_or(false),
    }
}

/// Outcome of a blob read that may have been a conditional revalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobFetch {
    /// HTTP 200: file text plus the ETag to store for the next
    /// `If-None-Match`. `rate_limit_remaining` is GitHub's
    /// `X-RateLimit-Remaining` when `--include` captured it.
    Content {
        text: String,
        etag: Option<String>,
        rate_limit_remaining: Option<u32>,
    },
    /// HTTP 304: the caller's cached copy is still current. A 304 does
    /// not consume REST rate-limit quota.
    NotModified { rate_limit_remaining: Option<u32> },
}

/// Contents-API GET with optional `If-None-Match`.
///
/// A 304 is [`BlobFetch::NotModified`], not an error — the caller keeps
/// serving its cached copy. A 404 is still [`TreeApiErrorKind::NotFound`]
/// so the caller can decide whether to discard a cache entry (first
/// load) or keep it (revalidation of a deleted branch).
pub async fn fetch_blob(
    owner: &str,
    repo: &str,
    path: &str,
    git_ref: &str,
    etag: Option<&str>,
) -> TreeResult<BlobFetch> {
    let (_endpoint, args) = crate::contents::raw_content_args_conditional(owner, repo, path, git_ref, etag);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = gh_output(&arg_refs).await.map_err(spawn_error)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    match crate::contents::classify_contents_with_headers(output.status.success(), &output.stdout, &stderr) {
        Ok(crate::contents::ContentsFetch::Body {
            text,
            etag,
            rate_limit_remaining,
        }) => Ok(BlobFetch::Content {
            text,
            etag,
            rate_limit_remaining,
        }),
        Ok(crate::contents::ContentsFetch::NotModified { rate_limit_remaining }) => {
            Ok(BlobFetch::NotModified { rate_limit_remaining })
        }
        Ok(crate::contents::ContentsFetch::NotFound) => Err(TreeApiError {
            kind: TreeApiErrorKind::NotFound,
            message: if stderr.trim().is_empty() {
                "GitHub returned 404".to_owned()
            } else {
                stderr.trim().to_owned()
            },
        }),
        Err(err) => Err(classify_failure(&err.to_string())),
    }
}

/// Whether `path` names a markdown file, by extension. Case-insensitive
/// so `README.MD` is included.
pub fn is_markdown_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_classifies_ahead_of_the_403_it_arrives_as() {
        // A rate-limit response *is* an HTTP 403. Classifying it as
        // NotAuthorized would tell the user to re-authenticate when
        // waiting is the actual remedy — so the ordering in
        // `classify_failure` is load-bearing, not incidental.
        let err = classify_failure("gh: API rate limit exceeded (HTTP 403)");
        assert_eq!(err.kind, TreeApiErrorKind::RateLimited);
    }

    #[test]
    fn non_rate_limit_403_classifies_as_not_authorized() {
        let err = classify_failure("Resource not accessible by integration (HTTP 403)");
        assert_eq!(err.kind, TreeApiErrorKind::NotAuthorized);
    }

    #[test]
    fn secondary_rate_limit_classifies_as_rate_limited() {
        let err = classify_failure("You have exceeded a secondary rate limit (HTTP 403)");
        assert_eq!(err.kind, TreeApiErrorKind::RateLimited);
    }

    #[test]
    fn http_429_classifies_as_rate_limited() {
        let err = classify_failure("gh: Too Many Requests (HTTP 429)");
        assert_eq!(err.kind, TreeApiErrorKind::RateLimited);
    }

    #[test]
    fn plain_403_classifies_as_not_authorized() {
        let err = classify_failure("gh: Resource not accessible by integration (HTTP 403)");
        assert_eq!(err.kind, TreeApiErrorKind::NotAuthorized);
    }

    #[test]
    fn bad_credentials_classifies_as_not_authorized() {
        let err = classify_failure("gh: Bad credentials (HTTP 401)");
        assert_eq!(err.kind, TreeApiErrorKind::NotAuthorized);
    }

    #[test]
    fn not_found_classifies_as_not_found() {
        let err = classify_failure("gh: Not Found (HTTP 404)");
        assert_eq!(err.kind, TreeApiErrorKind::NotFound);
    }

    #[test]
    fn network_failure_classifies_as_unreachable() {
        let err = classify_failure("error connecting to api.github.com: dial tcp: lookup failed");
        assert_eq!(err.kind, TreeApiErrorKind::Unreachable);
        assert!(err.message.contains("dial tcp"), "gh's own message is preserved");
    }

    #[test]
    fn empty_stderr_still_yields_a_showable_message() {
        // A blank message would render as an empty error row in the UI.
        let err = classify_failure("   \n ");
        assert_eq!(err.kind, TreeApiErrorKind::Unreachable);
        assert!(!err.message.is_empty());
    }

    #[test]
    fn paused_io_error_classifies_as_paused_not_unreachable() {
        let err = spawn_error(crate::github_paused_io_error());
        assert_eq!(err.kind, TreeApiErrorKind::Paused);
        assert_eq!(err.message, crate::GITHUB_PAUSED_MESSAGE);
        let other = spawn_error(std::io::Error::new(std::io::ErrorKind::NotFound, "gh"));
        assert_eq!(other.kind, TreeApiErrorKind::Unreachable);
    }

    #[test]
    fn markdown_extensions_match_case_insensitively() {
        assert!(is_markdown_path("docs/design-docs/foo.md"));
        assert!(is_markdown_path("README.MD"));
        assert!(is_markdown_path("notes.markdown"));

        assert!(!is_markdown_path("src/main.rs"));
        assert!(!is_markdown_path("docs/mdbook.toml"));
        // A directory *named* `.md` has no extension of its own; only
        // trailing-extension matches count.
        assert!(!is_markdown_path("md/readme.txt"));
    }

    fn sample_tree_body() -> serde_json::Value {
        serde_json::json!({
            "sha": "deadbeef",
            "truncated": false,
            "tree": [
                { "path": "docs", "type": "tree", "sha": "tree", "mode": "040000" },
                { "path": "docs/design.md", "type": "blob", "sha": "design", "mode": "100644", "size": 1234 },
                { "path": "README.md", "type": "blob", "sha": "readme", "mode": "100644", "size": 42 },
                { "path": "src/main.rs", "type": "blob", "sha": "main", "mode": "100755", "size": 99 },
                { "path": "vendor/lib", "type": "commit", "sha": "submodule", "mode": "160000" },
                { "path": "notes.markdown", "type": "blob", "sha": "notes", "mode": "120000" },
            ]
        })
    }

    #[test]
    fn parse_tree_keeps_only_matching_blobs() {
        let tree = parse_tree("abc123", &sample_tree_body(), is_markdown_path);
        assert_eq!(tree.sha, "abc123");
        assert!(!tree.truncated);
        assert_eq!(
            tree.blobs,
            vec![
                TreeBlob {
                    path: "docs/design.md".to_owned(),
                    size: Some(1234)
                },
                TreeBlob {
                    path: "README.md".to_owned(),
                    size: Some(42)
                },
                // Size absent in the response => None, entry still kept.
                TreeBlob {
                    path: "notes.markdown".to_owned(),
                    size: None
                },
            ]
        );
    }

    #[test]
    fn parse_tree_drops_tree_and_submodule_entries() {
        // `docs` (a tree) and `vendor/lib` (a submodule pointer) must not
        // appear even under a filter that would accept any path — the
        // caller reconstructs directories from blob paths, and a
        // submodule is not a fetchable file.
        let tree = parse_tree("abc123", &sample_tree_body(), |_| true);
        let paths: Vec<&str> = tree.blobs.iter().map(|b| b.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["docs/design.md", "README.md", "src/main.rs", "notes.markdown"]
        );
    }

    #[test]
    fn pinned_tree_preserves_object_metadata_for_non_blob_entries() {
        let tree = parse_pinned_tree("abc123", &sample_tree_body(), |path| {
            path == "vendor/lib" || path == "notes.markdown"
        });
        assert_eq!(
            tree.entries,
            vec![
                PinnedTreeEntry {
                    path: "vendor/lib".to_owned(),
                    object_sha: "submodule".to_owned(),
                    mode: "160000".to_owned(),
                    object_type: "commit".to_owned(),
                    size: None,
                },
                PinnedTreeEntry {
                    path: "notes.markdown".to_owned(),
                    object_sha: "notes".to_owned(),
                    mode: "120000".to_owned(),
                    object_type: "blob".to_owned(),
                    size: None,
                },
            ]
        );
    }

    #[test]
    fn parse_tree_surfaces_githubs_truncated_flag() {
        let body = serde_json::json!({ "truncated": true, "tree": [] });
        assert!(parse_tree("abc123", &body, is_markdown_path).truncated);
    }

    #[test]
    fn parse_tree_tolerates_a_missing_tree_array() {
        // Degrade to an empty listing rather than panicking on a
        // response shape we didn't expect.
        let body = serde_json::json!({});
        let tree = parse_tree("abc123", &body, is_markdown_path);
        assert!(tree.blobs.is_empty());
        assert!(!tree.truncated);
    }

    #[test]
    fn blobs_only_tree_reader_keeps_legacy_entries_without_manifest_metadata() {
        let body = serde_json::json!({
            "tree": [{"path": "README.md", "type": "blob", "size": 42}]
        });
        assert_eq!(
            parse_tree("abc123", &body, |_| true).blobs,
            vec![TreeBlob {
                path: "README.md".to_owned(),
                size: Some(42),
            }]
        );
        assert!(parse_pinned_tree("abc123", &body, |_| true).entries.is_empty());
    }
}

#[cfg(test)]
mod directory_endpoint_tests {
    use super::*;
    #[test]
    fn directory_tree_endpoints_pin_root_nested_and_reserved_paths() {
        assert_eq!(
            tree_endpoint("acme", "widget", &directory_tree_ref("abc", ""), false),
            "repos/acme/widget/git/trees/abc"
        );
        assert_eq!(
            tree_endpoint("acme", "widget", &directory_tree_ref("abc", "src/nested"), false),
            "repos/acme/widget/git/trees/abc:src/nested"
        );
        assert_eq!(
            tree_endpoint("acme", "widget", &directory_tree_ref("abc", "with space/#hash"), false),
            "repos/acme/widget/git/trees/abc:with%20space/%23hash"
        );
        assert_eq!(
            tree_endpoint("acme", "widget", &directory_tree_ref("abc", "a~b"), false),
            "repos/acme/widget/git/trees/abc:a~b"
        );
    }
}
