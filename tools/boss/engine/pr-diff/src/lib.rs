//! Read-only, bounded in-memory cached PR diff service backed by GitHub.
//!
//! GitHub remains the sole source of truth: nothing is persisted to SQLite or
//! disk. Cache entries live only in memory, keyed by `(canonical_pr_url,
//! head_sha)`, and are validated against `base_sha` so base movement never
//! serves a stale comparison.
//!
//! # Request budget and correctness
//!
//! - **Unchanged cache hit (`refresh = false`)**: 1 cheap metadata request
//!   (`GET repos/{owner}/{repo}/pulls/{number}` with `Cache-Control: no-cache`)
//!   to confirm `head_sha` and `base_sha`, and **0 content requests**.
//! - **Cache miss or explicit refresh (`refresh = true`)**:
//!   1. 1 metadata request (`pulls/{number}`) to obtain `(base_sha, head_sha,
//!      changed_files)`. If `changed_files == 0`, returns an empty diff with
//!      **0 content requests**.
//!   2. 1 content request (`GET repos/{owner}/{repo}/pulls/{number}/files?per_page=100`
//!      via `gh api --paginate --slurp`) — a single HTTP round trip for PRs
//!      with at most 100 changed files, with pagination only when a PR exceeds
//!      100 files so complete file coverage is preserved (unlike the compare
//!      endpoint, which caps `files[]` at 300).
//!      Contents URL refs bind non-deleted entries to the head. Removed entries
//!      instead carry the merge-base ref: when any removed entry is present,
//!      resolve `(base_sha, head_sha)`'s merge base once via
//!      `repos/{owner}/{repo}/compare/{base_sha}...{head_sha}` (1 extra request
//!      per fetch with deletions), verify each removed entry's ref against that
//!      merge base, and walk SHA-pinned head directories to prove each path
//!      absent (one extra read per distinct ancestor directory, shared across
//!      deletions in the fetch).
//!   3. 1 post-fetch metadata verification request (`pulls/{number}`) to verify
//!      that `head_sha`, `base_sha`, and `changed_files` did not shift while
//!      reading the PR-number-addressed `/files` endpoint. If a concurrent push
//!      or base update occurred, the service retries once against the newly
//!      observed metadata; if it shifts again, it returns
//!      [`PrDiffError::ConcurrentChange`] rather than mislabeling content with
//!      the wrong comparison.

mod binding;
mod cache;
mod file_pages;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_unified_patch::ExpectedCounts;
use boss_engine_utils::epoch_time::now_epoch_secs;
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_github::pr_files::{
    PrComparisonRevision, PrFetchError, PrFileInventoryEntry, fetch_pr_files_json, fetch_pr_metadata_json,
    parse_paginated_pr_file_inventory, parse_pr_comparison_revision,
};
use boss_github::pr_url::parse_pr_url_parts;
use boss_http_retry::{RetryPolicy, backoff_delay, jitter};
use boss_protocol::{PrDiffFile, PrDiffFileStatus, PrDiffPatchOmissionReason, PrDiffView};
use tokio::sync::watch;

pub use cache::{DEFAULT_MAX_BYTES, DEFAULT_MAX_ENTRIES};
pub use file_pages::{GhPrFileSource, PrFileError, PrFileReadSession, PrFileReader, PrFileSource, ReadCoverage};

/// Default per-file inline patch size cap (256 KiB). Patches larger than this
/// are omitted with [`PrDiffPatchOmissionReason::Oversized`].
pub const DEFAULT_MAX_PATCH_BYTES: usize = 256 * 1024;

/// Default retry policy for transient upstream/network errors.
pub const DEFAULT_RETRY_POLICY: RetryPolicy = RetryPolicy::new(3, Duration::from_millis(250), Duration::from_secs(2));

/// Maximum attempts to observe a consistent `(base_sha, head_sha, changed_files)`
/// snapshot across the pre- and post-fetch metadata checks.
const MAX_CONSISTENCY_ATTEMPTS: usize = 2;

/// Validated, case-normalized canonical GitHub PR identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CanonicalPrId {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub canonical_url: String,
}

