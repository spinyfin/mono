//! Generic `gh` CLI runner abstraction used by any crate that shells out
//! to the GitHub CLI (`gh`).
//!
//! [`GhRunner`] is a trait so callers can inject a fake implementation in
//! tests without spawning real processes. [`CommandGhRunner`] is the
//! production implementation.
//!
//! This module also exports the lower-level [`gh_output`] and [`run_gh`]
//! primitives used by call sites that need raw subprocess output or a
//! simple `Result<String>` with conventional error messages.
//!
//! ## Telemetry
//!
//! Every path in this module that spawns `gh` is instrumented through
//! [`boss_gh_telemetry`], which records the calling subsystem, the API
//! bucket (GraphQL vs REST — they are metered separately), the verb and
//! endpoint, and the `rateLimit` block GitHub folds into a GraphQL
//! response. There are four such paths ([`gh_output`],
//! [`gh_output_blocking`], [`execute_gh`], and the streaming POST in
//! [`CommandGhRunner::rest_post`]) and all four must stay instrumented:
//! an instrumentation that sees only some of them under-reports, which
//! is worse than none because it reads as a complete picture.

use std::process::Output;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use boss_gh_telemetry::{GhCallTimer, GhOutcome};
use serde_json::Value;
use tokio::process::Command;

#[cfg(test)]
#[path = "gh_runner_automatic_merge_tests.rs"]
mod automatic_merge_tests;

// ── Error / response types ────────────────────────────────────────────────────

/// Error from a `gh` invocation, carrying an optional HTTP status code for
/// classification by the caller.
#[derive(Debug)]
pub struct GhRunnerError {
    pub http_status: Option<u16>,
    pub message: String,
    paused: bool,
}

impl GhRunnerError {
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            http_status: None,
            message: message.into(),
            paused: false,
        }
    }

    pub fn with_status(status: u16, message: impl Into<String>) -> Self {
        Self {
            http_status: Some(status),
            message: message.into(),
            paused: false,
        }
    }

    pub fn paused() -> Self {
        Self {
            http_status: None,
            message: crate::GITHUB_PAUSED_MESSAGE.to_owned(),
            paused: true,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }
}

impl std::fmt::Display for GhRunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GhRunnerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if self.paused {
            Some(&crate::GitHubPausedError)
        } else {
            None
        }
    }
}

/// Response from a successful `gh` REST call.
#[derive(Debug)]
pub struct GhResponse {
    pub body: Value,
}

// ── GhRunner trait ────────────────────────────────────────────────────────────

/// Abstraction over `gh` shellouts for testability.
#[async_trait]
pub trait GhRunner: Send + Sync {
    /// Run `gh api graphql -f query=<query> -F k=v ...` and return parsed JSON.
    /// When `token` is `Some`, sets `GH_TOKEN` on the process.
    async fn graphql(
        &self,
        query: &str,
        vars: &[(&str, &str)],
        token: Option<&str>,
    ) -> std::result::Result<Value, GhRunnerError>;

