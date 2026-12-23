use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::github_http::{GITHUB_API_TIMEOUT, GithubOutcome, github_get};
use crate::input::{ChangeKind, ChangeSet, ChangedFile};
use tracing::{info, warn};

pub use crate::github_http::GithubRetryPolicy;

mod patch_line_deltas;

use patch_line_deltas::parse_file_diffs_from_git_patch;

/// Settings for best-effort GitHub API lookups.
///
/// The base URL supports GitHub Enterprise and mock servers in tests. The
/// per-request timeout remains explicit so callers cannot accidentally make
/// these lookups unbounded. Transient failures (timeouts, connection errors,
/// HTTP 5xx and 429) are retried under [`Self::retry`]; a dead GitHub still
/// fails inside that policy's budget.
#[derive(Clone, Copy)]
pub struct GithubApiContext<'a> {
    pub base_url: &'a str,
    pub timeout: Duration,
    pub retry: GithubRetryPolicy,
}

impl<'a> GithubApiContext<'a> {
    pub fn new(base_url: &'a str, timeout: Duration) -> Self {
        Self {
            base_url,
            timeout,
            retry: GithubRetryPolicy::production(),
        }
    }

    pub fn production(base_url: &'a str) -> Self {
        Self::new(base_url, GITHUB_API_TIMEOUT)
    }

    pub fn with_retry(mut self, retry: GithubRetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Same as [`Self::new`] but with short, unjittered retry delays for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn testing(base_url: &'a str, timeout: Duration) -> Self {
        Self::new(base_url, timeout).with_retry(GithubRetryPolicy::for_tests())
    }
}

/// The GitHub inputs required to run checkleft could not be retrieved before
/// the configured deadline.
#[derive(Debug)]
pub struct GithubApiTimeout {
    operation: &'static str,
    attempts: u32,
}

impl GithubApiTimeout {
    pub fn new(operation: &'static str) -> Self {
        Self::after_attempts(operation, 1)
    }

    pub fn after_attempts(operation: &'static str, attempts: u32) -> Self {
        Self {
            operation,
            attempts: attempts.max(1),
        }
    }
}

impl std::fmt::Display for GithubApiTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let attempts = self.attempts;
        let attempt_word = if attempts == 1 { "attempt" } else { "attempts" };
        write!(
            f,
            "GitHub API call timed out after {} seconds while {} (after {attempts} {attempt_word})",
            GITHUB_API_TIMEOUT.as_secs(),
            self.operation
        )
    }
}

impl std::error::Error for GithubApiTimeout {}

fn github_timeout(operation: &'static str, attempts: u32) -> anyhow::Error {
    GithubApiTimeout::after_attempts(operation, attempts).into()
}