impl CanonicalPrId {
    /// Parse and strictly validate a canonical GitHub PR URL
    /// (`https://github.com/{owner}/{repo}/pull/{number}`).
    pub fn parse(raw: &str) -> Result<Self, PrDiffError> {
        let trimmed = raw.trim();
        let Some((owner, repo, number)) = parse_pr_url_parts(trimmed) else {
            return Err(PrDiffError::InvalidPrUrl(trimmed.to_owned()));
        };
        let owner_lower = owner.to_ascii_lowercase();
        let repo_lower = repo.to_ascii_lowercase();
        let canonical_url = format!("https://github.com/{owner_lower}/{repo_lower}/pull/{number}");
        if trimmed.to_ascii_lowercase() != canonical_url {
            return Err(PrDiffError::InvalidPrUrl(trimmed.to_owned()));
        }
        Ok(Self {
            owner: owner_lower,
            repo: repo_lower,
            number,
            canonical_url,
        })
    }
}

/// Classification of upstream GitHub API failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrDiffApiErrorKind {
    /// HTTP 403/429 rate-limit error. Fail fast without immediate retry.
    RateLimited,
    /// HTTP 401/403 authorization error.
    NotAuthorized,
    /// HTTP 404 PR or repository not found.
    NotFound,
    /// Shared GitHub traffic gate is paused.
    Paused,
    /// Transient network, 5xx, or `gh` subprocess I/O failure.
    Unreachable,
    /// Malformed or unexpected JSON response from GitHub.
    InvalidResponse,
}

/// Error returned by [`PrDiffSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDiffApiError {
    pub kind: PrDiffApiErrorKind,
    pub message: String,
}

impl PrDiffApiError {
    pub fn new(kind: PrDiffApiErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PrDiffApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PrDiffApiError {}

/// Explicit service-level errors surfaced as correlated RPC failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrDiffError {
    #[error("invalid canonical GitHub PR URL `{0}`: expected https://github.com/<owner>/<repo>/pull/<number>")]
    InvalidPrUrl(String),
    #[error("GitHub traffic is paused: {}", boss_github::GITHUB_PAUSED_MESSAGE)]
    TrafficPaused,
    #[error("GitHub API rate limit exceeded while fetching PR diff: {0}")]
    RateLimited(String),
    #[error("GitHub authorization failed while fetching PR diff: {0}")]
    NotAuthorized(String),
    #[error("GitHub pull request not found: {0}")]
    NotFound(String),
    #[error("PR comparison changed concurrently while fetching diff for {pr_url}; retry the request")]
    ConcurrentChange { pr_url: String },
    #[error(
        "GitHub changed-file coverage is incomplete for {pr_url}: metadata reported {expected} files but inventory returned {actual}"
    )]
    IncompleteCoverage { pr_url: String, expected: u64, actual: u64 },
    #[error("GitHub request failed while fetching PR diff: {0}")]
    Upstream(String),
    #[error("invalid GitHub response while fetching PR diff: {0}")]
    InvalidResponse(String),
}

impl From<PrDiffApiError> for PrDiffError {
    fn from(err: PrDiffApiError) -> Self {
        match err.kind {
            PrDiffApiErrorKind::RateLimited => Self::RateLimited(err.message),
            PrDiffApiErrorKind::NotAuthorized => Self::NotAuthorized(err.message),
            PrDiffApiErrorKind::NotFound => Self::NotFound(err.message),
            PrDiffApiErrorKind::Paused => Self::TrafficPaused,
            PrDiffApiErrorKind::Unreachable => Self::Upstream(err.message),
            PrDiffApiErrorKind::InvalidResponse => Self::InvalidResponse(err.message),
        }
    }
}