    /// Run `gh api <path>` (GET) and return parsed JSON body.
    /// When `token` is `Some`, sets `GH_TOKEN` on the process.
    async fn rest_get(&self, path: &str, token: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError>;

    /// Run `gh api -X PATCH <path> -f k=v ...` and return parsed JSON body.
    /// When `token` is `Some`, sets `GH_TOKEN` on the process.
    async fn rest_patch(
        &self,
        path: &str,
        fields: &[(&str, &str)],
        token: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError>;

    /// Run `gh api -X POST <path> --input -` with a JSON body and return parsed JSON body.
    /// When `token` is `Some`, sets `GH_TOKEN` on the process.
    async fn rest_post(
        &self,
        path: &str,
        body: &serde_json::Value,
        token: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError>;
}

// ── Low-level spawn primitives ────────────────────────────────────────────────

/// Spawn a `gh` subprocess with the standard stdio / kill-on-drop envelope
/// (stdin null, stdout+stderr piped, `kill_on_drop(true)`) and return its
/// raw [`Output`].
///
/// This is the shared spawn primitive: it deliberately performs no
/// exit-code or stderr handling so each call site keeps its own tailored
/// logic on top. The returned `io::Result` is the spawn result — callers
/// apply their own context (`.with_context(...)`, `.ok()?`, `.map_err(...)`).
///
/// Records one [`boss_gh_telemetry`] sample per invocation, attributed
/// to whichever [`boss_gh_telemetry::scope`] the caller is running
/// under. Recording happens on every outcome including a spawn failure:
/// a call that never left the box is still an attempt, and dropping it
/// would make the failure invisible in exactly the situation (quota
/// exhaustion causing knock-on errors) the counter exists to explain.
pub async fn gh_output(args: &[&str]) -> std::io::Result<Output> {
    if crate::is_github_traffic_paused() {
        let result = Err(crate::github_paused_io_error());
        crate::availability::observe_output(&result);
        return result;
    }
    let timer = GhCallTimer::start_args(args);
    let result = Command::new("gh")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await;
    crate::availability::observe_output(&result);
    timer.finish_process(&result);
    result
}

/// Blocking counterpart to [`gh_output`] for the handful of call sites
/// that run outside an async context (synchronous trait impls, startup
/// capability probes).
///
/// Exists so those sites don't reach for a bare
/// `std::process::Command::new("gh")`, which would spend real quota
/// while remaining invisible to the counter — the precise blind spot
/// this instrumentation closes. Wrap the call in
/// [`boss_gh_telemetry::scope_blocking`] to attribute it; without that
/// it lands in the `unattributed` bucket, identifiable only by its
/// `verb`/`endpoint` in the persisted rows.
///
/// Unbounded: the process is waited to completion. Callers that must
/// not hang the thread (startup capability discovery) use
/// [`gh_output_blocking_timeout`] instead.
pub fn gh_output_blocking(args: &[&str]) -> std::io::Result<Output> {
    if crate::is_github_traffic_paused() {
        let result = Err(crate::github_paused_io_error());
        crate::availability::observe_output(&result);
        return result;
    }
    let timer = GhCallTimer::start_args(args);
    let result = std::process::Command::new("gh")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    crate::availability::observe_output(&result);
    timer.finish_process(&result);
    result
}

/// Like [`gh_output_blocking`], but kills `gh` and returns
/// [`std::io::ErrorKind::TimedOut`] if it has not exited by `timeout`.
///
/// Pipes are drained by the shared command runner so a chatty `gh` cannot
/// deadlock the waiter by filling stdout/stderr, matching what
/// [`std::process::Command::output`] does internally.
pub fn gh_output_blocking_timeout(args: &[&str], timeout: Duration) -> std::io::Result<Output> {
    if crate::is_github_traffic_paused() {
        let result = Err(crate::github_paused_io_error());
        crate::availability::observe_output(&result);
        return result;
    }
    let timer = GhCallTimer::start_args(args);
    let mut command = std::process::Command::new("gh");
    command.args(args).stdin(Stdio::null());
    let result = boss_command_runner::output_blocking_timeout(&mut command, timeout);
    crate::availability::observe_output(&result);
    timer.finish_process(&result);
    result
}

/// Spawn `gh` via [`gh_output`] and return the trimmed stdout on success.
/// `display` is a human-readable rendering of the command and is reused in
/// both the spawn-failure context and the non-zero-exit error message
/// (which also carries the captured stderr).
///
/// This is the happy-path convenience for sites that want a
/// `Result<String>` with the conventional "spawn failed" / "command
/// failed: <stderr>" error shape. Sites that need different exit-code
/// handling (graceful degradation, JSON parsing) call [`gh_output`]
/// directly.
pub async fn run_gh(args: &[&str], display: &str) -> Result<String> {
    let output = gh_output(args)
        .await
        .with_context(|| format!("failed to spawn `{display}`"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "`{display}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The `gh pr comment` argument vector that posts `body` on the PR at `pr_url`. The body travels as
/// one argument, so no shell ever sees it.
fn pr_comment_args<'a>(pr_url: &'a str, body: &'a str) -> [&'a str; 5] {
    ["pr", "comment", pr_url, "--body", body]
}

/// Post `body` as a new comment on the PR at `pr_url` (any form `gh pr comment` accepts, including
/// the PR's canonical URL).
pub async fn post_pr_comment(pr_url: &str, body: &str) -> Result<()> {
    run_gh(&pr_comment_args(pr_url, body), "gh pr comment").await.map(drop)
}

/// Blocking counterpart to [`post_pr_comment`] for callers that run on a blocking thread.
pub fn post_pr_comment_blocking(pr_url: &str, body: &str) -> Result<()> {
    let output = gh_output_blocking(&pr_comment_args(pr_url, body)).context("failed to spawn `gh pr comment`")?;
    if !output.status.success() {
        return Err(anyhow!(
            "`gh pr comment` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// A PR's live `mergeQueueEntry` sub-state (GitHub's merge-queue membership
/// record). `state` is GitHub's raw enum value (`AWAITING_CHECKS`,
/// `MERGEABLE`, `LOCKED`, `QUEUED`, `UNMERGEABLE`); `position` and
/// `enqueued_at` are `None` when GitHub didn't report them (rare — schema
/// says both are non-null while queued, but degrade gracefully rather than
/// drop the whole entry over a partial response).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueueEntry {
    pub state: String,
    pub position: Option<i64>,
    /// RFC 3339 timestamp of when the PR entered the queue.
    pub enqueued_at: Option<String>,
}

/// Query GitHub's GraphQL API for `pr_url`'s current merge-queue membership.
/// Returns `Some(entry)` when the PR's `mergeQueueEntry` is non-null (the PR
/// is queued), `None` when it isn't queued or on any error — a non-canonical
/// URL, a spawn/HTTP failure, a non-zero `gh` exit, or unparseable JSON.
///
/// This lives alongside [`gh_output`] because several engine call sites need
/// the same probe. It deliberately uses the GraphQL API rather than a
/// `gh pr view --json` field because `mergeQueueEntry` is not exposed as a
/// `--json` field in all installed versions of the `gh` CLI; the GraphQL API
/// is stable across versions. Degrades gracefully (returns `None`) so callers
/// can treat "not in queue" and "couldn't tell" identically.
///
/// The query folds in [`boss_gh_telemetry::RATE_LIMIT_SELECTION`] at the
/// top level. `rateLimit` is charged 0 points and is not counted as a
/// call, so this is free — and it matters here specifically: this probe
/// fires once per PR on the un-batched per-PR reconcile path, which is
/// the suspected dominant GraphQL consumer. Without the block its spend
/// would be counted as calls but contribute 0 to the points total,
/// under-attributing exactly the path under investigation.
pub async fn pr_merge_queue_entry(pr_url: &str) -> Option<MergeQueueEntry> {
    let (owner, repo, number) = crate::pr_url::parse_pr_url_parts(pr_url)?;
    pr_merge_queue_snapshot(owner, repo, number).await.ok()?.entry
}

/// GraphQL selection on `PullRequest` for node id, lifecycle, queue entry,
/// and auto-merge. Shared by [`pr_merge_queue_snapshot`] and merge withdrawal.
pub const MERGE_QUEUE_PR_FIELDS: &str =
    "id state headRefOid mergeQueueEntry { id state position enqueuedAt } autoMergeRequest { enabledAt }";

/// Extended GraphQL selection used by merge withdrawal to confirm both
/// `mergeQueueEntry: null` and a fresh `RemovedFromMergeQueueEvent`.
pub const MERGE_QUEUE_DISARM_PR_FIELDS: &str = "id state headRefOid mergeQueueEntry { id state position enqueuedAt } autoMergeRequest { enabledAt } timelineItems(itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT], last: 5) { nodes { ... on RemovedFromMergeQueueEvent { id reason createdAt } } }";

/// Commit status context used by the Boss-owned per-head automatic-merge
/// authorization gate (contingency check for Trunk and unverified backends).
pub const AUTO_MERGE_AUTH_GATE_CONTEXT: &str = "boss/auto-merge-head-authorization";

/// One `RemovedFromMergeQueueEvent` entry from a PR's GraphQL timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedFromMergeQueueRecord {
    pub id: String,
    pub reason: String,
    pub created_at: Option<String>,
}

/// A PR's state, head, and live merge-queue entry read in one GraphQL call.
/// `entry` is `None` when the PR is not queued; `pr_state` (GitHub's
/// `PullRequestState`: `OPEN`, `MERGED`, `CLOSED`) distinguishes "never
/// requeued" from "left the queue because it merged or closed".
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PrMergeQueueSnapshot {
    /// GraphQL node id of the pull request (`id` on `PullRequest`).
    pub node_id: String,
    pub pr_state: String,
    pub head_oid: String,
    /// The queue entry's node id, when the PR is queued.
    pub entry_id: Option<String>,
    pub entry: Option<MergeQueueEntry>,
    /// Whether GitHub currently has an `autoMergeRequest` on the PR.
    pub auto_merge: bool,
}

/// Typed, error-reporting counterpart of [`pr_merge_queue_entry`]: callers
/// that must distinguish "not queued" from "couldn't tell" use this one.
pub async fn pr_merge_queue_snapshot(owner: &str, repo: &str, number: u64) -> Result<PrMergeQueueSnapshot> {
    let rate_limit = boss_gh_telemetry::RATE_LIMIT_SELECTION;
    let fields = MERGE_QUEUE_PR_FIELDS;
    let query = format!(
        r#"{{ {rate_limit} repository(owner: "{owner}", name: "{repo}") {{ pullRequest(number: {number}) {{ {fields} }} }} }}"#
    );
    let out = gh_output(&["api", "graphql", "-f", &format!("query={query}")])
        .await
        .with_context(|| format!("gh api graphql mergeQueueEntry {owner}/{repo}#{number}"))?;
    anyhow::ensure!(
        out.status.success(),
        "gh api graphql mergeQueueEntry {owner}/{repo}#{number} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let body: Value = serde_json::from_slice(&out.stdout).context("unparseable mergeQueueEntry response")?;
    parse_merge_queue_snapshot(&body)
}

/// Pure mapping of the [`pr_merge_queue_snapshot`] response. A body with no
/// pull request node is an error. A null `mergeQueueEntry` is `entry: None`;
/// a missing `mergeQueueEntry` or `autoMergeRequest` field is an error, not
/// "not queued".
pub fn parse_merge_queue_snapshot(body: &Value) -> Result<PrMergeQueueSnapshot> {
    let pr = &body["data"]["repository"]["pullRequest"];
    anyhow::ensure!(pr.is_object(), "mergeQueueEntry response has no pullRequest node");
    let node_id = pr
        .get("id")
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow!("GitHub omitted PR merge state"))?
        .to_owned();
    let pr_state = pr
        .get("state")
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow!("GitHub omitted PR merge state"))?
        .to_owned();
    let Some(entry_node) = pr.get("mergeQueueEntry") else {
        anyhow::bail!("GitHub omitted queue or auto-merge state");
    };
    let Some(auto) = pr.get("autoMergeRequest") else {
        anyhow::bail!("GitHub omitted queue or auto-merge state");
    };
    Ok(PrMergeQueueSnapshot {
        node_id,
        pr_state,
        head_oid: pr["headRefOid"].as_str().unwrap_or("").to_owned(),
        entry_id: entry_node.get("id").and_then(|value| value.as_str()).map(str::to_owned),
        entry: parse_merge_queue_entry(body),
        auto_merge: !auto.is_null(),
    })
}

/// Map a GraphQL response `body` into an optional [`MergeQueueEntry`].
///
/// A null `data.repository.pullRequest.mergeQueueEntry` node yields
/// `None` (the PR is not queued). A non-null node yields `Some`, degrading
/// gracefully over a partial response: a missing `position` or `enqueuedAt`
/// becomes a `None` sub-field rather than dropping the whole entry, and a
/// missing/non-string `state` defaults to the empty string.
///
/// Kept as a pure `Value -> Option<MergeQueueEntry>` function so the mapping is
/// testable without spawning the `gh` CLI.
fn parse_merge_queue_entry(body: &Value) -> Option<MergeQueueEntry> {
    let node = &body["data"]["repository"]["pullRequest"]["mergeQueueEntry"];
    if node.is_null() {
        return None;
    }
    Some(MergeQueueEntry {
        state: node["state"].as_str().unwrap_or("").to_owned(),
        position: node["position"].as_i64(),
        enqueued_at: node["enqueuedAt"].as_str().map(str::to_owned),
    })
}

/// Extract the latest `RemovedFromMergeQueueEvent` node from a GraphQL response
/// queried with [`MERGE_QUEUE_DISARM_PR_FIELDS`].
pub fn parse_latest_removed_from_merge_queue_event(body: &Value) -> Option<RemovedFromMergeQueueRecord> {
    let nodes = body
        .pointer("/data/repository/pullRequest/timelineItems/nodes")
        .and_then(Value::as_array)?;
    nodes.iter().rev().find_map(|node| {
        let id = node.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
        let reason = node.get("reason").and_then(Value::as_str).unwrap_or("").to_owned();
        let created_at = node.get("createdAt").and_then(Value::as_str).map(str::to_owned);
        Some(RemovedFromMergeQueueRecord {
            id: id.to_owned(),
            reason,
            created_at,
        })
    })
}

/// Publish a GitHub commit status (`success`, `failure`, `pending`, `error`)
/// on `(owner_repo, sha)` for `context`. Descriptions are capped at GitHub's
/// 140-character limit.
pub async fn post_commit_status(
    runner: &dyn GhRunner,
    owner_repo: &str,
    sha: &str,
    context: &str,
    state: &str,
    description: &str,
) -> Result<()> {
    let desc: String = description.chars().take(140).collect();
    let path = format!("repos/{owner_repo}/statuses/{sha}");
    let body = serde_json::json!({
        "state": state,
        "context": context,
        "description": desc,
    });
    runner
        .rest_post(&path, &body, None)
        .await
        .map(|_| ())
        .map_err(|err| anyhow!("GitHub commit status POST {path} failed: {}", err.message))
}

const REST_PER_PAGE: usize = 100;
const MAX_REST_PAGES: usize = 100;

/// Read the latest GitHub commit status state for `context` on `(owner_repo, sha)`.
/// Pages until `context` is found or coverage is complete, failing closed on any
/// page error or missing `statuses` array.
pub async fn read_commit_status_state(
    runner: &dyn GhRunner,
    owner_repo: &str,
    sha: &str,
    context: &str,
) -> Result<Option<String>> {
    let base_path = format!("repos/{owner_repo}/commits/{sha}/status");
    let mut seen: usize = 0;
    for page in 1..=MAX_REST_PAGES {
        let path = format!("{base_path}?per_page={REST_PER_PAGE}&page={page}");
        let response = runner
            .rest_get(&path, None)
            .await
            .map_err(|err| anyhow!("GitHub commit status GET {path} failed: {}", err.message))?;
        let statuses = response
            .body
            .get("statuses")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("GitHub commit status GET {path} is missing `statuses` array"))?;
        if let Some(entry) = statuses.iter().find(|entry| {
            entry
                .get("context")
                .and_then(Value::as_str)
                .is_some_and(|ctx| ctx == context)
        }) {
            let state = entry
                .get("state")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("GitHub commit status GET {path} omitted `state` for `{context}`"))?;
            return Ok(Some(state.to_owned()));
        }
        seen += statuses.len();
        let total_count = response.body.get("total_count").and_then(Value::as_u64);
        if statuses.is_empty() {
            if let Some(total) = total_count
                && (seen as u64) < total
            {
                anyhow::bail!(
                    "GitHub commit status GET {path} returned empty page before reaching total_count={total} (seen {seen})"
                );
            }
            return Ok(None);
        }
        match total_count {
            Some(total) if seen as u64 >= total => return Ok(None),
            Some(_) => {}
            None if statuses.len() < REST_PER_PAGE => return Ok(None),
            None => {}
        }
    }
    Err(anyhow!(
        "GitHub commit status GET {base_path} exceeded {MAX_REST_PAGES} pages without completing"
    ))
}

async fn branch_rules_requires_status_check(
    runner: &dyn GhRunner,
    owner_repo: &str,
    encoded_branch: &str,
    context: &str,
) -> Result<bool> {
    let base_path = format!("repos/{owner_repo}/rules/branches/{encoded_branch}");
    for page in 1..=MAX_REST_PAGES {
        let path = format!("{base_path}?per_page={REST_PER_PAGE}&page={page}");
        let response = match runner.rest_get(&path, None).await {
            Ok(response) => response,
            Err(err) if page == 1 && err.http_status == Some(404) => return Ok(false),
            Err(err) => return Err(anyhow!("GitHub branch rules read {path} failed: {}", err.message)),
        };
        let rules = response
            .body
            .as_array()
            .ok_or_else(|| anyhow!("GitHub branch rules read {path} returned non-array JSON"))?;
        if branch_rules_json_requires_check(&response.body, context) {
            return Ok(true);
        }
        if rules.len() < REST_PER_PAGE {
            return Ok(false);
        }
    }
    Err(anyhow!(
        "GitHub branch rules read {base_path} exceeded {MAX_REST_PAGES} pages without completing"
    ))
}

/// Check whether `context` is configured as a required status check on
/// `(owner_repo, branch)` via either repository rulesets or classic branch
/// protection. Queries rulesets first so a 403 on classic branch protection
/// does not block a readable ruleset match; returns `Err` when the context is
/// unconfirmed and either read failed with a non-404 status (fail closed).
pub async fn branch_requires_status_check(
    runner: &dyn GhRunner,
    owner_repo: &str,
    branch: &str,
    context: &str,
) -> Result<bool> {
    let branch = crate::trees::encode_repo_path(branch).replace("/", "%2F");
    let rules_err = match branch_rules_requires_status_check(runner, owner_repo, &branch, context).await {
        Ok(true) => return Ok(true),
        Ok(false) => None,
        Err(err) => Some(err),
    };

    let protection_path = format!("repos/{owner_repo}/branches/{branch}/protection/required_status_checks");
    let protection_err = match runner.rest_get(&protection_path, None).await {
        Ok(response) => {
            if required_checks_json_contains(&response.body, context) {
                return Ok(true);
            }
            None
        }
        Err(err) if err.http_status == Some(404) => None,
        Err(err) => Some(anyhow!(
            "GitHub required status checks read {protection_path} failed: {}",
            err.message
        )),
    };

    if let Some(err) = rules_err.or(protection_err) {
        return Err(err);
    }
    Ok(false)
}

fn required_checks_json_contains(body: &Value, context: &str) -> bool {
    let in_contexts = body
        .get("contexts")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(context)));
    let in_checks = body.get("checks").and_then(Value::as_array).is_some_and(|arr| {
        arr.iter()
            .any(|v| v.get("context").and_then(Value::as_str) == Some(context))
    });
    in_contexts || in_checks
}

fn branch_rules_json_requires_check(body: &Value, context: &str) -> bool {
    body.as_array().is_some_and(|rules| {
        rules.iter().any(|rule| {
            rule.get("type").and_then(Value::as_str) == Some("required_status_checks")
                && rule
                    .pointer("/parameters/required_status_checks")
                    .and_then(Value::as_array)
                    .is_some_and(|checks| {
                        checks
                            .iter()
                            .any(|c| c.get("context").and_then(Value::as_str) == Some(context))
                    })
        })
    })
}

/// PR repository identity and immutable endpoint SHAs fetched from GitHub's
/// pull request REST resource (`repos/{owner}/{repo}/pulls/{number}`).
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PrRepositoryIdentity {
    pub number: u64,
    pub base_repository: String,
    pub head_repository: String,
    pub base_ref_name: String,
    pub base_default_branch: String,
    pub base_sha: String,
    pub head_sha: String,
    pub changed_files: u64,
}

/// Fetch canonical PR repository identity (`base.repo.full_name`,
/// `head.repo.full_name`, `base.ref`, `base.repo.default_branch`, and SHAs).
/// Fails closed if any required identity field is missing.
pub async fn fetch_pr_repository_identity(pr_url: &str) -> Result<PrRepositoryIdentity> {
    let value = crate::pr_files::fetch_pr_rest_resource(pr_url).await?;
    parse_pr_repository_identity(&value)
}

pub fn parse_pr_repository_identity(value: &Value) -> Result<PrRepositoryIdentity> {
    let core = crate::pr_files::parse_pr_core_identity(value)?;
    Ok(PrRepositoryIdentity::builder()
        .number(core.number)
        .base_repository(core.base_repository)
        .head_repository(core.head_repository)
        .base_ref_name(crate::pr_files::required_pr_metadata_str(value, "/base/ref")?)
        .base_default_branch(crate::pr_files::required_pr_metadata_str(
            value,
            "/base/repo/default_branch",
        )?)
        .base_sha(core.base_sha)
        .head_sha(core.head_sha)
        .changed_files(core.changed_files)
        .build())
}

/// Fetch UTF-8 file content at an exact commit SHA through the shared contents API.
/// Returns `Ok(None)` when the path does not exist at `git_ref` (HTTP 404).
pub async fn fetch_file_content_at_ref(owner_repo: &str, path: &str, git_ref: &str) -> Result<Option<String>> {
    let (owner, repo) = owner_repo
        .split_once('/')
        .filter(|(owner, repo)| !owner.is_empty() && !repo.is_empty())
        .ok_or_else(|| anyhow!("invalid repository identity `{owner_repo}`"))?;
    crate::contents::fetch_repo_file_bytes(owner, repo, path, git_ref)
        .await?
        .map(|bytes| {
            String::from_utf8(bytes).with_context(|| format!("file `{path}` at `{git_ref}` is not valid UTF-8"))
        })
        .transpose()
}

/// Fetch an immutable base-to-head diff using the shared compare transport.
/// Whitespace is preserved so callers can validate complete unified hunks.
pub async fn fetch_compare_diff(owner_repo: &str, base_sha: &str, head_sha: &str) -> Result<String> {
    crate::compare::gh_compare_diff(owner_repo, base_sha, head_sha).await
}

/// Enqueue exactly the authorized head. This never enables persistent GitHub
/// auto-merge, which could otherwise merge a later, unauthorized head.
/// Callers must enforce admission policy and backend qualification first.
pub async fn enqueue_pull_request_for_head(
    runner: &dyn GhRunner,
    pr_node_id: &str,
    expected_head_oid: &str,
) -> Result<String> {
    anyhow::ensure!(!pr_node_id.is_empty(), "enqueue requires a PR node id");
    anyhow::ensure!(!expected_head_oid.is_empty(), "enqueue requires an expected head");
    let body = runner
        .graphql(
            "mutation($pr: ID!, $head: GitObjectID!) { enqueuePullRequest(input: {pullRequestId: $pr, expectedHeadOid: $head}) { mergeQueueEntry { id } } }",
            &[("pr", pr_node_id), ("head", expected_head_oid)],
            None,
        )
        .await
        .map_err(|err| anyhow!("GitHub head-pinned enqueue failed: {}", err.message))?;
    anyhow::ensure!(
        body.get("errors")
            .is_none_or(|errors| errors.is_null() || errors.as_array().is_some_and(Vec::is_empty)),
        "GitHub head-pinned enqueue returned GraphQL errors: {}",
        body["errors"]
    );
    body.pointer("/data/enqueuePullRequest/mergeQueueEntry/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("GitHub head-pinned enqueue returned no queue entry receipt"))
}

// ── CommandGhRunner (production) ──────────────────────────────────────────────

/// Production [`GhRunner`] that spawns the `gh` CLI binary.
pub struct CommandGhRunner;

/// Scan `gh`'s stderr for an HTTP status code pattern like "(HTTP 404)" or "HTTP 404".
///
/// The canonical status-detection primitive for the crate: `contents` and
/// `trees` reuse it for their 404 branches rather than re-deriving the
/// pattern with ad-hoc `contains("404")` / `contains("http 404")` checks.
pub fn parse_http_status_from_stderr(stderr: &str) -> Option<u16> {
    git_utils::gh_cli::parse_http_status(stderr)
}

/// Map a non-success `gh` exit into a status-carrying [`GhRunnerError`],
/// extracting any HTTP status code embedded in stderr.
fn gh_status_error(output: &std::process::Output) -> GhRunnerError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let status = parse_http_status_from_stderr(&stderr).unwrap_or(0);
    GhRunnerError::with_status(status, stderr.trim().to_owned())
}

/// Construct a `gh` [`Command`], applying the `GH_TOKEN` env when a token is
/// present. Shared by [`execute_gh`] and the streaming POST path so the
/// command/token setup lives in one place.
fn gh_command(token: Option<&str>) -> Command {
    let mut cmd = Command::new("gh");
    if let Some(t) = token {
        cmd.env("GH_TOKEN", t);
    }
    cmd
}

/// Verify a completed `gh` [`Output`]'s exit status, mapping non-zero exits via
/// [`gh_status_error`]. Shared so the success/failure branch isn't spelled out
/// at each call site.
fn finalize_gh(output: std::process::Output) -> std::result::Result<std::process::Output, GhRunnerError> {
    if !output.status.success() {
        return Err(gh_status_error(&output));
    }
    Ok(output)
}

/// Spawn `gh <args>` (optionally with `GH_TOKEN` set), wait for completion, and
/// return its captured [`Output`](std::process::Output) once the exit status is
/// verified. Spawn failures map to transient errors; non-zero exits map via
/// [`gh_status_error`].
///
/// Instrumented alongside [`gh_output`]: this is the path
/// `boss_github_tracker` takes for every GraphQL query and REST
/// GET/PATCH it issues, so leaving it out would hide the whole external
/// issue-tracker reconciler from the usage profile.
async fn execute_gh(args: &[String], token: Option<&str>) -> std::result::Result<std::process::Output, GhRunnerError> {
    if crate::is_github_traffic_paused() {
        let result = Err(crate::github_paused_io_error());
        crate::availability::observe_output(&result);
        return Err(GhRunnerError::paused());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let timer = GhCallTimer::start_args(&arg_refs);
    let result = gh_command(token)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await;
    crate::availability::observe_output(&result);
    timer.finish_process(&result);

    let output = result.map_err(|e| GhRunnerError::transient(format!("failed to spawn gh: {e}")))?;

    finalize_gh(output)
}

#[async_trait]
impl GhRunner for CommandGhRunner {
    async fn graphql(
        &self,
        query: &str,
        vars: &[(&str, &str)],
        token: Option<&str>,
    ) -> std::result::Result<Value, GhRunnerError> {
        let mut args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={query}"),
        ];
        for (k, v) in vars {
            args.push("-F".to_owned());
            args.push(format!("{k}={v}"));
        }
        let output = execute_gh(&args, token).await?;

        serde_json::from_slice(&output.stdout)
            .map_err(|e| GhRunnerError::transient(format!("failed to parse graphql response: {e}")))
    }

    async fn rest_get(&self, path: &str, token: Option<&str>) -> std::result::Result<GhResponse, GhRunnerError> {
        let output = execute_gh(&["api".to_owned(), path.to_owned()], token).await?;

        let body = serde_json::from_slice(&output.stdout)
            .map_err(|e| GhRunnerError::transient(format!("failed to parse REST response: {e}")))?;
        Ok(GhResponse { body })
    }

    async fn rest_patch(
        &self,
        path: &str,
        fields: &[(&str, &str)],
        token: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError> {
        let mut args = vec!["api".to_owned(), "-X".to_owned(), "PATCH".to_owned(), path.to_owned()];
        for (k, v) in fields {
            args.push("-f".to_owned());
            args.push(format!("{k}={v}"));
        }
        let output = execute_gh(&args, token).await?;

        let body = serde_json::from_slice(&output.stdout)
            .map_err(|e| GhRunnerError::transient(format!("failed to parse PATCH response: {e}")))?;
        Ok(GhResponse { body })
    }

    async fn rest_post(
        &self,
        path: &str,
        body: &serde_json::Value,
        token: Option<&str>,
    ) -> std::result::Result<GhResponse, GhRunnerError> {
        use tokio::io::AsyncWriteExt as _;
        if crate::is_github_traffic_paused() {
            let result = Err(crate::github_paused_io_error());
            crate::availability::observe_output(&result);
            return Err(GhRunnerError::paused());
        }
        let stdin_bytes = serde_json::to_vec(body)
            .map_err(|e| GhRunnerError::transient(format!("failed to serialize POST body: {e}")))?;
        // The streaming POST can't reuse `execute_gh` (it needs a piped
        // stdin), so it carries its own timer rather than being the one
        // spawn path that escapes the count.
        let args = ["api", "-X", "POST", "--input", "-", path];
        let timer = GhCallTimer::start_args(&args);
        let mut cmd = gh_command(token);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                timer.finish(GhOutcome::Error, None);
                return Err(GhRunnerError::transient(format!("failed to spawn gh: {e}")));
            }
        };
        if let Some(mut stdin) = child.stdin.take()
            && let Err(e) = stdin.write_all(&stdin_bytes).await
        {
            timer.finish(GhOutcome::Error, None);
            return Err(GhRunnerError::transient(format!("failed to write POST body: {e}")));
        }
        let result = child.wait_with_output().await;
        crate::availability::observe_output(&result);
        timer.finish_process(&result);
        let output = result.map_err(|e| GhRunnerError::transient(format!("failed to wait for gh: {e}")))?;

        let output = finalize_gh(output)?;

        let body = serde_json::from_slice(&output.stdout)
            .map_err(|e| GhRunnerError::transient(format!("failed to parse POST response: {e}")))?;
        Ok(GhResponse { body })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::Output;
    use std::time::Instant;

    use super::*;

    /// Build a failed `gh` [`Output`] (non-zero exit) carrying `stderr`, so we
    /// can exercise [`gh_status_error`]'s observable behavior end to end.
    fn failed_output(stderr: &str) -> Output {
        Output {
            // Non-zero exit code: a real `gh` failure.
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn parses_http_404_not_found() {
        assert_eq!(parse_http_status_from_stderr("gh: Not Found (HTTP 404)"), Some(404));
    }

    #[test]
    fn parses_rate_limit_429() {
        assert_eq!(
            parse_http_status_from_stderr("gh: API rate limit exceeded (HTTP 429)"),
            Some(429)
        );
    }

    #[test]
    fn parses_server_error_503() {
        assert_eq!(
            parse_http_status_from_stderr("gh: Service Unavailable (HTTP 503)"),
            Some(503)
        );
    }

    #[test]
    fn parses_status_case_insensitively() {
        assert_eq!(parse_http_status_from_stderr("internal error: http 500"), Some(500));
    }

    #[test]
    fn api_url_is_not_mistaken_for_a_status() {
        // A bare URL has no "http " token (no space after the scheme), so the
        // https:// prefix must not produce a false-positive status code.
        assert_eq!(
            parse_http_status_from_stderr("error connecting to https://api.github.com/repos/o/r"),
            None
        );
    }

    #[test]
    fn stderr_without_a_status_yields_none() {
        assert_eq!(parse_http_status_from_stderr("could not connect to host"), None);
    }

    #[test]
    fn malformed_non_numeric_status_yields_none() {
        assert_eq!(parse_http_status_from_stderr("gh: weird (HTTP abc)"), None);
    }

    #[test]
    fn status_error_carries_parsed_status_and_trimmed_message() {
        let err = gh_status_error(&failed_output("  gh: Not Found (HTTP 404)\n"));
        assert_eq!(err.http_status, Some(404));
        assert_eq!(err.message, "gh: Not Found (HTTP 404)");
    }

    #[test]
    fn status_error_without_code_yields_status_zero_and_trimmed_message() {
        // No HTTP status in stderr => status 0 and the trimmed stderr as the
        // message, so callers treat it as a non-HTTP (transient) failure.
        let err = gh_status_error(&failed_output("\ncould not connect to host\n"));
        assert_eq!(err.http_status, Some(0));
        assert_eq!(err.message, "could not connect to host");
    }

    /// Wrap a `mergeQueueEntry` value in the GraphQL response envelope
    /// (`data.repository.pullRequest.mergeQueueEntry`) that
    /// [`parse_merge_queue_entry`] navigates.
    fn graphql_body(merge_queue_entry: serde_json::Value) -> Value {
        serde_json::json!({
            "data": { "repository": { "pullRequest": { "mergeQueueEntry": merge_queue_entry } } }
        })
    }

    #[test]
    fn parses_fully_populated_queued_entry() {
        let body = graphql_body(serde_json::json!({
            "state": "QUEUED",
            "position": 3,
            "enqueuedAt": "2026-07-14T12:00:00Z",
        }));
        assert_eq!(
            parse_merge_queue_entry(&body),
            Some(MergeQueueEntry {
                state: "QUEUED".to_owned(),
                position: Some(3),
                enqueued_at: Some("2026-07-14T12:00:00Z".to_owned()),
            })
        );
    }

    #[test]
    fn snapshot_carries_state_head_and_entry_id() {
        let body = serde_json::json!({"data": {"repository": {"pullRequest": {
            "id": "PR_1", "state": "OPEN", "headRefOid": "abc",
            "mergeQueueEntry": {"id": "MQE_1", "state": "QUEUED", "position": 1, "enqueuedAt": "2026-07-14T12:00:00Z"},
            "autoMergeRequest": null
        }}}});
        let snapshot = parse_merge_queue_snapshot(&body).unwrap();
        assert_eq!(snapshot.node_id, "PR_1");
        assert_eq!(snapshot.pr_state, "OPEN");
        assert_eq!(snapshot.head_oid, "abc");
        assert_eq!(snapshot.entry_id.as_deref(), Some("MQE_1"));
        assert!(!snapshot.auto_merge);
        assert_eq!(
            snapshot.entry.unwrap().enqueued_at.as_deref(),
            Some("2026-07-14T12:00:00Z")
        );
    }

    #[test]
    fn snapshot_with_null_entry_is_not_queued_and_missing_pr_is_an_error() {
        let body = serde_json::json!({"data": {"repository": {"pullRequest": {
            "id": "PR_1", "state": "MERGED", "headRefOid": "abc",
            "mergeQueueEntry": null, "autoMergeRequest": null
        }}}});
        let snapshot = parse_merge_queue_snapshot(&body).unwrap();
        assert_eq!(
            (
                snapshot.node_id.as_str(),
                snapshot.pr_state.as_str(),
                snapshot.entry_id,
                snapshot.entry,
                snapshot.auto_merge
            ),
            ("PR_1", "MERGED", None, None, false)
        );
        assert!(parse_merge_queue_snapshot(&serde_json::json!({"data": {"repository": null}})).is_err());
        assert!(
            parse_merge_queue_snapshot(&serde_json::json!({"data": {"repository": {"pullRequest": {
                "id": "PR_1", "state": "OPEN", "headRefOid": "abc", "mergeQueueEntry": null
            }}}}))
            .is_err(),
            "a missing autoMergeRequest field is an error, not not-queued"
        );
    }

    #[test]
    fn null_merge_queue_entry_yields_none() {
        // A PR that isn't in the queue reports a null node => not queued.
        let body = graphql_body(serde_json::Value::Null);
        assert_eq!(parse_merge_queue_entry(&body), None);
    }

    #[test]
    fn partial_entry_retains_state_with_none_subfields() {
        // A partial response (position/enqueuedAt absent) must degrade
        // gracefully: keep the entry, leave the missing sub-fields None,
        // rather than dropping the whole entry.
        let body = graphql_body(serde_json::json!({ "state": "AWAITING_CHECKS" }));
        assert_eq!(
            parse_merge_queue_entry(&body),
            Some(MergeQueueEntry {
                state: "AWAITING_CHECKS".to_owned(),
                position: None,
                enqueued_at: None,
            })
        );
    }

    #[test]
    fn partial_entry_missing_only_position_keeps_enqueued_at() {
        // Missing sub-fields are independent: an absent position must not drop
        // a present enqueuedAt.
        let body = graphql_body(serde_json::json!({
            "state": "MERGEABLE",
            "enqueuedAt": "2026-07-14T09:30:00Z",
        }));
        assert_eq!(
            parse_merge_queue_entry(&body),
            Some(MergeQueueEntry {
                state: "MERGEABLE".to_owned(),
                position: None,
                enqueued_at: Some("2026-07-14T09:30:00Z".to_owned()),
            })
        );
    }

    #[test]
    fn missing_state_defaults_to_empty_string() {
        // A non-null entry with no `state` string keeps the entry and defaults
        // `state` to "" per current behavior.
        let body = graphql_body(serde_json::json!({ "position": 1 }));
        assert_eq!(
            parse_merge_queue_entry(&body),
            Some(MergeQueueEntry {
                state: String::new(),
                position: Some(1),
                enqueued_at: None,
            })
        );
    }

    #[test]
    fn blocking_timeout_kills_a_hung_child_and_returns_timed_out() {
        let started = Instant::now();
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("30").stdin(Stdio::null());
        let err = boss_command_runner::output_blocking_timeout(&mut command, Duration::from_millis(200))
            .expect_err("sleep 30 must not outlive a 200ms bound");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "kill must return promptly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn blocking_timeout_returns_output_when_the_child_exits_in_time() {
        let mut command = std::process::Command::new("/bin/echo");
        command.arg("capability-probe").stdin(Stdio::null());
        let output = boss_command_runner::output_blocking_timeout(&mut command, Duration::from_secs(2))
            .expect("echo must finish well inside the bound");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "capability-probe");
    }

    #[test]
    fn pr_comment_args_carry_the_body_as_one_argument() {
        let body = "line one\n`code` $(not run)";
        let args = pr_comment_args("https://github.com/acme/widget/pull/7", body);
        assert_eq!(
            args,
            ["pr", "comment", "https://github.com/acme/widget/pull/7", "--body", body]
        );
    }

    #[tokio::test]
    async fn pause_gate_blocks_every_gh_runner_and_spawn_path() {
        crate::with_github_traffic_enabled_for_test(false, async {
            let out_err = gh_output(&["api", "rate_limit"])
                .await
                .expect_err("gh_output must fail fast when paused");
            assert!(crate::is_github_paused_io(&out_err));

            let run_err = run_gh(&["api", "rate_limit"], "gh api rate_limit")
                .await
                .expect_err("run_gh must fail fast when paused");
            assert!(crate::is_github_paused(&run_err));

            let snap_err = pr_merge_queue_snapshot("spinyfin", "mono", 1)
                .await
                .expect_err("pr_merge_queue_snapshot must fail fast when paused");
            assert!(crate::is_github_paused(&snap_err));

            let runner = CommandGhRunner;
            for runner_err in [
                runner.graphql("{ viewer { login } }", &[], None).await.unwrap_err(),
                runner.rest_get("rate_limit", None).await.unwrap_err(),
                runner
                    .rest_patch("repos/spinyfin/mono/issues/1", &[("state", "open")], None)
                    .await
                    .unwrap_err(),
                runner
                    .rest_post("repos/spinyfin/mono/issues", &serde_json::json!({"title": "t"}), None)
                    .await
                    .unwrap_err(),
            ] {
                assert!(runner_err.is_paused(), "expected paused GhRunnerError: {runner_err:?}");
                let wrapped = anyhow::Error::new(runner_err).context("tracker operation");
                assert!(crate::is_github_paused(&wrapped));
            }
        })
        .await;

        crate::with_github_traffic_enabled_blocking_for_test(false, || {
            let blocking_err =
                gh_output_blocking(&["auth", "status"]).expect_err("gh_output_blocking must fail fast when paused");
            assert!(crate::is_github_paused_io(&blocking_err));

            let timeout_err = gh_output_blocking_timeout(&["auth", "status"], Duration::from_secs(1))
                .expect_err("gh_output_blocking_timeout must fail fast when paused");
            assert!(crate::is_github_paused_io(&timeout_err));
        });
    }

    #[test]
    fn parses_latest_removed_from_merge_queue_event_and_required_checks() {
        let body = serde_json::json!({
            "data": {"repository": {"pullRequest": {
                "timelineItems": {"nodes": [
                    {"id": "RMQE_1", "reason": "FAILED_CHECKS", "createdAt": "2026-12-10T01:00:00Z"},
                    {"id": "RMQE_2", "reason": "MANUALLY_REMOVED", "createdAt": "2026-12-10T02:00:00Z"}
                ]}
            }}}
        });
        assert_eq!(
            parse_latest_removed_from_merge_queue_event(&body),
            Some(RemovedFromMergeQueueRecord {
                id: "RMQE_2".to_owned(),
                reason: "MANUALLY_REMOVED".to_owned(),
                created_at: Some("2026-12-10T02:00:00Z".to_owned()),
            })
        );
        assert!(required_checks_json_contains(
            &serde_json::json!({"contexts": [AUTO_MERGE_AUTH_GATE_CONTEXT]}),
            AUTO_MERGE_AUTH_GATE_CONTEXT
        ));
        assert!(branch_rules_json_requires_check(
            &serde_json::json!([{
                "type": "required_status_checks",
                "parameters": {"required_status_checks": [{"context": AUTO_MERGE_AUTH_GATE_CONTEXT}]}
            }]),
            AUTO_MERGE_AUTH_GATE_CONTEXT
        ));
    }
}