/// Install the process-wide rustls crypto provider exactly once, before the
/// first TLS handshake. Shared by every authenticated GitHub API path (PR
/// description lookup here, and the Check Runs backend in
/// [`crate::annotate::check_run`]) so they all serialize through one `OnceLock`.
pub(crate) fn ensure_rustls_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseRevision {
    Jujutsu(String),
    Git(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcsKind {
    Jujutsu,
    Git,
}

#[derive(Debug, Clone)]
pub struct Vcs {
    root: PathBuf,
    kind: VcsKind,
}

impl Vcs {
    pub fn detect(root: impl Into<PathBuf>) -> Result<Self> {
        let start = root.into();
        let start = start
            .canonicalize()
            .with_context(|| format!("failed to canonicalize start path {}", start.display()))?;

        if let Some(root) = detect_jj_root(&start)? {
            return Ok(Self {
                root,
                kind: VcsKind::Jujutsu,
            });
        }

        if let Some(root) = detect_git_root(&start)? {
            return Ok(Self {
                root,
                kind: VcsKind::Git,
            });
        }

        bail!("unable to detect vcs at {}", start.display());
    }

    pub fn kind(&self) -> VcsKind {
        self.kind
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn current_changeset(&self) -> Result<ChangeSet> {
        match self.kind {
            VcsKind::Jujutsu => {
                let summary = run_command(&self.root, "jj", &["diff", "--summary"])?;
                let mut changeset = parse_jj_diff_summary(&summary)?;
                let patch = run_command_lossy(&self.root, "jj", &["diff", "--git"])?;
                attach_line_deltas(&mut changeset, &patch);
                Ok(changeset)
            }
            VcsKind::Git => {
                let summary = run_command(&self.root, "git", &["diff", "--name-status", "HEAD"])?;
                let mut changeset = parse_git_name_status(&summary)?;
                let patch = run_command_lossy(&self.root, "git", &["diff", "--patch", "HEAD"])?;
                attach_line_deltas(&mut changeset, &patch);
                Ok(changeset)
            }
        }
    }

    pub fn changeset_since(&self, base_ref: &str) -> Result<ChangeSet> {
        match self.kind {
            VcsKind::Jujutsu => {
                let summary = run_command(
                    &self.root,
                    "jj",
                    &["diff", "--summary", "--from", base_ref, "--to", "@"],
                )?;
                let mut changeset = parse_jj_diff_summary(&summary)?;
                let patch = run_command_lossy(&self.root, "jj", &["diff", "--git", "--from", base_ref, "--to", "@"])?;
                attach_line_deltas(&mut changeset, &patch);
                Ok(changeset)
            }
            VcsKind::Git => {
                let merge_base = resolve_git_merge_base(&self.root, base_ref)?;
                info!(base_ref, merge_base, "resolved merge-base for changeset");
                let summary = run_command(&self.root, "git", &["diff", "--name-status", &merge_base, "HEAD"])?;
                let mut changeset = parse_git_name_status(&summary)?;
                let patch = run_command_lossy(&self.root, "git", &["diff", "--patch", &merge_base, "HEAD"])?;
                attach_line_deltas(&mut changeset, &patch);
                Ok(changeset)
            }
        }
    }

    pub fn all_files_changeset(&self) -> Result<ChangeSet> {
        let output = match self.kind {
            VcsKind::Jujutsu => run_command(&self.root, "jj", &["file", "list"]),
            VcsKind::Git => run_command(&self.root, "git", &["ls-files"]),
        }?;

        Ok(parse_tracked_file_list(&output))
    }

    /// Return the set of repo-relative paths that have uncommitted modifications
    /// in the working tree (staged or unstaged changes, plus untracked files for
    /// Git; working-copy diff for Jujutsu). Used by `fix --allow_dirty=false` to
    /// exclude in-flight edits from the fixable set.
    pub fn dirty_paths(&self) -> Result<HashSet<PathBuf>> {
        match self.kind {
            VcsKind::Git => {
                let output = run_command(&self.root, "git", &["status", "--porcelain"])?;
                Ok(parse_git_status_porcelain_paths(&output))
            }
            VcsKind::Jujutsu => {
                let output = run_command(&self.root, "jj", &["diff", "--summary"])?;
                let changeset = parse_jj_diff_summary(&output)?;
                Ok(changeset
                    .changed_files
                    .iter()
                    .flat_map(|f| {
                        let mut paths = vec![f.path.clone()];
                        if let Some(old) = &f.old_path {
                            paths.push(old.clone());
                        }
                        paths
                    })
                    .collect())
            }
        }
    }

    pub fn base_revision(&self, all: bool, base_ref: Option<&str>) -> Result<Option<BaseRevision>> {
        if all {
            return Ok(None);
        }

        match self.kind {
            VcsKind::Jujutsu => Ok(Some(BaseRevision::Jujutsu(
                base_ref
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("@-")
                    .to_owned(),
            ))),
            VcsKind::Git => {
                let revision = match base_ref.filter(|value| !value.trim().is_empty()) {
                    Some(base_ref) => resolve_git_merge_base(&self.root, base_ref)?,
                    None => "HEAD".to_owned(),
                };
                Ok(Some(BaseRevision::Git(revision)))
            }
        }
    }

    pub fn current_commit_description(&self) -> Result<String> {
        match self.kind {
            VcsKind::Jujutsu => run_command(&self.root, "jj", &["log", "-r", "@", "--no-graph", "-T", "description"]),
            VcsKind::Git => run_command(&self.root, "git", &["log", "-1", "--pretty=%B", "HEAD"]),
        }
    }

    /// Return the concatenated commit descriptions for all commits in the range
    /// `base_sha..HEAD` (git) / `base_sha..@` (jj).
    ///
    /// Used for the host-only BYPASS surface (`ChangeSet::bypass_commit_descriptions`)
    /// so a directive in any content commit remains visible. Leakage checks scan
    /// the tip message via [`Self::current_commit_description`] instead — do not
    /// feed this joined range into `commit_description` (MQ historical false-fail).
    pub fn commit_descriptions_since(&self, base_sha: &str) -> Result<String> {
        match self.kind {
            VcsKind::Jujutsu => {
                let revset = format!("{base_sha}..@");
                run_command(
                    &self.root,
                    "jj",
                    &["log", "-r", &revset, "--no-graph", "-T", "description"],
                )
            }
            VcsKind::Git => {
                let range = format!("{base_sha}..HEAD");
                run_command(&self.root, "git", &["log", "--pretty=%B", &range])
            }
        }
    }

    pub fn remote_repo_slug(&self) -> Option<String> {
        let slug = match self.kind {
            VcsKind::Git => run_command(&self.root, "git", &["remote", "get-url", "origin"])
                .ok()
                .and_then(|output| parse_repo_slug_from_remote_url(output.trim())),
            VcsKind::Jujutsu => run_command(&self.root, "jj", &["git", "remote", "list"])
                .ok()
                .and_then(|output| resolve_jj_repo_slug_from_remote_list(&output, "origin")),
        };
        if slug.is_none() {
            info!(kind = ?self.kind, "could not resolve a github repo slug from any configured remote");
        }
        slug
    }

    /// Return the name of the current branch/bookmark, if determinable.
    /// Returns an error (and callers should treat it as None) when on a
    /// detached HEAD or when the VCS command fails.
    pub fn current_branch(&self) -> Result<String> {
        match self.kind {
            VcsKind::Git => {
                let output = run_command(&self.root, "git", &["branch", "--show-current"])?;
                let branch = output.trim().to_owned();
                if branch.is_empty() {
                    anyhow::bail!("detached HEAD — no current branch");
                }
                Ok(branch)
            }
            VcsKind::Jujutsu => {
                let output = run_command(
                    &self.root,
                    "jj",
                    &[
                        "log",
                        "-r",
                        "@",
                        "--no-graph",
                        "-T",
                        "bookmarks.map(|b| b.name()).join(\"\\n\")",
                    ],
                )?;
                output
                    .lines()
                    .map(|l| l.trim().to_owned())
                    .find(|l| !l.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("no bookmark at @"))
            }
        }
    }
}

#[derive(Deserialize)]
struct GithubPullRequestResponse {
    body: Option<String>,
}

#[derive(Deserialize)]
struct GithubPullRequestListItem {
    number: u64,
}

pub async fn github_pull_request_description(
    github: GithubApiContext<'_>,
    repository: &str,
    change_id: &str,
    github_token: Option<&str>,
) -> Result<GithubPrDescription> {
    let url = format!(
        "{}/repos/{repository}/pulls/{change_id}",
        github.base_url.trim_end_matches('/')
    );
    let response_bytes = match fetch_github_bytes(
        github,
        &url,
        github_token,
        "fetching PR description",
        "PR description lookup",
        "PR description lookup",
        repository,
    )
    .await?
    {
        FetchedGithubBytes::Body(bytes) => bytes,
        FetchedGithubBytes::LookupFailed(reason) => {
            return Ok(GithubPrDescription::LookupFailed { reason });
        }
    };
    let payload: GithubPullRequestResponse = match serde_json::from_slice(&response_bytes) {
        Ok(payload) => payload,
        Err(error) => {
            warn!(repository, error = %error, "checkleft: GitHub PR description lookup skipped — invalid JSON response");
            return Ok(GithubPrDescription::LookupFailed {
                reason: format!("GitHub API PR description lookup returned invalid JSON: {error}"),
            });
        }
    };
    // A successful response with an empty body is still a resolved PR
    // description. Callers need that distinction to avoid reporting that the
    // PR description was unreachable.
    Ok(GithubPrDescription::Found(payload.body.unwrap_or_default()))
}

/// Outcome of fetching a known pull request's description via the GitHub API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubPrDescription {
    Found(String),
    LookupFailed { reason: String },
}

/// Outcome of looking up an open PR for a branch via the GitHub API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchPrLookup {
    Found(String),
    NoOpenPr,
    LookupFailed { reason: String },
}

/// Look up the open PR number for a branch via the GitHub API.
///
/// Only a successful, parsed empty response is [`BranchPrLookup::NoOpenPr`].
/// Non-timeout API and decoding failures are reported separately so callers do
/// not mistake an unscanned PR description for a local no-PR invocation.
pub async fn github_pr_number_for_branch(
    github: GithubApiContext<'_>,
    repository: &str,
    branch: &str,
    github_token: Option<&str>,
) -> Result<BranchPrLookup> {
    let Some(owner) = repository.split('/').next() else {
        return Ok(BranchPrLookup::NoOpenPr);
    };
    let url = format!(
        "{}/repos/{repository}/pulls?head={owner}:{branch}&state=open&per_page=1",
        github.base_url.trim_end_matches('/')
    );
    let bytes = match fetch_github_bytes(
        github,
        &url,
        github_token,
        "looking up the open PR for a branch",
        "branch lookup",
        "branch PR lookup",
        repository,
    )
    .await?
    {
        FetchedGithubBytes::Body(bytes) => bytes,
        FetchedGithubBytes::LookupFailed(reason) => {
            return Ok(BranchPrLookup::LookupFailed { reason });
        }
    };
    let prs: Vec<GithubPullRequestListItem> = match serde_json::from_slice(&bytes) {
        Ok(prs) => prs,
        Err(error) => {
            warn!(repository, error = %error, "checkleft: GitHub branch PR lookup skipped — invalid JSON response");
            return Ok(BranchPrLookup::LookupFailed {
                reason: format!("GitHub API branch lookup returned invalid JSON: {error}"),
            });
        }
    };
    Ok(prs
        .into_iter()
        .next()
        .map(|pr| BranchPrLookup::Found(pr.number.to_string()))
        .unwrap_or(BranchPrLookup::NoOpenPr))
}

enum FetchedGithubBytes {
    Body(Vec<u8>),
    LookupFailed(String),
}

async fn fetch_github_bytes(
    github: GithubApiContext<'_>,
    url: &str,
    github_token: Option<&str>,
    operation: &'static str,
    reason_name: &'static str,
    skip_name: &'static str,
    repository: &str,
) -> Result<FetchedGithubBytes> {
    ensure_rustls_provider();
    let client = reqwest::Client::builder()
        .timeout(github.timeout)
        .build()
        .with_context(|| format!("failed to build GitHub API client for {skip_name}"))?;
    match github_get(&client, url, github_token, operation, github.timeout, github.retry).await {
        GithubOutcome::Success(bytes) => Ok(FetchedGithubBytes::Body(bytes)),
        GithubOutcome::Timeout { attempts } => Err(github_timeout(operation, attempts)),
        GithubOutcome::Transport { error } => {
            warn!(repository, error = %error, "checkleft: GitHub {skip_name} skipped — transport error");
            Ok(FetchedGithubBytes::LookupFailed(format!(
                "GitHub API {reason_name} transport error: {error}"
            )))
        }
        GithubOutcome::Body { error } => {
            warn!(repository, error = %error, "checkleft: GitHub {skip_name} skipped — response body error");
            Ok(FetchedGithubBytes::LookupFailed(format!(
                "GitHub API {reason_name} response body error: {error}"
            )))
        }
        GithubOutcome::Http { status, .. } => {
            warn!(repository, %status, "checkleft: GitHub {skip_name} skipped — non-success status");
            Ok(FetchedGithubBytes::LookupFailed(format!(
                "GitHub API {reason_name} returned HTTP {status}"
            )))
        }
    }
}

/// The binary and its subcommand words, without the revisions and options
/// that follow, as a name for the timing report.
fn command_label(binary: &str, args: &[&str]) -> String {
    let mut label = binary.to_owned();
    for word in args
        .iter()
        .take_while(|arg| !arg.is_empty() && arg.chars().all(|c| c.is_ascii_lowercase()))
        .take(3)
    {
        label.push(' ');
        label.push_str(word);
    }
    label
}

fn run_command(root: &Path, binary: &str, args: &[&str]) -> Result<String> {
    info!(
        root = %root.display(),
        binary,
        args = args.join(" "),
        "running command"
    );
    let _span = crate::timings::span(|| command_label(binary, args));
    let output = Command::new(binary)
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("failed to execute `{binary} {}`", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("command `{binary} {}` failed: {}", args.join(" "), stderr.trim());
    }

    String::from_utf8(output.stdout)
        .with_context(|| format!("command `{binary} {}` returned invalid utf-8", args.join(" ")))
}

/// Like `run_command` but decodes stdout lossily, replacing invalid UTF-8
/// sequences with U+FFFD. Use for diff/patch commands whose output may contain
/// binary file content — the hunk headers are always ASCII and still parse
/// correctly; binary hunks simply produce no parseable lines.
fn run_command_lossy(root: &Path, binary: &str, args: &[&str]) -> Result<String> {
    info!(
        root = %root.display(),
        binary,
        args = args.join(" "),
        "running command"
    );
    let _span = crate::timings::span(|| command_label(binary, args));
    let output = Command::new(binary)
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("failed to execute `{binary} {}`", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("command `{binary} {}` failed: {}", args.join(" "), stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn detect_jj_root(start: &Path) -> Result<Option<PathBuf>> {
    let output = match run_command(start, "jj", &["root"]) {
        Ok(output) => output,
        Err(_) => return Ok(None),
    };
    let root = parse_repo_root_output(&output, "jj root")?;
    Ok(Some(root))
}

fn detect_git_root(start: &Path) -> Result<Option<PathBuf>> {
    let output = match run_command(start, "git", &["rev-parse", "--show-toplevel"]) {
        Ok(output) => output,
        Err(_) => return Ok(None),
    };
    let root = parse_repo_root_output(&output, "git rev-parse --show-toplevel")?;
    Ok(Some(root))
}

fn parse_repo_root_output(output: &str, command_name: &str) -> Result<PathBuf> {
    let raw_root = output.trim();
    if raw_root.is_empty() {
        bail!("command `{command_name}` returned an empty repository root");
    }

    let root = PathBuf::from(raw_root);
    root.canonicalize()
        .with_context(|| format!("failed to canonicalize repository root {}", root.display()))
}

pub fn parse_jj_diff_summary(output: &str) -> Result<ChangeSet> {
    let mut changed_files = Vec::new();

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let mut parts = line.splitn(2, ' ');
        let status = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default().trim();

        match status {
            "A" => changed_files.push(ChangedFile {
                path: PathBuf::from(rest),
                kind: ChangeKind::Added,
                old_path: None,
            }),
            "M" => changed_files.push(ChangedFile {
                path: PathBuf::from(rest),
                kind: ChangeKind::Modified,
                old_path: None,
            }),
            "D" => changed_files.push(ChangedFile {
                path: PathBuf::from(rest),
                kind: ChangeKind::Deleted,
                old_path: None,
            }),
            "R" => {
                let (old_path, new_path) = parse_arrow_rename(rest)?;
                changed_files.push(ChangedFile {
                    path: new_path,
                    kind: ChangeKind::Renamed,
                    old_path: Some(old_path),
                });
            }
            // Copy: new path is new content (Added); old path still exists (not deleted).
            "C" => {
                let (old_path, new_path) = parse_arrow_rename(rest)?;
                changed_files.push(ChangedFile {
                    path: new_path,
                    kind: ChangeKind::Added,
                    old_path: Some(old_path),
                });
            }
            _ => bail!("unsupported jj diff summary line: {line}"),
        }
    }

    Ok(ChangeSet::new(changed_files))
}

pub fn parse_git_name_status(output: &str) -> Result<ChangeSet> {
    let mut changed_files = Vec::new();

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let fields: Vec<_> = line.split('\t').collect();
        let status = *fields
            .first()
            .ok_or_else(|| anyhow::anyhow!("missing status in git line: {line}"))?;

        if status.starts_with('R') {
            if fields.len() != 3 {
                bail!("invalid git rename line: {line}");
            }

            changed_files.push(ChangedFile {
                path: PathBuf::from(fields[2]),
                kind: ChangeKind::Renamed,
                old_path: Some(PathBuf::from(fields[1])),
            });
            continue;
        }

        if status.starts_with('C') {
            if fields.len() != 3 {
                bail!("invalid git copy line: {line}");
            }

            changed_files.push(ChangedFile {
                path: PathBuf::from(fields[2]),
                kind: ChangeKind::Added,
                old_path: Some(PathBuf::from(fields[1])),
            });
            continue;
        }

        if fields.len() < 2 {
            bail!("invalid git name-status line: {line}");
        }

        let kind = match status {
            "A" => ChangeKind::Added,
            "M" => ChangeKind::Modified,
            "D" => ChangeKind::Deleted,
            _ => bail!("unsupported git status: {status}"),
        };

        changed_files.push(ChangedFile {
            path: PathBuf::from(fields[1]),
            kind,
            old_path: None,
        });
    }

    Ok(ChangeSet::new(changed_files))
}

pub fn parse_tracked_file_list(output: &str) -> ChangeSet {
    let changed_files = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| ChangedFile {
            path: PathBuf::from(line),
            kind: ChangeKind::Modified,
            old_path: None,
        })
        .collect();

    // Whole-repo scan: every tracked path is listed as Modified with no
    // hunks. Change-size gates (change/file-count) no-op on this flag so
    // `checkleft run --all` integrity pipelines are not hard-failed by the
    // full tree length.
    ChangeSet::new(changed_files).with_whole_repo(true)
}

/// Parse `git status --porcelain` (v1) output into a set of repo-relative paths
/// that have working-tree modifications. Includes staged changes, unstaged
/// changes, and untracked files. For renames (`R  old -> new`), both the old
/// and new paths are included so that either can match a dirty check.
pub fn parse_git_status_porcelain_paths(output: &str) -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    for line in output.lines() {
        // Each line is "XY PATH" (3-char prefix: 2 status chars + space).
        if line.len() < 3 {
            continue;
        }
        let path_part = &line[3..];
        // Renames/copies appear as "old -> new".
        if let Some(arrow_pos) = path_part.find(" -> ") {
            paths.insert(PathBuf::from(path_part[..arrow_pos].trim_end()));
            paths.insert(PathBuf::from(&path_part[arrow_pos + 4..]));
        } else {
            paths.insert(PathBuf::from(path_part));
        }
    }
    paths
}