/// Upstream GitHub transport abstraction for [`PrDiffService`].
#[async_trait]
pub trait PrDiffSource: Send + Sync {
    /// Fetch current PR comparison metadata (`base_sha`, `head_sha`, `changed_files`).
    async fn fetch_metadata(&self, pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError>;

    /// Fetch the complete paginated inventory. Bind each entry to the requested
    /// head through its Contents URL or an immutable deletion-absence check.
    async fn fetch_files(
        &self,
        pr: &CanonicalPrId,
        revision: &PrComparisonRevision,
    ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError>;
}

/// Production [`PrDiffSource`] backed by `gh api` via [`boss_github::gh_runner::gh_output`].
pub struct GhPrDiffSource;

#[async_trait]
impl PrDiffSource for GhPrDiffSource {
    async fn fetch_metadata(&self, pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError> {
        let value = fetch_pr_metadata_json(&pr.canonical_url)
            .await
            .map_err(classify_fetch_error)?;
        parse_pr_comparison_revision(&value)
            .map_err(|err| PrDiffApiError::new(PrDiffApiErrorKind::InvalidResponse, err.to_string()))
    }

    async fn fetch_files(
        &self,
        pr: &CanonicalPrId,
        revision: &PrComparisonRevision,
    ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError> {
        let value = fetch_pr_files_json(&format!("{}/{}", pr.owner, pr.repo), pr.number)
            .await
            .map_err(classify_fetch_error)?;
        let mut files = parse_paginated_pr_file_inventory(&value)
            .map_err(|err| PrDiffApiError::new(PrDiffApiErrorKind::InvalidResponse, err.to_string()))?;
        binding::bind_deletions(pr, revision, &mut files).await?;
        Ok(files)
    }
}

fn classify_fetch_error(err: PrFetchError) -> PrDiffApiError {
    match err {
        PrFetchError::Io(err) => classify_io_error(err),
        PrFetchError::Stderr { ref stderr, .. } => {
            let kind = classify_stderr(stderr).kind;
            PrDiffApiError::new(kind, err.to_string())
        }
        PrFetchError::InvalidResponse(message) => PrDiffApiError::new(PrDiffApiErrorKind::InvalidResponse, message),
    }
}

fn classify_io_error(err: std::io::Error) -> PrDiffApiError {
    if boss_github::is_github_paused_io(&err) {
        PrDiffApiError::new(PrDiffApiErrorKind::Paused, boss_github::GITHUB_PAUSED_MESSAGE)
    } else {
        PrDiffApiError::new(PrDiffApiErrorKind::Unreachable, err.to_string())
    }
}

fn classify_stderr(stderr: &str) -> PrDiffApiError {
    let message = stderr.trim().to_owned();
    let kind = match git_utils::gh_cli::classify_failure(&message) {
        git_utils::gh_cli::GhFailure::RateLimited => PrDiffApiErrorKind::RateLimited,
        git_utils::gh_cli::GhFailure::NotAuthorized => PrDiffApiErrorKind::NotAuthorized,
        git_utils::gh_cli::GhFailure::NotFound => PrDiffApiErrorKind::NotFound,
        git_utils::gh_cli::GhFailure::Other => PrDiffApiErrorKind::Unreachable,
    };
    let message = if message.is_empty() {
        "GitHub request failed with no diagnostic output".to_owned()
    } else {
        message
    };
    PrDiffApiError::new(kind, message)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FlightKey {
    pr_url: String,
    refresh: bool,
}

#[derive(Debug, Clone)]
enum FlightOutcome {
    Pending,
    Completed(Result<PrDiffView, PrDiffError>),
    Cancelled,
}

type FlightMap = Mutex<HashMap<FlightKey, watch::Receiver<FlightOutcome>>>;

/// Async fetches are owned by the requesting future, so cancellation must wake
/// waiters and let one become leader. `boss_single_flight::SingleFlight` instead
/// blocks on a Condvar and requires an owned blocking job that survives waiter
/// cancellation; there is no such blocking job in this async GitHub transport.
struct FlightGuard<'a> {
    in_flight: &'a FlightMap,
    key: FlightKey,
    tx: watch::Sender<FlightOutcome>,
    completed: bool,
}

impl FlightGuard<'_> {
    fn complete(mut self, result: Result<PrDiffView, PrDiffError>) -> Result<PrDiffView, PrDiffError> {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
        let _ = self.tx.send(FlightOutcome::Completed(result.clone()));
        self.completed = true;
        result
    }
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.key);
            let _ = self.tx.send(FlightOutcome::Cancelled);
        }
    }
}

/// Bounded, in-memory cached PR diff fetcher with single-flight coalescing.
pub struct PrDiffService {
    source: Arc<dyn PrDiffSource>,
    cache: Mutex<cache::PrDiffCache>,
    in_flight: FlightMap,
    retry: RetryPolicy,
    max_patch_bytes: usize,
}

impl Default for PrDiffService {
    fn default() -> Self {
        Self::new()
    }
}

impl PrDiffService {
    /// Production service backed by `gh api` with default cache and retry bounds.
    pub fn new() -> Self {
        Self::with_config(
            Arc::new(GhPrDiffSource),
            DEFAULT_MAX_ENTRIES,
            DEFAULT_MAX_BYTES,
            DEFAULT_MAX_PATCH_BYTES,
            DEFAULT_RETRY_POLICY,
        )
    }

    /// Test-friendly constructor using an injected [`PrDiffSource`] and
    /// zero-delay retries.
    pub fn with_source(source: Arc<dyn PrDiffSource>) -> Self {
        Self::with_config(
            source,
            DEFAULT_MAX_ENTRIES,
            DEFAULT_MAX_BYTES,
            DEFAULT_MAX_PATCH_BYTES,
            RetryPolicy::new(3, Duration::ZERO, Duration::ZERO),
        )
    }

    /// Full constructor allowing custom cache bounds, patch size cap, and retry
    /// policy.
    pub fn with_config(
        source: Arc<dyn PrDiffSource>,
        max_entries: usize,
        max_bytes: usize,
        max_patch_bytes: usize,
        retry: RetryPolicy,
    ) -> Self {
        Self {
            source,
            cache: Mutex::new(cache::PrDiffCache::new(max_entries, max_bytes)),
            in_flight: Mutex::new(HashMap::new()),
            retry,
            max_patch_bytes,
        }
    }

    /// Fetch (or serve from the bounded in-memory cache) a read-only PR diff.
    ///
    /// Concurrent identical requests coalesce into a single upstream flight.
    /// Respects shared GitHub traffic gating before issuing any request.
    pub async fn get_pr_diff(&self, pr_url: &str, refresh: bool) -> Result<PrDiffView, PrDiffError> {
        let pr = CanonicalPrId::parse(pr_url)?;
        check_traffic()?;

        let key = FlightKey {
            pr_url: pr.canonical_url.clone(),
            refresh,
        };

        enum FlightRole<'a> {
            Leader(FlightGuard<'a>),
            Waiter(watch::Receiver<FlightOutcome>),
        }

        loop {
            let role = {
                let mut flights = self.in_flight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(rx) = flights.get(&key) {
                    FlightRole::Waiter(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(FlightOutcome::Pending);
                    flights.insert(key.clone(), rx);
                    FlightRole::Leader(FlightGuard {
                        in_flight: &self.in_flight,
                        key: key.clone(),
                        tx,
                        completed: false,
                    })
                }
            };

            match role {
                FlightRole::Leader(guard) => {
                    let result = self.fetch_or_cached(&pr, refresh).await;
                    return guard.complete(result);
                }
                FlightRole::Waiter(mut rx) => {
                    let outcome = rx
                        .wait_for(|state| !matches!(state, FlightOutcome::Pending))
                        .await
                        .map(|state| state.clone())
                        .unwrap_or(FlightOutcome::Cancelled);
                    match outcome {
                        FlightOutcome::Completed(result) => return result,
                        FlightOutcome::Cancelled | FlightOutcome::Pending => continue,
                    }
                }
            }
        }
    }

    async fn fetch_or_cached(&self, pr: &CanonicalPrId, refresh: bool) -> Result<PrDiffView, PrDiffError> {
        let mut current_meta = self.fetch_metadata_with_retry(pr).await?;

        for attempt in 0..MAX_CONSISTENCY_ATTEMPTS {
            if !refresh && attempt == 0 {
                let cached = self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(
                    &pr.canonical_url,
                    &current_meta.head_sha,
                    &current_meta.base_sha,
                );
                if let Some(diff) = cached {
                    return Ok(diff);
                }
            }

            if current_meta.changed_files == 0 {
                let diff = PrDiffView::builder()
                    .pr_url(pr.canonical_url.clone())
                    .base_sha(current_meta.base_sha)
                    .head_sha(current_meta.head_sha)
                    .fetched_at(format_epoch_iso8601(now_epoch_secs()))
                    .files(Vec::new())
                    .build();
                self.cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(diff.clone());
                return Ok(diff);
            }

            let raw_files = self.fetch_files_with_retry(pr, &current_meta).await?;
            let after_meta = self.fetch_metadata_with_retry(pr).await?;

            if raw_files
                .iter()
                .any(|file| file.contents_ref.as_deref() != Some(current_meta.head_sha.as_str()))
                || after_meta.head_sha != current_meta.head_sha
                || after_meta.base_sha != current_meta.base_sha
                || after_meta.changed_files != current_meta.changed_files
            {
                tracing::info!(
                    pr_url = %pr.canonical_url,
                    before_base = %current_meta.base_sha,
                    after_base = %after_meta.base_sha,
                    before_head = %current_meta.head_sha,
                    after_head = %after_meta.head_sha,
                    attempt,
                    "PR comparison shifted during diff fetch"
                );
                self.cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .invalidate_pr(&pr.canonical_url);
                if attempt + 1 < MAX_CONSISTENCY_ATTEMPTS {
                    current_meta = after_meta;
                    let delay = jitter(backoff_delay(&self.retry, attempt as u32 + 1));
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    continue;
                }
                return Err(PrDiffError::ConcurrentChange {
                    pr_url: pr.canonical_url.clone(),
                });
            }

            if raw_files.len() as u64 != current_meta.changed_files {
                return Err(PrDiffError::IncompleteCoverage {
                    pr_url: pr.canonical_url.clone(),
                    expected: current_meta.changed_files,
                    actual: raw_files.len() as u64,
                });
            }

            let files = raw_files
                .into_iter()
                .map(|entry| convert_file_entry(entry, self.max_patch_bytes))
                .collect();

            let diff = PrDiffView::builder()
                .pr_url(pr.canonical_url.clone())
                .base_sha(current_meta.base_sha)
                .head_sha(current_meta.head_sha)
                .fetched_at(format_epoch_iso8601(now_epoch_secs()))
                .files(files)
                .build();

            self.cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(diff.clone());

            return Ok(diff);
        }

        Err(PrDiffError::ConcurrentChange {
            pr_url: pr.canonical_url.clone(),
        })
    }

    async fn fetch_metadata_with_retry(&self, pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffError> {
        self.run_with_retry(|| self.source.fetch_metadata(pr)).await
    }

    async fn fetch_files_with_retry(
        &self,
        pr: &CanonicalPrId,
        revision: &PrComparisonRevision,
    ) -> Result<Vec<PrFileInventoryEntry>, PrDiffError> {
        self.run_with_retry(|| self.source.fetch_files(pr, revision)).await
    }

    async fn run_with_retry<T, F, Fut>(&self, mut op: F) -> Result<T, PrDiffError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, PrDiffApiError>>,
    {
        let max_attempts = self.retry.max_attempts.max(1);
        for attempt in 1..=max_attempts {
            check_traffic()?;
            match op().await {
                Ok(value) => return Ok(value),
                Err(err) => {
                    let retryable = err.kind == PrDiffApiErrorKind::Unreachable;
                    if !retryable || attempt >= max_attempts {
                        return Err(err.into());
                    }
                    let delay = jitter(backoff_delay(&self.retry, attempt));
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        unreachable!("retry loop always returns on the final attempt")
    }
}

fn check_traffic() -> Result<(), PrDiffError> {
    boss_github::check_github_traffic_allowed().map_err(|_| PrDiffError::TrafficPaused)
}

fn normalize_status(raw: &str) -> PrDiffFileStatus {
    match raw {
        "added" => PrDiffFileStatus::Added,
        "removed" | "deleted" => PrDiffFileStatus::Deleted,
        "renamed" | "copied" => PrDiffFileStatus::Renamed,
        _ => PrDiffFileStatus::Modified,
    }
}

fn convert_file_entry(entry: PrFileInventoryEntry, max_patch_bytes: usize) -> PrDiffFile {
    let status = normalize_status(&entry.status);
    let (patch, omission_reason) = match entry.patch {
        Some(raw_patch) => {
            if raw_patch.len() > max_patch_bytes {
                (None, Some(PrDiffPatchOmissionReason::Oversized))
            } else {
                let expected = ExpectedCounts {
                    additions: entry.additions,
                    deletions: entry.deletions,
                };
                match boss_engine_unified_patch::normalize(&raw_patch, Some(expected)) {
                    Ok(_) => (Some(raw_patch), None),
                    Err(_) => (None, Some(PrDiffPatchOmissionReason::Incomplete)),
                }
            }
        }
        None => {
            if entry.additions > 0 || entry.deletions > 0 {
                // GitHub reports line additions/deletions for large text files
                // even when it omits the inline `patch` payload.
                (None, Some(PrDiffPatchOmissionReason::Oversized))
            } else {
                // Zero line counts cannot distinguish binary edits, pure renames,
                // empty text files, and mode-only changes.
                (None, Some(PrDiffPatchOmissionReason::NoTextPatch))
            }
        }
    };

    PrDiffFile::builder()
        .path(entry.filename)
        .additions(entry.additions)
        .deletions(entry.deletions)
        .status(status)
        .maybe_omission_reason(omission_reason)
        .maybe_patch(patch)
        .maybe_previous_path(entry.previous_filename)
        .build()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod regression_tests;