fn parse_arrow_rename(input: &str) -> Result<(PathBuf, PathBuf)> {
    // Handle brace-expansion form: prefix/{old => new}/suffix
    // This is what jj emits when a path component (directory or filename part) changes.
    if let Some(pair) = try_expand_brace_notation(input) {
        return Ok(pair);
    }

    // Simple form: old_path => new_path (no shared prefix/suffix)
    let parts: Vec<_> = input.splitn(2, "=>").collect();
    if parts.len() != 2 {
        bail!("invalid rename/copy format: {input}");
    }
    let old_path = parts[0].trim();
    let new_path = parts[1].trim();
    if old_path.is_empty() || new_path.is_empty() {
        bail!("invalid rename/copy format: {input}");
    }
    Ok((PathBuf::from(old_path), PathBuf::from(new_path)))
}

/// Expand jj's brace notation `prefix/{old => new}/suffix` into `(old_full, new_full)`.
/// Directly substitutes the old/new middle segment into the brace position, preserving
/// any surrounding separators verbatim, so it works for both directory components
/// (`{old-dir => new-dir}/file`) and filename fragments (`file_{old => new}.rs`).
fn try_expand_brace_notation(input: &str) -> Option<(PathBuf, PathBuf)> {
    let open = input.find('{')?;
    let close = input[open..].find('}').map(|i| open + i)?;
    let brace_content = &input[open + 1..close];
    let arrow_pos = brace_content.find("=>")?;
    let old_mid = brace_content[..arrow_pos].trim();
    let new_mid = brace_content[arrow_pos + 2..].trim();
    let prefix = &input[..open];
    let suffix = &input[close + 1..];
    let old_path = format!("{}{}{}", prefix, old_mid, suffix);
    let new_path = format!("{}{}{}", prefix, new_mid, suffix);
    if old_path.is_empty() || new_path.is_empty() {
        return None;
    }
    Some((PathBuf::from(old_path), PathBuf::from(new_path)))
}

fn attach_line_deltas(changeset: &mut ChangeSet, patch: &str) {
    let file_diffs = parse_file_diffs_from_git_patch(patch);
    for changed_file in &changeset.changed_files {
        if let Some(diff) = file_diffs.get(&changed_file.path) {
            changeset
                .file_line_deltas
                .insert(changed_file.path.clone(), diff.line_delta);
            changeset
                .file_diffs
                .insert(changed_file.path.clone(), diff.file_diff.clone());
        }
    }
}

fn resolve_git_merge_base(root: &Path, base_ref: &str) -> Result<String> {
    let output = run_command(root, "git", &["merge-base", base_ref, "HEAD"])?;
    let revision = output.trim();
    if revision.is_empty() {
        bail!("git merge-base returned an empty revision for `{base_ref}`");
    }

    Ok(revision.to_owned())
}

/// Parse `jj git remote list` output (lines of `<name> <url>`) and return the
/// URL for the named remote, if present.
fn parse_jj_remote_list_url(output: &str, remote_name: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut parts = line.splitn(2, ' ');
        let name = parts.next()?.trim();
        let url = parts.next()?.trim();
        (name == remote_name && !url.is_empty()).then(|| url.to_owned())
    })
}

/// Resolve a GitHub repo slug from `jj git remote list` output, preferring
/// `preferred_remote` (normally `"origin"`) but falling back to the first
/// remote (in list order) whose URL yields a slug.
///
/// Cube's shared-store pool can contain workspaces provisioned before the
/// github-remote fix, where `origin` points at a local mirror
/// (`/local/mirror`-style path) and the real GitHub upstream lives under a
/// separately-named remote (see
/// `tools/cube/src/app/reset.rs::detect_upstream_tracking_remote`, which
/// resolves the upstream by URL rather than by the name `origin`, for the
/// same reason). Those are exactly the workspaces this jj path exists to
/// support, so a strict origin-only lookup would keep failing silently in
/// them.
///
/// This duplicates `git_utils::repo_slug::parse_github_remote`, which
/// already solves this exact problem (and is itself the consolidation of
/// three prior copies of this logic). It is not reused here because
/// `tools/checkleft` is a published crate (see its `Cargo.toml` — docs.rs
/// metadata, a curated `include` list, no first-party path deps at all)
/// while `lib/rust/git_utils` is not published to crates.io; adding a path
/// dependency on it would break `cargo publish` for checkleft. If
/// `git_utils` becomes publishable (or checkleft stops being published),
/// this function and `parse_repo_slug_from_remote_url` below should be
/// deleted in favor of `git_utils::repo_slug::{parse_github_remote,
/// parse_github_slug}`.
fn resolve_jj_repo_slug_from_remote_list(output: &str, preferred_remote: &str) -> Option<String> {
    if let Some(slug) =
        parse_jj_remote_list_url(output, preferred_remote).and_then(|url| parse_repo_slug_from_remote_url(&url))
    {
        return Some(slug);
    }

    output.lines().find_map(|line| {
        let mut parts = line.splitn(2, ' ');
        let _name = parts.next()?;
        let url = parts.next()?.trim();
        parse_repo_slug_from_remote_url(url)
    })
}

/// Parse a GitHub remote URL into an `owner/repo` slug.
///
/// Splits on the literal `github.com` host (rather than matching a fixed set
/// of user/scheme prefixes) so that SSO/auth-identity-prefixed remotes such
/// as `org-127256988@github.com:owner/repo.git` and
/// `ssh://org-127256988@github.com/owner/repo.git` — which cube workspaces
/// carry (see `tools/cube/src/app/repo.rs`) — resolve just as well as plain
/// `git@github.com:` / `https://github.com/` remotes.
fn parse_repo_slug_from_remote_url(remote_url: &str) -> Option<String> {
    let remote_url = remote_url.trim().trim_end_matches('/');
    let remote_url = remote_url.strip_suffix(".git").unwrap_or(remote_url);
    let (_, after_host) = remote_url.split_once("github.com")?;
    let repo_path = after_host.trim_start_matches([':', '/']);

    let parts: Vec<_> = repo_path.split('/').collect();
    if parts.len() != 2 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }

    Some(format!("{}/{}", parts[0], parts[1]))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use crate::input::ChangeKind;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        BranchPrLookup, GithubApiContext, GithubApiTimeout, GithubPrDescription, github_pr_number_for_branch,
        github_pull_request_description, parse_git_name_status, parse_git_status_porcelain_paths,
        parse_jj_diff_summary, parse_jj_remote_list_url, parse_repo_root_output, parse_repo_slug_from_remote_url,
        parse_tracked_file_list, resolve_jj_repo_slug_from_remote_list, try_expand_brace_notation,
    };
    use crate::github_http::GITHUB_RETRY_MAX_ATTEMPTS;
    use crate::github_http::retry_timing::report_unexpected;

    #[tokio::test]
    async fn pr_description_timeout_is_an_error() {
        let server = MockServer::start().await;
        // Every attempt must reach the server before the client cancels it, or
        // the request count comes up short on a loaded host. The mock delay has
        // to exceed the timeout so that every attempt is cancelled.
        let request_timeout = Duration::from_millis(250);
        let mock_delay = Duration::from_secs(1);
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .respond_with(ResponseTemplate::new(200).set_delay(mock_delay))
            .expect(u64::from(GITHUB_RETRY_MAX_ATTEMPTS))
            .mount(&server)
            .await;

        let started = Instant::now();
        let result = github_pull_request_description(
            GithubApiContext::testing(&server.uri(), request_timeout),
            "o/r",
            "42",
            None,
        )
        .await;
        let elapsed = started.elapsed();

        let timed_out_every_attempt = result.as_ref().is_err_and(|error| {
            error.downcast_ref::<GithubApiTimeout>().is_some()
                && error
                    .to_string()
                    .contains(&format!("after {GITHUB_RETRY_MAX_ATTEMPTS} attempts"))
        });
        report_unexpected(
            &server,
            "pr_description_timeout_is_an_error",
            request_timeout,
            mock_delay,
            elapsed,
            GITHUB_RETRY_MAX_ATTEMPTS,
            timed_out_every_attempt,
        )
        .await;

        let error = result.expect_err("a delayed GitHub response must not degrade to no description");

        assert!(error.downcast_ref::<GithubApiTimeout>().is_some());
        let message = error.to_string();
        assert!(message.contains("timed out"), "unexpected error: {error:#}");
        assert!(
            message.contains(&format!("after {GITHUB_RETRY_MAX_ATTEMPTS} attempts")),
            "timeout must name the attempt count: {message}"
        );
    }

    #[tokio::test]
    async fn pr_description_non_success_degrades_to_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls/42"))
            .respond_with(ResponseTemplate::new(500))
            .expect(u64::from(GITHUB_RETRY_MAX_ATTEMPTS))
            .mount(&server)
            .await;

        let description = github_pull_request_description(
            GithubApiContext::testing(&server.uri(), Duration::from_secs(1)),
            "o/r",
            "42",
            None,
        )
        .await
        .expect("non-timeout GitHub failures return a typed result");

        assert!(matches!(description, GithubPrDescription::LookupFailed { ref reason } if reason.contains("HTTP 500")));
    }

    #[tokio::test]
    async fn branch_lookup_timeout_then_success() {
        let server = MockServer::start().await;
        // Per-attempt timeout has to clear an immediate localhost mock under CI
        // load; the first mock's delay has to exceed that timeout so only the
        // first attempt is cancelled.
        let request_timeout = Duration::from_millis(250);
        let first_attempt_delay = Duration::from_secs(1);
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls"))
            .respond_with(ResponseTemplate::new(200).set_delay(first_attempt_delay))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"[{"number":9}]"#))
            .expect(1)
            .mount(&server)
            .await;

        let started = Instant::now();
        let result = github_pr_number_for_branch(
            GithubApiContext::testing(&server.uri(), request_timeout),
            "o/r",
            "feature",
            Some("token"),
        )
        .await;
        let elapsed = started.elapsed();

        // Printed before anything can panic, including the mocks' `expect`
        // verification when `server` drops.
        let requests = server.received_requests().await.map_or(0, |requests| requests.len());
        let found = matches!(&result, Ok(BranchPrLookup::Found(number)) if number == "9");
        if !found || requests != 2 {
            eprintln!(
                "CHECKLEFT_RETRY_TIMING timeout={request_timeout:?} mock_delay={first_attempt_delay:?} \
                 requests={requests} elapsed={elapsed:?}"
            );
        }

        let lookup = result.expect("timeout then success must not fail the lookup");
        assert_eq!(lookup, BranchPrLookup::Found("9".to_owned()));
    }

    #[tokio::test]
    async fn branch_lookup_does_not_retry_404() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let lookup = github_pr_number_for_branch(
            GithubApiContext::testing(&server.uri(), Duration::from_secs(1)),
            "o/r",
            "feature",
            Some("token"),
        )
        .await
        .expect("404 is a lookup failure, not a timeout");

        assert!(matches!(lookup, BranchPrLookup::LookupFailed { ref reason } if reason.contains("HTTP 404")));
    }

    #[test]
    fn parses_jj_diff_summary() {
        let parsed = parse_jj_diff_summary(
            r#"
A checks/src/lib.rs
M checks/src/input.rs
D old/file.txt
R docs/old.md => docs/new.md
"#,
        )
        .expect("parse jj diff summary");

        assert_eq!(parsed.changed_files.len(), 4);
        assert_eq!(parsed.changed_files[0].kind, ChangeKind::Added);
        assert_eq!(parsed.changed_files[1].kind, ChangeKind::Modified);
        assert_eq!(parsed.changed_files[2].kind, ChangeKind::Deleted);
        assert_eq!(parsed.changed_files[3].kind, ChangeKind::Renamed);
        assert_eq!(parsed.changed_files[3].old_path, Some(PathBuf::from("docs/old.md")));
        assert_eq!(parsed.changed_files[3].path, PathBuf::from("docs/new.md"));
    }

    #[test]
    fn parses_jj_diff_summary_copy_with_brace_expansion() {
        // Mirrors the real-world case from T1719: a crate copied from giant-structs/
        // to giant-structs-create/ produces brace-expansion copy lines.
        let parsed = parse_jj_diff_summary(
            "C tools/checkleft/checks/rust/{giant-structs => giant-structs-create}/BUILD.bazel\n",
        )
        .expect("parse jj diff summary with C line");

        assert_eq!(parsed.changed_files.len(), 1);
        let f = &parsed.changed_files[0];
        assert_eq!(f.kind, ChangeKind::Added, "copy destination should be Added");
        assert_eq!(
            f.path,
            PathBuf::from("tools/checkleft/checks/rust/giant-structs-create/BUILD.bazel"),
            "copy destination path"
        );
        assert_eq!(
            f.old_path,
            Some(PathBuf::from("tools/checkleft/checks/rust/giant-structs/BUILD.bazel")),
            "copy source path"
        );
    }

    #[test]
    fn parses_jj_diff_summary_copy_simple_form() {
        // Copy where old and new share no prefix — jj emits C old => new.
        let parsed =
            parse_jj_diff_summary("C old/file.rs => new/file.rs\n").expect("parse jj diff summary with simple C line");

        assert_eq!(parsed.changed_files.len(), 1);
        let f = &parsed.changed_files[0];
        assert_eq!(f.kind, ChangeKind::Added);
        assert_eq!(f.path, PathBuf::from("new/file.rs"));
        assert_eq!(f.old_path, Some(PathBuf::from("old/file.rs")));
    }

    #[test]
    fn parses_jj_diff_summary_copy_does_not_delete_source() {
        // A copy must NOT produce a Deleted entry for the source path.
        let parsed = parse_jj_diff_summary("A src/kept.rs\nC src/{old => new}/lib.rs\n")
            .expect("parse jj diff summary copy without deleted source");

        let deleted: Vec<_> = parsed
            .changed_files
            .iter()
            .filter(|f| f.kind == ChangeKind::Deleted)
            .collect();
        assert!(
            deleted.is_empty(),
            "copy must not mark the source as deleted: {deleted:?}"
        );
        assert_eq!(parsed.changed_files.len(), 2);
    }

    #[test]
    fn parses_jj_diff_summary_rename_with_brace_expansion() {
        let parsed = parse_jj_diff_summary("R tools/checks/{old-check => new-check}/BUILD.bazel\n")
            .expect("parse jj diff summary rename with brace expansion");

        assert_eq!(parsed.changed_files.len(), 1);
        let f = &parsed.changed_files[0];
        assert_eq!(f.kind, ChangeKind::Renamed);
        assert_eq!(f.path, PathBuf::from("tools/checks/new-check/BUILD.bazel"));
        assert_eq!(f.old_path, Some(PathBuf::from("tools/checks/old-check/BUILD.bazel")));
    }

    #[test]
    fn parses_jj_diff_summary_rejects_unknown_status() {
        // Unknown status codes must produce an error, not silently drop the file.
        let result = parse_jj_diff_summary("X some/file.rs\n");
        assert!(result.is_err(), "unknown status should be an error");
    }

    #[test]
    fn brace_expansion_handles_filename_fragment() {
        // Brace notation can appear in the middle of a filename (not just a directory).
        let (old, new) =
            try_expand_brace_notation("src/file_{old => new}.rs").expect("brace expansion in filename fragment");
        assert_eq!(old, PathBuf::from("src/file_old.rs"));
        assert_eq!(new, PathBuf::from("src/file_new.rs"));
    }

    #[test]
    fn brace_expansion_handles_no_shared_prefix() {
        // Brace at the very start with no prefix.
        let (old, new) =
            try_expand_brace_notation("{old-dir => new-dir}/file.rs").expect("brace expansion at path start");
        assert_eq!(old, PathBuf::from("old-dir/file.rs"));
        assert_eq!(new, PathBuf::from("new-dir/file.rs"));
    }

    #[test]
    fn parses_git_name_status() {
        let parsed = parse_git_name_status(
            "A\tchecks/src/lib.rs\nM\tchecks/src/input.rs\nD\told/file.txt\nR100\tdocs/old.md\tdocs/new.md\n",
        )
        .expect("parse git name-status");

        assert_eq!(parsed.changed_files.len(), 4);
        assert_eq!(parsed.changed_files[0].kind, ChangeKind::Added);
        assert_eq!(parsed.changed_files[1].kind, ChangeKind::Modified);
        assert_eq!(parsed.changed_files[2].kind, ChangeKind::Deleted);
        assert_eq!(parsed.changed_files[3].kind, ChangeKind::Renamed);
        assert_eq!(parsed.changed_files[3].old_path, Some(PathBuf::from("docs/old.md")));
        assert_eq!(parsed.changed_files[3].path, PathBuf::from("docs/new.md"));
    }

    #[test]
    fn parses_git_name_status_copy() {
        let parsed = parse_git_name_status("C100\tsrc/old.rs\tsrc/new.rs\n").expect("parse git name-status copy");

        assert_eq!(parsed.changed_files.len(), 1);
        let f = &parsed.changed_files[0];
        assert_eq!(f.kind, ChangeKind::Added, "copy destination should be Added");
        assert_eq!(f.path, PathBuf::from("src/new.rs"));
        assert_eq!(f.old_path, Some(PathBuf::from("src/old.rs")));
    }

    #[test]
    fn parses_all_files_list() {
        let parsed = parse_tracked_file_list("checks/src/lib.rs\ndocs/index.md\n");
        assert_eq!(parsed.changed_files.len(), 2);
        assert_eq!(parsed.changed_files[0].path, PathBuf::from("checks/src/lib.rs"));
        assert_eq!(parsed.changed_files[0].kind, ChangeKind::Modified);
        assert!(
            parsed.whole_repo,
            "all-files list from --all must mark whole_repo so change-size gates no-op"
        );
    }

    #[test]
    fn parse_repo_root_output_rejects_empty_output() {
        let parsed = parse_repo_root_output(" \n ", "jj root");
        assert!(parsed.is_err());
    }

    #[test]
    fn parses_repo_slug_from_supported_remote_url_formats() {
        assert_eq!(
            parse_repo_slug_from_remote_url("git@github.com:example/flunge.git"),
            Some("example/flunge".to_owned())
        );
        assert_eq!(
            parse_repo_slug_from_remote_url("https://github.com/example/flunge"),
            Some("example/flunge".to_owned())
        );
        assert_eq!(
            parse_repo_slug_from_remote_url("ssh://git@github.com/example/flunge.git"),
            Some("example/flunge".to_owned())
        );
    }

    #[test]
    fn parses_repo_slug_from_sso_auth_prefixed_remote_urls() {
        assert_eq!(
            parse_repo_slug_from_remote_url("org-127256988@github.com:example/flunge.git"),
            Some("example/flunge".to_owned())
        );
        assert_eq!(
            parse_repo_slug_from_remote_url("ssh://org-127256988@github.com/example/flunge.git"),
            Some("example/flunge".to_owned())
        );
    }

    #[test]
    fn parses_jj_remote_list_url_for_named_remote() {
        assert_eq!(
            parse_jj_remote_list_url("origin git@github.com:example/flunge.git\n", "origin"),
            Some("git@github.com:example/flunge.git".to_owned())
        );
        assert_eq!(
            parse_jj_remote_list_url(
                "origin git@github.com:example/flunge.git\nupstream https://github.com/other/flunge.git\n",
                "upstream"
            ),
            Some("https://github.com/other/flunge.git".to_owned())
        );
        assert_eq!(parse_jj_remote_list_url("", "origin"), None);
        assert_eq!(
            parse_jj_remote_list_url("origin git@github.com:example/flunge.git\n", "upstream"),
            None
        );
    }

    #[test]
    fn resolve_jj_repo_slug_from_remote_list_prefers_origin() {
        assert_eq!(
            resolve_jj_repo_slug_from_remote_list(
                "origin git@github.com:example/flunge.git\nupstream https://github.com/other/flunge.git\n",
                "origin",
            ),
            Some("example/flunge".to_owned())
        );
    }

    /// Reproduces the cube pool shape from `detect_upstream_tracking_remote`:
    /// `origin` is a local mirror path and the real GitHub upstream lives
    /// under a separately-named remote. Must not silently resolve to `None`.
    #[test]
    fn resolve_jj_repo_slug_from_remote_list_falls_back_when_origin_is_not_github() {
        assert_eq!(
            resolve_jj_repo_slug_from_remote_list(
                "origin /local/mirror/mono\ngithub git@github.com:example/flunge.git\n",
                "origin",
            ),
            Some("example/flunge".to_owned())
        );
    }

    #[test]
    fn resolve_jj_repo_slug_from_remote_list_falls_back_when_origin_is_absent() {
        assert_eq!(
            resolve_jj_repo_slug_from_remote_list("upstream git@github.com:example/flunge.git\n", "origin"),
            Some("example/flunge".to_owned())
        );
    }

    #[test]
    fn resolve_jj_repo_slug_from_remote_list_returns_none_when_no_remote_yields_a_slug() {
        assert_eq!(
            resolve_jj_repo_slug_from_remote_list(
                "origin /local/mirror/mono\nupstream https://gitlab.com/example/flunge.git\n",
                "origin",
            ),
            None
        );
        assert_eq!(resolve_jj_repo_slug_from_remote_list("", "origin"), None);
    }

    /// Whether `jj` is on PATH. The jj-specific tests below are skipped (not
    /// failed) when it isn't, so the suite stays green in sandboxes that don't
    /// provision the jj binary — same convention as
    /// `tests/change_detection_e2e.rs`'s `jj_available()`.
    fn jj_available() -> bool {
        std::process::Command::new("jj")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn run_jj(root: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("jj")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run jj");
        assert!(
            output.status.success(),
            "jj {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Plain git checkout: `remote_repo_slug()` must keep working via `git remote get-url`.
    #[test]
    fn remote_repo_slug_plain_git_checkout() {
        use std::process::Command;
        use tempfile::tempdir;

        fn run_git(root: &std::path::Path, args: &[&str]) {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let temp = tempdir().expect("create temp dir");
        crate::test_git::init_repo_with_branch(temp.path(), "main");
        run_git(
            temp.path(),
            &["remote", "add", "origin", "git@github.com:example/flunge.git"],
        );

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        assert_eq!(vcs.kind(), super::VcsKind::Git);
        assert_eq!(vcs.remote_repo_slug(), Some("example/flunge".to_owned()));
    }

    /// A colocated jj repo (has a real `.git` at the root): `remote_repo_slug()`
    /// must resolve via the jj path, same as a non-colocated workspace.
    #[test]
    fn remote_repo_slug_colocated_jj_repo() {
        use tempfile::tempdir;

        if !jj_available() {
            eprintln!("skipping remote_repo_slug_colocated_jj_repo: `jj` is not on PATH");
            return;
        }

        let temp = tempdir().expect("create temp dir");
        run_jj(temp.path(), &["git", "init", "--colocate"]);
        run_jj(
            temp.path(),
            &["git", "remote", "add", "origin", "git@github.com:example/flunge.git"],
        );

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        assert_eq!(vcs.kind(), super::VcsKind::Jujutsu);
        assert_eq!(vcs.remote_repo_slug(), Some("example/flunge".to_owned()));
    }

    /// A non-colocated jj repo (no `.git` at the root — this is the shape of a
    /// cube secondary workspace): this is the case that was silently broken,
    /// since `git remote get-url origin` has no `.git` to operate on here.
    #[test]
    fn remote_repo_slug_non_colocated_jj_workspace() {
        use tempfile::tempdir;

        if !jj_available() {
            eprintln!("skipping remote_repo_slug_non_colocated_jj_workspace: `jj` is not on PATH");
            return;
        }

        let temp = tempdir().expect("create temp dir");
        run_jj(temp.path(), &["git", "init"]);
        run_jj(
            temp.path(),
            &["git", "remote", "add", "origin", "git@github.com:example/flunge.git"],
        );
        assert!(
            !temp.path().join(".git").exists(),
            "test setup must produce a non-colocated jj repo (no .git at root)"
        );

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        assert_eq!(vcs.kind(), super::VcsKind::Jujutsu);
        assert_eq!(vcs.remote_repo_slug(), Some("example/flunge".to_owned()));
    }

    /// Reproduces a pre-github-remote-fix cube pool workspace end-to-end
    /// through the real jj CLI: `origin` is a local mirror path and the
    /// GitHub upstream is a separately-named remote. `remote_repo_slug()`
    /// must still resolve it instead of returning `None`.
    #[test]
    fn remote_repo_slug_falls_back_to_non_origin_github_remote() {
        use tempfile::tempdir;

        if !jj_available() {
            eprintln!("skipping remote_repo_slug_falls_back_to_non_origin_github_remote: `jj` is not on PATH");
            return;
        }

        let mirror = tempdir().expect("create local mirror dir");
        let temp = tempdir().expect("create temp dir");
        run_jj(temp.path(), &["git", "init"]);
        run_jj(
            temp.path(),
            &["git", "remote", "add", "origin", &mirror.path().display().to_string()],
        );
        run_jj(
            temp.path(),
            &["git", "remote", "add", "github", "git@github.com:example/flunge.git"],
        );

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        assert_eq!(vcs.kind(), super::VcsKind::Jujutsu);
        assert_eq!(vcs.remote_repo_slug(), Some("example/flunge".to_owned()));
    }

    /// Verifies that `changeset_since` scopes to the PR's own changes only, not
    /// drift that landed on the base branch after the PR was forked.
    ///
    /// Scenario: main gains a "drift" commit after the PR branch forked.
    /// `changeset_since("main")` must return only the PR file, not the drift file.
    #[test]
    fn git_changeset_since_excludes_base_branch_drift() {
        use std::fs;
        use std::process::Command;
        use tempfile::tempdir;

        fn run_git(root: &std::path::Path, args: &[&str]) {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let temp = tempdir().expect("create temp dir");
        // Pin HEAD so the test does not depend on the machine default branch
        // name (CI leaves it unset, which defaults to `master`, breaking the
        // `git merge-base main HEAD` below).
        crate::test_git::init_repo_with_branch(temp.path(), "main");
        run_git(temp.path(), &["config", "user.email", "test@checkleft.example"]);
        run_git(temp.path(), &["config", "user.name", "Checkleft Test"]);

        // Base commit on main
        fs::write(temp.path().join("base.txt"), "base\n").expect("write base");
        run_git(temp.path(), &["add", "base.txt"]);
        run_git(temp.path(), &["commit", "-m", "initial"]);

        // Create PR branch from here and add pr_file.txt
        run_git(temp.path(), &["checkout", "-b", "pr-branch"]);
        fs::write(temp.path().join("pr_file.txt"), "pr change\n").expect("write pr file");
        run_git(temp.path(), &["add", "pr_file.txt"]);
        run_git(temp.path(), &["commit", "-m", "pr change"]);

        // Back to main: simulate another PR landing (drift)
        run_git(temp.path(), &["checkout", "-"]);
        fs::write(temp.path().join("drift.txt"), "main drift\n").expect("write drift");
        run_git(temp.path(), &["add", "drift.txt"]);
        run_git(temp.path(), &["commit", "-m", "main drift"]);

        // Return to PR branch (HEAD is now the PR tip, main has moved past fork)
        run_git(temp.path(), &["checkout", "pr-branch"]);

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        let changeset = vcs.changeset_since("main").expect("changeset since main");

        let changed_paths: Vec<_> = changeset.changed_files.iter().map(|f| f.path.as_path()).collect();

        assert_eq!(
            changed_paths,
            vec![std::path::Path::new("pr_file.txt")],
            "expected only pr_file.txt; drift.txt must be excluded. Got: {changed_paths:?}"
        );
    }

    /// A changeset whose diff contains binary (non-UTF-8) content must not
    /// error. The binary hunk is simply skipped; text files in the same
    /// changeset are still included in the result.
    #[test]
    fn git_changeset_since_handles_binary_file() {
        use std::fs;
        use std::process::Command;
        use tempfile::tempdir;

        fn run_git(root: &std::path::Path, args: &[&str]) {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let temp = tempdir().expect("create temp dir");
        crate::test_git::init_repo_with_branch(temp.path(), "main");
        run_git(temp.path(), &["config", "user.email", "test@checkleft.example"]);
        run_git(temp.path(), &["config", "user.name", "Checkleft Test"]);

        // Base commit on main
        fs::write(temp.path().join("base.txt"), "base\n").expect("write base");
        run_git(temp.path(), &["add", "base.txt"]);
        run_git(temp.path(), &["commit", "-m", "initial"]);

        // Create a PR branch and add a binary file (non-UTF-8 bytes) plus a text file.
        run_git(temp.path(), &["checkout", "-b", "pr-branch"]);
        let binary_content: Vec<u8> = vec![0xFF, 0xFE, 0x00, 0x01, 0x80, 0xFF];
        fs::write(temp.path().join("data.bin"), &binary_content).expect("write binary file");
        fs::write(temp.path().join("text.rs"), "fn main() {}\n").expect("write text file");
        run_git(temp.path(), &["add", "data.bin", "text.rs"]);
        run_git(temp.path(), &["commit", "-m", "add binary and text"]);

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        // Must not error even though the diff contains non-UTF-8 bytes.
        let changeset = vcs
            .changeset_since("main")
            .expect("changeset with binary file must not error");

        let paths: Vec<_> = changeset.changed_files.iter().map(|f| f.path.as_path()).collect();
        assert!(
            paths.contains(&std::path::Path::new("data.bin")),
            "binary file should be in changeset; got: {paths:?}"
        );
        assert!(
            paths.contains(&std::path::Path::new("text.rs")),
            "text file should be in changeset; got: {paths:?}"
        );
    }

    /// Regression test for the jj/push-with-empty-tip-commit scenario:
    /// BYPASS_FILE_SIZE is placed in a parent (content) commit while the tip commit
    /// has an empty description.  `commit_descriptions_since` must still surface it.
    #[test]
    fn commit_descriptions_since_finds_bypass_in_parent_commit_with_empty_tip() {
        use std::fs;
        use std::process::Command;
        use tempfile::tempdir;

        fn run_git(root: &std::path::Path, args: &[&str]) {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn git_output(root: &std::path::Path, args: &[&str]) -> String {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(output.status.success());
            String::from_utf8(output.stdout).expect("utf-8").trim().to_owned()
        }

        let temp = tempdir().expect("create temp dir");
        crate::test_git::init_repo_with_branch(temp.path(), "main");
        run_git(temp.path(), &["config", "user.email", "test@checkleft.example"]);
        run_git(temp.path(), &["config", "user.name", "Checkleft Test"]);

        // Base commit on main.
        fs::write(temp.path().join("base.txt"), "base\n").expect("write base");
        run_git(temp.path(), &["add", "base.txt"]);
        run_git(temp.path(), &["commit", "-m", "initial"]);
        let base_sha = git_output(temp.path(), &["rev-parse", "HEAD"]);

        run_git(temp.path(), &["checkout", "-b", "pr-branch"]);

        // Content commit: has the BYPASS directive in its message.
        fs::write(temp.path().join("large.txt"), "x".repeat(5000)).expect("write large");
        run_git(temp.path(), &["add", "large.txt"]);
        run_git(
            temp.path(),
            &[
                "commit",
                "-m",
                "feat: add large file\n\nBYPASS_FILE_SIZE=File is intentionally large; one-off exception approved by infra.",
            ],
        );

        // Empty-content tip commit with no BYPASS directive — simulates jj's
        // pre-positioned working-copy commit (@) which sits on top of the real
        // content commits but carries no description of its own.
        run_git(
            temp.path(),
            &["commit", "--allow-empty", "-m", "wip: pre-push working-copy commit"],
        );

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        let descriptions = vcs
            .commit_descriptions_since(&base_sha)
            .expect("commit_descriptions_since must not error");

        assert!(
            descriptions.contains("BYPASS_FILE_SIZE="),
            "BYPASS_FILE_SIZE directive must be found in the range even when tip commit is empty; got: {descriptions:?}"
        );
    }

    #[test]
    fn git_status_porcelain_parses_modified_and_untracked() {
        let output = " M src/lib.rs\nM  src/main.rs\n?? new_file.rs\n";
        let paths = parse_git_status_porcelain_paths(output);
        assert!(paths.contains(&PathBuf::from("src/lib.rs")));
        assert!(paths.contains(&PathBuf::from("src/main.rs")));
        assert!(paths.contains(&PathBuf::from("new_file.rs")));
        assert_eq!(paths.len(), 3);
    }

    #[test]
    fn git_status_porcelain_parses_rename() {
        let output = "R  old/name.rs -> new/name.rs\n";
        let paths = parse_git_status_porcelain_paths(output);
        assert!(paths.contains(&PathBuf::from("old/name.rs")));
        assert!(paths.contains(&PathBuf::from("new/name.rs")));
        assert_eq!(paths.len(), 2);
    }

    #[test]
    fn git_status_porcelain_skips_short_lines() {
        let output = "\nXY\n M src/lib.rs\n";
        let paths = parse_git_status_porcelain_paths(output);
        assert_eq!(paths.len(), 1);
        assert!(paths.contains(&PathBuf::from("src/lib.rs")));
    }

    #[test]
    fn git_status_porcelain_empty_output_yields_empty_set() {
        let paths = parse_git_status_porcelain_paths("");
        assert!(paths.is_empty());
    }

    /// Verify that `dirty_paths()` returns the working-tree modified files for
    /// a real git repo with staged and unstaged changes.
    #[test]
    fn git_dirty_paths_detects_modified_files() {
        use std::fs;
        use std::process::Command;
        use tempfile::tempdir;

        fn run_git(root: &std::path::Path, args: &[&str]) {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let temp = tempdir().expect("create temp dir");
        crate::test_git::init_repo_with_branch(temp.path(), "main");
        run_git(temp.path(), &["config", "user.email", "test@checkleft.example"]);
        run_git(temp.path(), &["config", "user.name", "Checkleft Test"]);

        // Initial commit.
        fs::write(temp.path().join("committed.txt"), "original\n").expect("write");
        run_git(temp.path(), &["add", "committed.txt"]);
        run_git(temp.path(), &["commit", "-m", "initial"]);

        // Unstaged modification to an existing file.
        fs::write(temp.path().join("committed.txt"), "modified\n").expect("write");

        // New untracked file.
        fs::write(temp.path().join("new.txt"), "untracked\n").expect("write");

        let vcs = super::Vcs::detect(temp.path()).expect("detect vcs");
        let dirty = vcs.dirty_paths().expect("dirty_paths");

        assert!(
            dirty.contains(&PathBuf::from("committed.txt")),
            "unstaged modified file must appear in dirty_paths; got: {dirty:?}"
        );
        assert!(
            dirty.contains(&PathBuf::from("new.txt")),
            "untracked file must appear in dirty_paths; got: {dirty:?}"
        );
    }
}
