use super::*;

pub use boss_observation_contracts::{
    MergeProbe, NoopMergeProbe, OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState,
    PrReviewState, ShallowProbe, TrunkQueueCheckFailure,
};

/// `MergeProbe` that shells out to `gh pr view <url> --json …`.
#[derive(Default)]
pub struct CommandMergeProbe {
    #[cfg(test)]
    pub(crate) test_runner: Option<TestProbeRunner>,
    /// ETag cache for the commit combined-status REST sub-signal
    /// (`repos/{owner}/{repo}/commits/{sha}/status`, fetched by
    /// [`Self::fetch_commit_combined_state_for_empty_rollup`]), keyed by
    /// the API path. A cached entry lets the next identical request carry
    /// `If-None-Match` and get back a `304` — which costs no primary REST
    /// quota — instead of re-fetching and re-parsing an unchanged
    /// resource (doc: `github-event-detection-webhooks-vs-polling`, §9.2).
    commit_status_cache: Mutex<HashMap<String, CachedCommitStatus>>,
    pub(super) merge_queue_cache: Mutex<crate::queue_capability::CapabilityCache>,
    pub(super) merge_queue_failure_backoff: Mutex<crate::queue_capability::CapabilityFailureBackoff>,
    feature_flags: Option<Arc<boss_feature_flags::FeatureFlagsStore>>,
}

tokio::task_local! { pub(super) static RATE_LIMIT_REJECTED: std::cell::Cell<bool>; }

pub(crate) const INACCESSIBLE_PROBE_ERROR_PREFIX: &str = "inaccessible GitHub resource:";

/// Prefix for a failure of the request or credentials, not of any one PR.
///
/// These errors are pass-level: the poller stops the remaining chunks, does
/// not record per-URL backoff, and retries every PR on the next pass. A scoped
/// `FORBIDDEN` / repository `NOT_FOUND`, by contrast, keeps the
/// [`INACCESSIBLE_PROBE_ERROR_PREFIX`] and its per-URL backoff.
pub(crate) const PASS_LEVEL_PROBE_ERROR_PREFIX: &str = "pass-level GitHub request failure:";

pub(crate) fn is_inaccessible_probe_error(err: &str) -> bool {
    err.starts_with(INACCESSIBLE_PROBE_ERROR_PREFIX)
}

/// Substrings that identify a request-level credential or scope failure.
/// One list so stderr, GraphQL `message`, and pass-level classification agree.
pub(crate) const AUTH_FAILURE_MARKERS: &[&str] = &[
    "http 401",
    "bad credentials",
    "authentication token",
    "gh auth login",
    "insufficient_scopes",
    "required scopes",
    "requires authentication",
];

pub(crate) fn is_auth_failure_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    AUTH_FAILURE_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Whether an error says the request could not be authenticated or executed,
/// rather than that a particular PR or repository is inaccessible.
pub(crate) fn is_pass_level_probe_error(err: &str) -> bool {
    if err.starts_with(PASS_LEVEL_PROBE_ERROR_PREFIX) || err.starts_with(crate::query_rejection::QUERY_REJECTED) {
        return true;
    }
    if is_inaccessible_probe_error(err) {
        return false;
    }
    is_auth_failure_text(err)
}

fn pass_level_error_in<T>(results: &HashMap<String, std::result::Result<T, String>>) -> Option<String> {
    results.values().find_map(|result| {
        result
            .as_ref()
            .err()
            .filter(|err| is_pass_level_probe_error(err))
            .cloned()
    })
}

type BoxedBatchProbe<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = HashMap<String, std::result::Result<PrLifecycleProbe, String>>> + Send + 'a>,
>;

#[cfg(test)]
pub(crate) type TestProbeRunner = Arc<dyn Fn(Vec<String>) -> TestProbeOutput + Send + Sync>;
#[cfg(test)]
type TestProbeOutput =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<std::process::Output>> + Send>>;

impl std::fmt::Debug for CommandMergeProbe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CommandMergeProbe").finish_non_exhaustive()
    }
}

impl CommandMergeProbe {
    pub(super) async fn output(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        if let Err(_paused) = boss_github::check_github_traffic_allowed() {
            let result = Err(boss_github::github_paused_io_error());
            boss_github::availability::observe_output(&result);
            return result;
        }
        #[cfg(test)]
        if let Some(runner) = &self.test_runner {
            return runner(args.iter().map(|s| (*s).to_owned()).collect()).await;
        }
        gh_output(args).await
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Read runtime kill switches from `feature_flags`. Without a store every
    /// switch is at its default.
    pub fn with_feature_flags(mut self, feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>) -> Self {
        self.feature_flags = Some(feature_flags);
        self
    }

    fn rollup_pagination_completeness_enabled(&self) -> bool {
        self.feature_flags
            .as_ref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::CI_ROLLUP_PAGINATION_COMPLETENESS_FLAG))
    }

    fn observe_draft_states_enabled(&self) -> bool {
        self.feature_flags
            .as_ref()
            .is_none_or(|flags| flags.is_enabled(boss_feature_flags::PR_DRAFT_STATE_OBSERVATION_FLAG))
    }

    /// Fetch the live tip SHA of `base_ref_name` on the single-PR CLI probe
    /// path (`gh pr view --json` only exposes `baseRefOid`, which stays pinned
    /// to PR-open time). Best-effort: returns `None` on failure so the probe
    /// degrades without failing the sweep.
    async fn fetch_base_branch_tip_oid(&self, owner: &str, repo: &str, base_ref_name: &str) -> Option<String> {
        let path = format!("repos/{owner}/{repo}/git/ref/heads/{base_ref_name}");
        let output = match self.output(&["api", &path, "--jq", ".object.sha"]).await {
            Ok(out) if out.status.success() => out,
            Ok(out) => {
                tracing::debug!(
                    owner,
                    repo,
                    base_ref_name,
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                    "merge-poller: single-PR base branch tip lookup returned non-zero"
                );
                return None;
            }
            Err(err) => {
                tracing::debug!(
                    owner,
                    repo,
                    base_ref_name,
                    ?err,
                    "merge-poller: failed to spawn gh api for base branch tip lookup"
                );
                return None;
            }
        };
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!sha.is_empty() && sha != "null").then_some(sha)
    }
}

impl CommandMergeProbe {
    async fn probe_via_cli(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        let output = self.output(&[
            "pr",
            "view",
            pr_url,
            "--json",
            // `statusCheckRollup` is a nested array we parse in
            // Rust (design §Q1's "Composing the CI signal into
            // the same probe"); the previous TSV-via-jq shape
            // can't carry it without escaping headaches, so we
            // take the raw JSON document from gh instead.
            // `reviewDecision` and `reviews` are added to capture
            // the review-required state for UI indicators.
            // NOTE: `mergeQueueEntry` is intentionally omitted here —
            // `gh pr view --json` does not expose it in all `gh` versions.
            // Merge-queue state is queried separately via `gh api graphql`
            // in `fetch_merge_queue_status` below. `autoMergeRequest` (used
            // to detect a "Merge When Ready" PR that hasn't reached the
            // queue) IS a valid `--json` field, so it's requested directly.
            "state,mergedAt,closedAt,mergeable,mergeStateStatus,baseRefOid,headRefOid,headRefName,baseRefName,labels,statusCheckRollup,reviewDecision,reviews,autoMergeRequest,mergeCommit,updatedAt,id,isDraft",
        ])
        .await
        .with_context(|| format!("failed to spawn `gh pr view {pr_url}`"))?;
        if !output.status.success() {
            let stderr_raw = String::from_utf8_lossy(&output.stderr);
            let stderr_lower = stderr_raw.to_lowercase();
            if is_rate_limit_error(&stderr_raw) {
                record_rate_limit_remaining(0, "rate_limit_rejection");
                let _ = RATE_LIMIT_REJECTED.try_with(|flag| flag.set(true));
                return Err(anyhow!(
                    "`gh pr view {pr_url}` rejected: GitHub API rate limit exceeded"
                ));
            }
            if stderr_lower.contains("could not resolve to a repository")
                || stderr_lower.contains("saml")
                || stderr_lower.contains("forbidden")
                || stderr_lower.contains("resource not accessible")
                || stderr_lower.contains("http 403")
                || stderr_lower.contains("ip allow list")
                || stderr_lower.contains("oauth app access restrictions")
            {
                return Err(anyhow!(
                    "{INACCESSIBLE_PROBE_ERROR_PREFIX} `gh pr view {pr_url}` failed: {}",
                    stderr_raw.trim()
                ));
            }
            // "could not resolve to a PullRequest" / "could not resolve to a
            // Resource" / 404 means the PR itself doesn't exist any more
            // (force-deleted, transferred). We can't decide it's merged just
            // because we can't see it, so treat as closed-unmerged.
            if stderr_lower.contains("could not resolve")
                || stderr_lower.contains("404")
                || stderr_lower.contains("not found")
            {
                return Ok(PrLifecycleProbe::builder()
                    .url(pr_url.to_owned())
                    .state(PrLifecycleState::ClosedUnmerged)
                    .labels(Vec::new())
                    .review(PrReviewState::Unknown)
                    .build());
            }
            return Err(anyhow!("`gh pr view {pr_url}` failed: {}", stderr_raw.trim()));
        }
        let (owner, repo, _) = parse_pr_url_parts(pr_url).context("invalid GitHub PR URL")?;
        let default_branch = boss_github::trees::fetch_default_branch_cached(owner, repo).await?;
        let mut document: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        document["defaultBranch"] = default_branch.into();
        let stdout = document.to_string();
        // When `statusCheckRollup` is empty the GraphQL field omits
        // required-but-unstarted status contexts ("EXPECTED" in GitHub's
        // web UI). The legacy commit-status REST endpoint returns
        // `state:"pending"` in that case, which lets us show a non-green
        // indicator instead of a false-positive green.
        let combined_state =
            combined_state_lookup_outcome(self.fetch_commit_combined_state_for_empty_rollup(&stdout, pr_url).await)
                .map_err(anyhow::Error::msg)?;
        let mut probe = parse_probe_json(pr_url, &stdout, combined_state.as_deref())?;
        if probe.base_branch_tip_oid.is_none()
            && matches!(
                probe.state,
                PrLifecycleState::Open(OpenPrStatus {
                    mergeability: OpenPrMergeability::Conflict,
                    ..
                })
            )
            && let Some(base_ref_name) = probe.base_ref_name.as_deref().filter(|s| !s.is_empty())
        {
            probe.base_branch_tip_oid = self.fetch_base_branch_tip_oid(owner, repo, base_ref_name).await;
        }
        // Query merge-queue status separately via GraphQL since `gh pr view --json`
        // does not expose `mergeQueueEntry` in all installed `gh` versions.
        // `mergeQueueEntry` is not exposed as a `--json` field in all
        // installed `gh` versions, so this is a separate GraphQL probe.
        let queue_entry = pr_merge_queue_entry(pr_url).await;
        probe.in_merge_queue = queue_entry.is_some();
        probe.merge_queue_entry_state = queue_entry.as_ref().map(|e| e.state.clone());
        probe.merge_queue_position = queue_entry.as_ref().and_then(|e| e.position);
        probe.merge_queue_enqueued_at = queue_entry.and_then(|e| e.enqueued_at);
        Ok(probe)
    }
}

#[async_trait]
impl MergeProbe for CommandMergeProbe {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        self.probe_batch_via_graphql(&[pr_url.to_owned()])
            .await
            .remove(pr_url)
            .unwrap_or_else(|| Err("CI batch omitted requested PR".to_owned()))
            .map_err(anyhow::Error::msg)
    }

    async fn probe_batch(&self, pr_urls: &[String]) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        self.probe_batch_via_graphql(pr_urls).await
    }

    async fn probe_shallow_batch(
        &self,
        pr_urls: &[String],
    ) -> HashMap<String, std::result::Result<ShallowProbe, String>> {
        self.probe_chunked(pr_urls, ProbeDepth::Shallow)
            .await
            .into_iter()
            .map(|(url, result)| (url, result.map(ShallowProbe::from_full)))
            .collect()
    }

    async fn is_pr_behind_base(&self, pr_url: &str, probe: &PrLifecycleProbe) -> Result<bool> {
        if boss_observation_contracts::probe_reports_behind(probe) {
            return Ok(true);
        }
        let (owner, repo, _) = parse_pr_url_parts(pr_url).context("invalid GitHub PR URL")?;
        let base_branch = probe
            .base_ref_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("PR probe for {pr_url} did not report baseRefName"))?;
        let head_sha = probe
            .head_ref_oid
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("PR probe for {pr_url} did not report headRefOid"))?;
        let slug = format!("{owner}/{repo}");
        let endpoint = boss_github::compare::gh_compare_endpoint(&slug, base_branch, head_sha);
        let args = boss_github::compare::gh_compare_api_args(&endpoint, ".behind_by");
        let output = boss_gh_telemetry::scope(boss_gh_telemetry::callers::MERGE_WHEN_READY, self.output(&args))
            .await
            .with_context(|| format!("failed to spawn `gh api {endpoint}`"))?;
        if !output.status.success() {
            return Err(anyhow!(
                "`gh api {endpoint}` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let behind_by: u64 = stdout
            .trim()
            .parse()
            .with_context(|| format!("unexpected `.behind_by` from `gh api {endpoint}`: {:?}", stdout.trim()))?;
        Ok(behind_by > 0)
    }

    async fn probe_commit_ci(
        &self,
        pr_url: &str,
        sha: &str,
    ) -> Result<Option<boss_observation_contracts::ci_observations::CiChecks>> {
        self.fetch_commit_ci(pr_url, sha).await
    }
}

/// How much of a PR a batched probe asks GitHub for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeDepth {
    /// [`PR_PROBE_FIELDS`]: lifecycle, mergeability, reviews and the CI rollup.
    Full,
    /// [`PR_SHALLOW_FIELDS`]: lifecycle only.
    Shallow,
}

/// PRs per GraphQL query for a [`ProbeDepth::Full`] probe.
///
/// Sized from measurement against the repository the poller watches (one
/// aliased `repository` block, [`PR_PROBE_FIELDS`] per PR, `gh api graphql`):
/// 25 PRs is 1,275 requested nodes, 1 point of quota and 2.5-3.2 s; 50 is
/// 2,550 nodes, 2 points, 3.4 s; 100 is 5,100 nodes, 4 points, 5-7.5 s; 125
/// is 6,375 nodes, 5 points, 5.5-6 s. Latency grows with the query, and
/// GitHub aborts a query that runs past its own server-side limit with a 502
/// or 504, which is what a single query for every tracked PR hit once
/// the set passed ~120. 25 keeps a chunk at a few seconds, a third of that
/// limit, with room for the repository's heavier PRs (more rollup contexts,
/// slower checks) and a bad day on GitHub's side.
pub(crate) const FULL_PROBE_CHUNK_SIZE: usize = 25;

/// PRs per GraphQL query for a [`ProbeDepth::Shallow`] probe. A shallow node
/// is scalar fields and one `mergeCommit`, so its requested node count is 0
/// and the query costs 1 point and about a second at 200 PRs (measured: 25 PRs
/// 0.45 s, 100 PRs 0.8 s, 200 PRs 1.05 s). 100 leaves the same factor of
/// headroom as the full chunk.
pub(crate) const SHALLOW_PROBE_CHUNK_SIZE: usize = 100;

impl ProbeDepth {
    fn fields(self, include_shallow_draft: bool) -> &'static str {
        match self {
            Self::Full => PR_PROBE_FIELDS,
            Self::Shallow if include_shallow_draft => PR_SHALLOW_FIELDS,
            Self::Shallow => PR_SHALLOW_FIELDS_WITHOUT_DRAFT,
        }
    }

    pub(crate) fn chunk_size(self) -> usize {
        match self {
            Self::Full => FULL_PROBE_CHUNK_SIZE,
            Self::Shallow => SHALLOW_PROBE_CHUNK_SIZE,
        }
    }

    /// Key of this depth's chunk counts in the pass trace.
    pub(crate) fn chunk_work_kind(self) -> &'static str {
        match self {
            Self::Full => "probe_chunks_full",
            Self::Shallow => "probe_chunks_shallow",
        }
    }
}

/// Shared GraphQL selection set for one PR's lifecycle fields, reused for
/// every aliased `pullRequest(...)` block in [`probe_batch_via_graphql`]'s
/// query. Mirrors the field set `CommandMergeProbe::probe`'s `gh pr view
/// --json` call requests, plus `mergeQueueEntry` folded in directly (that
/// probe fetches it via a *second* `gh api graphql` round trip —
/// `pr_merge_queue_entry` — because `mergeQueueEntry` isn't a `--json` field in
/// all `gh` versions; here we just ask GraphQL for it inline, since we're
/// already hand-building the query).
///
/// GraphQL bills by node count (~cost = nodes / 100), so the connection
/// `first`/`last` caps here are the dominant per-PR lever on quota spend for
/// the *batched* sweep — a batch of `N` PRs costs `ceil(51N/100)` points at
/// the caps below, against `ceil(81N/100)` before them. (It is not a lever
/// for a single-PR query, where the 1-point floor dominates whatever the
/// node count; the fix for that path is to stop issuing single-PR queries —
/// see [`reconcile_batch`].)
///
/// The caps were re-cut against the 60 most recent PRs in the repo this
/// poller actually watches: **max 0 labels, max 12 reviews, exactly 3 rollup
/// contexts** across all of them. They are deliberately tight rather than
/// blanket `first: 100`:
///
/// - `labels(first: 10)` — boss's own label vocabulary (`blocked:*`,
///   priority, opt-out flags) is a handful of names, no sampled PR carried
///   any, and only the label *set* is consumed ([`parse_probe_json`]).
/// - `reviews(last: 10)` — the merge-gating decision is read from the
///   authoritative `reviewDecision` field, not this array; the array only
///   supplies the tooltip's reviewer login list ([`classify_review`]), which
///   takes the latest state *per author*. Truncating from the oldest end is
///   therefore the harmless direction: the only casualty is an author whose
///   sole review is older than the 10 most recent, on a PR busy enough to
///   have more than 10 (1 of 60 sampled).
/// - `contexts(first: 30)` — the first page of the CI rollup on the head
///   commit, with `pageInfo` and `totalCount` so a follow-up query can fetch the
///   rest and truncated pages are marked incomplete for CI observations
///   (`CiChecks::settled`), which never settle from a partial page. The first
///   page is deliberately **not** trimmed further even though the sampled PRs
///   all carry 3: a dropped failing context still reads as green to the
///   lifecycle classifier, so this page is not trimmed. Heads with more than
///   30 contexts are completed by [`fetch_remaining_context_pages`].
///
/// Together these cut a typical probe from ~300 requested nodes to ~51 —
/// roughly a 6x GraphQL-cost reduction with no behavioural loss for any
/// realistically-shaped PR.
///
/// `isRequired` is a field of the two `StatusCheckRollupContext` union
/// members (`CheckRun`, `StatusContext`), not of the union, so it is selected
/// inside each member's fragment; GitHub rejects a selection made directly on
/// the union and fails the whole query. It answers "required for *which* PR",
/// so it takes that PR's number: [`build_batch_query`] substitutes
/// [`PR_NUMBER_PLACEHOLDER`] with each aliased PR's own number.
macro_rules! rollup_context_node_fields {
    () => {
        concat!(
            "__typename ",
            // `completedAt` is requested for one reader only: it is the episode
            // discriminator `trunk_queue_adopt` keys adoption on (a head sha is not
            // one — a PR can be queued twice on an unchanged head) and the only
            // datum that says how old an eviction is. It is a scalar on a node
            // already being fetched, so it costs no extra GraphQL nodes.
            "... on CheckRun { name status conclusion detailsUrl startedAt completedAt ",
            "isRequired(pullRequestNumber: <pr-number>) } ",
            "... on StatusContext { context state targetUrl createdAt ",
            "isRequired(pullRequestNumber: <pr-number>) }"
        )
    };
}

/// The rollup context selection shared with commit-addressed lookups.
pub(crate) const ROLLUP_CONTEXT_NODE_FIELDS: &str = rollup_context_node_fields!();

/// Stands in for the aliased PR's number in a per-PR selection set (see
/// [`rollup_context_node_fields`]); [`build_batch_query`] replaces it.
pub(crate) const PR_NUMBER_PLACEHOLDER: &str = "<pr-number>";

pub(crate) const PR_PROBE_FIELDS: &str = concat!(
    "repository { defaultBranchRef { name } } ",
    "baseRef { target { oid } } ",
    "state mergedAt closedAt mergeable mergeStateStatus baseRefOid headRefOid headRefName baseRefName ",
    "labels(first: 10) { nodes { name } } ",
    "reviewDecision reviews(last: 10) { nodes { author { login } state } } ",
    "mergeQueueEntry { state position enqueuedAt } ",
    "autoMergeRequest { enabledAt } ",
    "mergeCommit { oid } updatedAt id isDraft ",
    "commits(last: 1) { nodes { commit { oid statusCheckRollup { contexts(first: 30) { ",
    "totalCount pageInfo { hasNextPage endCursor } nodes { ",
    rollup_context_node_fields!(),
    " } } } } } }",
);

/// Extra rollup pages after the first 30. GitHub caps a connection page at
/// 100; a handful of extra pages covers any realistic check set.
const ROLLUP_CONTEXT_PAGE_SIZE: u32 = 100;
const ROLLUP_CONTEXT_MAX_EXTRA_PAGES: u32 = 5;

/// Selection set for a [`ProbeDepth::Shallow`] probe: what the merge and
/// close transitions read, and nothing a still-open PR's upkeep would need.
///
/// Scalars plus `mergeCommit { oid }` and the repository's default branch, so
/// the requested node count is 0 and a query costs the 1-point floor however
/// many PRs it carries. The base and head refs and the default branch are here
/// because they are what refuses a PR merged into a branch other than the
/// default (`require_default_branch`) and what the post-merge review keys on;
/// a merge recorded without them could complete work that never landed.
/// `updatedAt` is what lets the poller notice that a PR it is watching
/// cheaply has become active again. `mergeQueueEntry` and `autoMergeRequest`
/// are scalars-plus-null-object, still 0 requested nodes, and are how a
/// shallow probe notices that GitHub queued the PR or armed auto-merge so
/// the next pass can promote it to the full tier.
pub(crate) const PR_SHALLOW_FIELDS: &str = concat!(
    "repository { defaultBranchRef { name } } ",
    "state isDraft mergedAt closedAt baseRefOid headRefOid headRefName baseRefName ",
    "mergeQueueEntry { state } autoMergeRequest { enabledAt } ",
    "mergeCommit { oid } updatedAt",
);

/// [`PR_SHALLOW_FIELDS`] without `isDraft`, used when
/// `pr_draft_state_observation` is disabled.
pub(crate) const PR_SHALLOW_FIELDS_WITHOUT_DRAFT: &str = concat!(
    "repository { defaultBranchRef { name } } ",
    "state mergedAt closedAt baseRefOid headRefOid headRefName baseRefName ",
    "mergeQueueEntry { state } autoMergeRequest { enabledAt } ",
    "mergeCommit { oid } updatedAt",
);

/// Batch-probe every PR in `pr_urls` with `gh api graphql`, instead of one
/// `gh pr view` (+ one `mergeQueueEntry` lookup) per PR. Each distinct
/// repository referenced in a chunk gets one aliased `repository(...)` block;
/// each PR within that repo gets one aliased `pullRequest(...)` block inside
/// it. The URLs are split into fixed-size chunks ([`FULL_PROBE_CHUNK_SIZE`])
/// and each chunk is one query with its own deadline, so one query that
/// GitHub rejects or that never returns costs only its own PRs.
///
/// Reuses [`parse_probe_json`] by reshaping each aliased PR node back into
/// the same flat JSON document shape `gh pr view --json` produces, so the
/// single-PR classification logic (CI rollup collapsing, review-state
/// derivation, per-org review-signal reclassification, …) isn't duplicated.
///
/// Degrades per-PR, not per-pass: a URL that isn't a canonical GitHub PR
/// URL, or whose GraphQL node comes back null (PR force-deleted/
/// transferred — mapped to `ClosedUnmerged`, matching `probe`'s 404
/// handling), is resolved independently of its siblings. Query-wide errors,
/// malformed JSON and non-zero exits without a usable body retry in halves
/// *within the chunk*, reaching individual probes only at singleton leaves.
/// The chunk's deadline bounds every await in it; completed results survive
/// while unfinished URLs return retryable errors for a later pass. Spawn
/// failures and rate-limit rejections return retryable errors without
/// amplifying requests, and a rate-limit rejection ends the call: the
/// chunks after it are not sent.
impl CommandMergeProbe {
    pub(crate) async fn probe_batch_via_graphql(
        &self,
        pr_urls: &[String],
    ) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        self.probe_chunked(pr_urls, ProbeDepth::Full).await
    }

    /// Probes `pr_urls` in chunks of [`ProbeDepth::chunk_size`], in the pass's
    /// attendance order (terminal candidates first, then least recently
    /// attended), one query per chunk, one chunk at a time.
    ///
    /// Each chunk gets its own deadline, `min(30 s, pass time left / 4)`,
    /// taken when the chunk starts (see [`crate::probe_budget::deadline`]). A
    /// chunk that is rejected or hangs therefore spends its own allowance and
    /// no more: the chunks after it still run. The allowance shrinks with the
    /// pass's remaining time, so a run of failing chunks cannot take the pass;
    /// a chunk reached with the allowance already spent is deferred, comes
    /// back as retryable errors, and sorts to the front of the next pass.
    ///
    /// Chunks are sent one at a time on purpose. The batch is what GitHub
    /// found too heavy, the points the poller spends are shared with every
    /// other consumer of the token, and a request-level rejection stops the
    /// rest instead of being multiplied by concurrency. Rate-limit, auth and
    /// invalid-query rejections are pass-level failures: their errors carry
    /// [`PASS_LEVEL_PROBE_ERROR_PREFIX`] (or the query-rejection prefix), every
    /// remaining chunk receives the same error without being queried, and
    /// none of the affected PRs is penalised with per-URL backoff.
    pub(crate) async fn probe_chunked(
        &self,
        pr_urls: &[String],
        depth: ProbeDepth,
    ) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        let mut seen = std::collections::HashSet::new();
        let unique: Vec<String> = pr_urls
            .iter()
            .filter(|url| seen.insert(url.as_str()))
            .cloned()
            .collect();
        let order = crate::probe_budget::CONTEXT
            .try_with(|c| c.order.lock().unwrap().order(&unique))
            .unwrap_or(unique);
        let chunks: Vec<&[String]> = order.chunks(depth.chunk_size()).collect();
        let mut measurement = crate::probe_budget::Measurement::start(depth.chunk_work_kind(), chunks.len());
        let results = crate::probe_budget::FALLBACK
            .scope(Mutex::new(Default::default()), async {
                let _report = crate::probe_budget::FallbackReport;
                RATE_LIMIT_REJECTED
                    .scope(std::cell::Cell::new(false), async {
                        let mut out = HashMap::new();
                        let mut pass_level_failure: Option<String> = None;
                        for chunk in chunks {
                            let deadline = crate::probe_budget::deadline();
                            if crate::error_backoff_enabled()
                                && let Some(msg) = &pass_level_failure
                            {
                                out.extend(chunk.iter().map(|url| (url.clone(), Err(msg.clone()))));
                                continue;
                            }
                            if RATE_LIMIT_REJECTED.try_with(|flag| flag.get()).unwrap_or(false) {
                                let msg = "GitHub API rate limit exceeded; retrying next pass".to_owned();
                                out.extend(chunk.iter().map(|url| (url.clone(), Err(msg.clone()))));
                                continue;
                            }
                            if tokio::time::Instant::now() >= deadline {
                                let msg = crate::probe_budget::PROBE_DEADLINE_EXHAUSTED.to_owned();
                                out.extend(chunk.iter().map(|url| (url.clone(), Err(msg.clone()))));
                                continue;
                            }
                            let started = tokio::time::Instant::now();
                            let _ = crate::probe_budget::CONTEXT.try_with(|context| {
                                context.order.lock().unwrap().observation.record_chunk(chunk, started);
                            });
                            measurement.attempt();
                            let mut chunk_out = self.probe_batch_with_deadline(chunk, deadline, depth).await;
                            if matches!(depth, ProbeDepth::Full) {
                                self.enrich_queue_capabilities(&mut chunk_out, deadline).await;
                            }
                            if crate::error_backoff_enabled()
                                && let Some(msg) = pass_level_error_in(&chunk_out)
                            {
                                tracing::warn!(
                                    depth = ?depth,
                                    chunk_size = chunk.len(),
                                    "merge poller: request-level probe rejection; remaining chunks deferred to next pass",
                                );
                                pass_level_failure = Some(msg);
                            }
                            if chunk.iter().all(|url| matches!(chunk_out.get(url), Some(Ok(_)))) {
                                measurement.complete();
                            } else {
                                tracing::warn!(
                                    depth = ?depth,
                                    chunk_size = chunk.len(),
                                    unobserved = chunk
                                        .iter()
                                        .filter(|url| !matches!(chunk_out.get(*url), Some(Ok(_))))
                                        .count(),
                                    "merge poller: probe chunk left PRs unobserved; they are retried first next pass",
                                );
                            }
                            out.extend(chunk_out);
                        }
                        out
                    })
                    .await
            })
            .await;
        let _ = crate::probe_budget::CONTEXT.try_with(|c| c.order.lock().unwrap().observe(&results));
        results
    }

    /// Re-runs a batch that failed with no usable response (or with an error
    /// naming no PR) as two half-size batches, recursing until a half
    /// succeeds or is a single PR (which is then probed on its own). A heavy
    /// aliased query that times out as a whole usually succeeds at half the
    /// size, so this costs a handful of batched calls instead of `N` serial
    /// per-PR calls. Every call shares `deadline`, the deadline of the chunk
    /// being retried: once it passes, PRs not yet reached come back as
    /// retryable errors and the next pass tries again.
    fn probe_batch_bisect<'a>(
        &'a self,
        order: &'a [String],
        deadline: tokio::time::Instant,
        depth: ProbeDepth,
    ) -> BoxedBatchProbe<'a> {
        Box::pin(async move {
            let _fallback = crate::probe_budget::start_fallback(order);
            if order.len() <= 1 {
                return self.probe_each_individually(order, deadline).await;
            }
            let (left, right) = order.split_at(order.len() / 2);
            let mut out = self.probe_batch_with_deadline(left, deadline, depth).await;
            if crate::error_backoff_enabled()
                && let Some(msg) = pass_level_error_in(&out)
            {
                out.extend(right.iter().map(|url| (url.clone(), Err(msg.clone()))));
            } else if RATE_LIMIT_REJECTED.try_with(|flag| flag.get()).unwrap_or(false) {
                out.extend(right.iter().map(|url| {
                    (
                        url.clone(),
                        Err("GitHub API rate limit exceeded; retrying next pass".to_owned()),
                    )
                }));
            } else {
                out.extend(self.probe_batch_with_deadline(right, deadline, depth).await);
            }
            out
        })
    }

    pub(crate) async fn probe_batch_with_deadline(
        &self,
        pr_urls: &[String],
        deadline: tokio::time::Instant,
        depth: ProbeDepth,
    ) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        let mut out = HashMap::new();
        // Dedup while parsing so a URL repeated in the input (e.g. a PR that's
        // both `in_review` and, defensively, in `stranded_blocked`) costs one
        // query slot, not two.
        let mut parsed: HashMap<String, (String, String, u64)> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        for url in pr_urls {
            if out.contains_key(url) || parsed.contains_key(url) {
                continue;
            }
            match parse_pr_url_parts(url) {
                Some((owner, repo, number)) => {
                    parsed.insert(url.clone(), (owner.to_owned(), repo.to_owned(), number));
                    order.push(url.clone());
                }
                None => {
                    out.insert(url.clone(), Err(format!("`{url}` is not a canonical GitHub PR URL")));
                }
            }
        }
        if order.is_empty() {
            return out;
        }

        let (query, alias_map) = build_batch_query(&order, &parsed, depth.fields(self.observe_draft_states_enabled()));

        tracing::debug!(
            pr_count = order.len(),
            repo_count = alias_map.len(),
            "merge poller: batched probe — one GraphQL query for this batch",
        );

        if tokio::time::Instant::now() >= deadline {
            let msg = crate::probe_budget::PROBE_DEADLINE_EXHAUSTED.to_owned();
            for url in &order {
                out.insert(url.clone(), Err(msg.clone()));
            }
            return out;
        }
        crate::probe_budget::attend(&order);
        let output = match crate::probe_budget::bounded(
            deadline,
            self.output(&["api", "graphql", "-f", &format!("query={query}")]),
        )
        .await
        {
            Ok(output) => output,
            Err(err) => {
                for url in &order {
                    out.insert(url.clone(), Err(err.clone()));
                }
                return out;
            }
        };
        let body: serde_json::Value = match output {
            // A non-zero exit here isn't necessarily a transport failure: `gh
            // api graphql` also exits non-zero whenever the response carries a
            // top-level `errors` array, which GitHub returns (alongside HTTP
            // 200 and a null node) whenever a `repository(...)` or
            // `pullRequest(...)` alias can't be resolved (repo deleted/renamed/
            // access revoked, PR deleted or transferred). Failing every URL in
            // the pass for that case would let one tracked PR that has gone
            // away stall reconciliation for every other PR indefinitely, since
            // `run_one_pass` rebuilds the same probe set every pass.
            //
            // `gh` still prints the response body in that case, and the body
            // still carries every node GitHub *could* resolve. It is parsed
            // below like a successful response, and only the PRs an error
            // names are re-probed individually — see [`batch_error_scope`].
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let parsed_json = serde_json::from_slice::<serde_json::Value>(&o.stdout);
                if let Ok(ref v) = parsed_json {
                    record_rate_limit(v);
                }
                if is_rate_limit_error(&stderr) || parsed_json.as_ref().ok().is_some_and(body_has_rate_limit_error) {
                    tracing::warn!(
                        stderr = %stderr.trim(),
                        pr_count = order.len(),
                        "merge poller: batched probe graphql call rejected — GitHub API rate limit exceeded; not retrying per-PR this pass",
                    );
                    record_rate_limit_remaining(0, "rate_limit_rejection");
                    let _ = RATE_LIMIT_REJECTED.try_with(|flag| flag.set(true));
                    let msg = "gh api graphql rejected: GitHub API rate limit exceeded".to_owned();
                    for url in &order {
                        out.insert(url.clone(), Err(msg.clone()));
                    }
                    return out;
                }
                // A query GitHub rejects as invalid fails the same way at
                // every size: halving it or probing each PR alone only
                // multiplies the failed calls.
                if let Ok(ref v) = parsed_json
                    && let Some(messages) = crate::query_rejection::request_error_messages(v)
                {
                    out.extend(crate::query_rejection::reject("probe", &messages, &order));
                    return out;
                }
                if crate::error_backoff_enabled()
                    && let Some(classification) =
                        classify_whole_batch_inaccessible(&stderr, parsed_json.as_ref().ok(), &alias_map)
                {
                    let (msg, pass_level) = match classification {
                        WholeBatchInaccessible::PassLevel(detail) => {
                            (format!("{PASS_LEVEL_PROBE_ERROR_PREFIX} {detail}"), true)
                        }
                        WholeBatchInaccessible::Inaccessible(detail) => {
                            (format!("{INACCESSIBLE_PROBE_ERROR_PREFIX} {detail}"), false)
                        }
                    };
                    tracing::warn!(
                        detail = %msg,
                        pass_level,
                        pr_count = order.len(),
                        "merge poller: batched probe graphql call failed with whole-scope permission/access error; skipping bisection and CLI fallback",
                    );
                    for url in &order {
                        out.insert(url.clone(), Err(msg.clone()));
                    }
                    return out;
                }
                if o.status.success() {
                    match parsed_json {
                        Ok(v) => v,
                        Err(err) => {
                            tracing::warn!(%err, "merge poller: invalid batched probe response; retrying in halves");
                            out.extend(self.probe_batch_bisect(&order, deadline, depth).await);
                            return out;
                        }
                    }
                } else {
                    match parsed_json {
                        Ok(v) if v.get("data").is_some_and(|data| data.is_object()) => v,
                        Ok(v) => {
                            // No `data` object. A repo-scoped inaccessible error
                            // still names its alias: mark only that alias's URLs
                            // and re-probe the rest, instead of backing off the
                            // whole multi-repo chunk. With the kill switch off
                            // the pre-#4818 path retries every URL in halves,
                            // reaching the CLI fallback at singleton leaves.
                            if crate::error_backoff_enabled() {
                                let scoped = classify_scoped_url_errors(&v, &alias_map);
                                let mut remaining = Vec::new();
                                for url in &order {
                                    match scoped.get(url) {
                                        Some(ScopedUrlAction::Inaccessible(reason)) => {
                                            out.insert(
                                                url.clone(),
                                                Err(format!("{INACCESSIBLE_PROBE_ERROR_PREFIX} {reason}")),
                                            );
                                        }
                                        _ => remaining.push(url.clone()),
                                    }
                                }
                                if remaining.len() < order.len() {
                                    tracing::warn!(
                                        marked_inaccessible = order.len() - remaining.len(),
                                        remaining = remaining.len(),
                                        pr_count = order.len(),
                                        "merge poller: scoped inaccessible error with no data object; \
                                         re-probing the rest of the chunk",
                                    );
                                    if !remaining.is_empty() {
                                        out.extend(self.probe_batch_bisect(&remaining, deadline, depth).await);
                                    }
                                    return out;
                                }
                            }
                            tracing::warn!(
                                stderr = %stderr.trim(),
                                pr_count = order.len(),
                                "merge poller: batched probe graphql call failed with no usable response — \
                                 retrying in halves",
                            );
                            out.extend(self.probe_batch_bisect(&order, deadline, depth).await);
                            return out;
                        }
                        Err(_) => {
                            // No usable body identifies affected PRs. Retry in
                            // halves, reaching individual probes only at leaves,
                            // with every await bounded by the shared deadline.
                            tracing::warn!(
                                stderr = %stderr.trim(),
                                pr_count = order.len(),
                                "merge poller: batched probe graphql call failed with no usable response — \
                                 retrying in halves",
                            );
                            out.extend(self.probe_batch_bisect(&order, deadline, depth).await);
                            return out;
                        }
                    }
                }
            }
            Err(err) => {
                let msg = format!("failed to spawn batched probe `gh api graphql`: {err}");
                for url in &order {
                    out.insert(url.clone(), Err(msg.clone()));
                }
                return out;
            }
        };

        // A response can carry a top-level `errors` array alongside partial
        // `data` (one PR or repo alias doesn't resolve, the rest do). Only the
        // PRs an error names are untrusted; the others are read from this
        // response as usual. Deterministic scoped outcomes (`NOT_FOUND` on a
        // deleted PR, or `FORBIDDEN`/SAML/repo `NOT_FOUND`) resolve directly
        // from the batch body without spawning per-PR `gh pr view` calls.
        let mut scoped_actions: HashMap<String, ScopedUrlAction> = HashMap::new();
        let untrusted: std::collections::HashSet<String> = match batch_error_scope(&body, &alias_map) {
            BatchErrorScope::Clean => Default::default(),
            BatchErrorScope::Urls(urls) => {
                let error_backoff = crate::error_backoff_enabled();
                if error_backoff {
                    scoped_actions = classify_scoped_url_errors(&body, &alias_map);
                }
                let cli_fallbacks = if error_backoff {
                    urls.iter()
                        .filter(|url| matches!(scoped_actions.get(*url), None | Some(ScopedUrlAction::FallbackCli)))
                        .count()
                } else {
                    urls.len()
                };
                tracing::info!(
                    errors = %body["errors"],
                    affected = urls.len(),
                    cli_fallbacks,
                    pr_count = order.len(),
                    "merge poller: batched probe graphql response carried scoped errors",
                );
                urls
            }
            BatchErrorScope::Whole => {
                tracing::warn!(
                    errors = %body["errors"],
                    pr_count = order.len(),
                    "merge poller: batched probe graphql response carried an error that names no PR — \
                     retrying in halves",
                );
                out.extend(self.probe_batch_bisect(&order, deadline, depth).await);
                return out;
            }
        };

        let nodes: HashMap<_, _> = walk_batch_response(&body, &alias_map).into_iter().collect();
        let extra_contexts = if depth == ProbeDepth::Full {
            self.fetch_remaining_context_pages(deadline, &parsed, &nodes, &untrusted)
                .await
        } else {
            HashMap::new()
        };
        let mut pending = HashMap::new();
        for url in &order {
            let pr_node = nodes.get(url).copied().flatten();
            if untrusted.contains(url) {
                let scoped_action = crate::error_backoff_enabled()
                    .then_some(scoped_actions.get(url))
                    .flatten();
                match scoped_action {
                    Some(ScopedUrlAction::PrNotFound) => {
                        // `PrNotFound` is only produced when the PR node is
                        // null; fall through to the null-node `ClosedUnmerged`
                        // branch below.
                    }
                    Some(ScopedUrlAction::Inaccessible(reason)) => {
                        out.insert(url.clone(), Err(format!("{INACCESSIBLE_PROBE_ERROR_PREFIX} {reason}")));
                        continue;
                    }
                    Some(ScopedUrlAction::FallbackCli) | None => {
                        pending.insert(url.clone(), None);
                        continue;
                    }
                }
            }
            let Some(pr_node) = pr_node else {
                // No PullRequest for this number any more (force-deleted,
                // transferred) — same "can't decide it's merged just because
                // we can't see it" fallback as `probe`'s 404 path.
                crate::probe_budget::completed(url);
                out.insert(
                    url.clone(),
                    Ok(PrLifecycleProbe::builder()
                        .url(url.clone())
                        .state(PrLifecycleState::ClosedUnmerged)
                        .labels(Vec::new())
                        .review(PrReviewState::Unknown)
                        .build()),
                );
                continue;
            };
            let mut flat = flatten_batched_pr_node(pr_node);
            if let Some(extra) = extra_contexts.get(url) {
                append_flat_rollup_nodes(&mut flat, extra.nodes.clone());
                if extra.reached_end()
                    && self.rollup_pagination_completeness_enabled()
                    && crate::probe_ci::paginated_rollup_complete(pr_node, &flat)
                {
                    flat["ciRollupComplete"] = true.into();
                }
            }
            if depth == ProbeDepth::Full && combined_status_path(&flat, url).is_some() {
                pending.insert(url.clone(), Some(flat.to_string()));
                continue;
            }
            let result = parse_probe_json(url, &flat.to_string(), None).map_err(|err| err.to_string());
            if result.is_ok() {
                crate::probe_budget::completed(url);
            }
            out.insert(url.clone(), result);
        }
        // Preserve every observation requiring no more I/O before spending
        // the allowance on status lookups or untrusted nodes.
        for url in &order {
            let Some(flat) = pending.remove(url) else { continue };
            if RATE_LIMIT_REJECTED.try_with(|flag| flag.get()).unwrap_or(false) {
                out.insert(
                    url.clone(),
                    Err("GitHub API rate limit exceeded; commit-status lookup deferred".to_owned()),
                );
                continue;
            }
            let Some(flat) = flat else {
                out.extend(self.probe_each_individually(std::slice::from_ref(url), deadline).await);
                continue;
            };
            match self
                .fetch_commit_combined_state_with_deadline(&flat, url, deadline)
                .await
            {
                Ok(combined_state) => {
                    let result = parse_probe_json(url, &flat, combined_state.as_deref()).map_err(|err| err.to_string());
                    if result.is_ok() {
                        crate::probe_budget::completed(url);
                    }
                    out.insert(url.clone(), result);
                }
                Err(err) if crate::poll_metrics::is_rate_limit_error(&err) => {
                    out.insert(url.clone(), Err(err));
                }
                Err(err) if crate::probe_budget::is_deadline_error(&err) => {
                    out.insert(url.clone(), Err(err));
                    continue;
                }
                Err(err) if boss_github::is_github_paused_message(&err) => {
                    out.insert(url.clone(), Err(err));
                }
                Err(err) => {
                    // Keep mergeability, review, and labels. Do not stamp
                    // attendance: a deferred lookup still leads the next pass
                    // so REST spend rotates across empty-rollup PRs.
                    tracing::debug!(
                        error = %err,
                        "commit-status lookup failed; continuing without combined state"
                    );
                    let result = parse_probe_json(url, &flat, None).map_err(|err| err.to_string());
                    out.insert(url.clone(), result);
                }
            }
        }
        out
    }

    /// Follow `pageInfo.hasNextPage` on each full-probe rollup until the
    /// connection is exhausted or [`ROLLUP_CONTEXT_MAX_EXTRA_PAGES`] is hit.
    async fn fetch_remaining_context_pages(
        &self,
        deadline: tokio::time::Instant,
        parsed: &HashMap<String, (String, String, u64)>,
        nodes: &HashMap<String, Option<&serde_json::Value>>,
        untrusted: &std::collections::HashSet<String>,
    ) -> HashMap<String, ExtraContexts> {
        let mut cursors: HashMap<String, String> = HashMap::new();
        for (url, node) in nodes {
            if untrusted.contains(url) {
                continue;
            }
            let Some(node) = node else { continue };
            if let Some(cursor) = rollup_context_end_cursor(node) {
                cursors.insert(url.clone(), cursor);
            }
        }
        let mut extra: HashMap<String, ExtraContexts> = HashMap::new();
        for _ in 0..ROLLUP_CONTEXT_MAX_EXTRA_PAGES {
            if cursors.is_empty() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(
                    remaining = cursors.len(),
                    "merge poller: rollup context pagination hit the probe deadline; using pages already fetched"
                );
                break;
            }
            let order: Vec<String> = cursors.keys().cloned().collect();
            let (query, alias_map) = build_context_page_query(&order, parsed, &cursors);
            let output = match crate::probe_budget::bounded(
                deadline,
                self.output(&["api", "graphql", "-f", &format!("query={query}")]),
            )
            .await
            {
                Ok(Ok(o)) if !o.stdout.is_empty() => o,
                Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {
                    tracing::warn!(
                        remaining = order.len(),
                        "merge poller: rollup context page fetch failed; using pages already fetched"
                    );
                    break;
                }
            };
            let body: serde_json::Value = match serde_json::from_slice(&output.stdout) {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(%err, "merge poller: invalid rollup context page response");
                    break;
                }
            };
            if let Some(messages) = crate::query_rejection::request_error_messages(&body) {
                crate::query_rejection::record("rollup_context_page", &messages, order.len());
                break;
            }
            record_rate_limit(&body);
            if body_has_rate_limit_error(&body) {
                record_rate_limit_remaining(0, "rate_limit_rejection");
                let _ = RATE_LIMIT_REJECTED.try_with(|flag| flag.set(true));
                break;
            }
            if let Some(errors) = body.get("errors").and_then(|e| e.as_array()).filter(|e| !e.is_empty()) {
                tracing::warn!(
                    remaining = order.len(),
                    error_count = errors.len(),
                    errors = %serde_json::Value::Array(errors.clone()),
                    "merge poller: rollup context page response carried GraphQL errors"
                );
            }
            let scope = batch_error_scope(&body, &alias_map);
            let page_nodes = walk_batch_response(&body, &alias_map);
            let mut next = HashMap::new();
            for (url, node) in page_nodes {
                let Some(node) = node else { continue };
                let commit = &node["commits"]["nodes"][0]["commit"];
                let contexts = &commit["statusCheckRollup"]["contexts"];
                let pages = extra.entry(url.clone()).or_default();
                if let Some(arr) = contexts["nodes"].as_array() {
                    pages.nodes.extend(arr.iter().cloned());
                }
                let first_head = nodes.get(&url).copied().flatten().map(|first| &first["headRefOid"]);
                pages.unreliable |= first_head != Some(&commit["oid"])
                    || match &scope {
                        BatchErrorScope::Clean => false,
                        BatchErrorScope::Urls(urls) => urls.contains(&url),
                        BatchErrorScope::Whole => true,
                    };
                pages.saw_last_page |= contexts["pageInfo"]["hasNextPage"] == false;
                if let Some(cursor) = rollup_context_end_cursor(node) {
                    next.insert(url, cursor);
                }
            }
            cursors = next;
        }
        extra
    }
}

/// The rollup contexts one PR's continuation pages returned.
#[derive(Default)]
struct ExtraContexts {
    nodes: Vec<serde_json::Value>,
    saw_last_page: bool,
    /// A page described another head commit or carried errors.
    unreliable: bool,
}

impl ExtraContexts {
    fn reached_end(&self) -> bool {
        self.saw_last_page && !self.unreliable
    }
}

fn build_context_page_query(
    order: &[String],
    parsed: &HashMap<String, (String, String, u64)>,
    cursors: &HashMap<String, String>,
) -> (String, BatchAliasMap) {
    let mut by_repo: std::collections::BTreeMap<(String, String), Vec<&String>> = std::collections::BTreeMap::new();
    for url in order {
        let (owner, repo, _) = &parsed[url];
        by_repo.entry((owner.clone(), repo.clone())).or_default().push(url);
    }
    let mut query = format!("{{ {}", boss_gh_telemetry::RATE_LIMIT_SELECTION);
    let mut alias_map: BatchAliasMap = Vec::new();
    for (repo_idx, ((owner, repo), urls)) in by_repo.iter().enumerate() {
        let repo_alias = format!("repo{repo_idx}");
        query.push_str(&format!(
            " {repo_alias}: repository(owner: \"{owner}\", name: \"{repo}\") {{"
        ));
        let mut pr_aliases = Vec::with_capacity(urls.len());
        for (pr_idx, url) in urls.iter().enumerate() {
            let number = parsed[url.as_str()].2;
            let cursor = cursors[url.as_str()].replace('\\', "\\\\").replace('"', "\\\"");
            let pr_alias = format!("pr{pr_idx}");
            query.push_str(&format!(
                " {pr_alias}: pullRequest(number: {number}) {{ commits(last: 1) {{ nodes {{ commit {{ oid statusCheckRollup {{ contexts(first: {ROLLUP_CONTEXT_PAGE_SIZE}, after: \"{cursor}\") {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {} }} }} }} }} }} }} }}",
                rollup_context_node_fields!().replace(PR_NUMBER_PLACEHOLDER, &number.to_string())
            ));
            pr_aliases.push((pr_alias, (*url).clone()));
        }
        query.push_str(" }");
        alias_map.push((repo_alias, pr_aliases));
    }
    query.push_str(" }");
    (query, alias_map)
}

/// Which PRs of a batched probe response its `errors` array leaves
/// untrusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BatchErrorScope {
    /// No errors: every node is read from the response.
    Clean,
    /// Every error names a repo or PR alias of this batch. Only these URLs
    /// need probing individually; the rest of the response stands.
    Urls(std::collections::HashSet<String>),
    /// An error names nothing in this batch (no `path`, or one that matches
    /// no alias — a query-level failure such as a server-side timeout), so
    /// no node can be trusted. Bisect, reaching single-PR probes only at
    /// leaves, within the shared deadline.
    Whole,
}

/// Scope a batched response's GraphQL `errors` to the PRs they name.
///
/// GitHub gives each error a `path` into the response: `["repo0"]` for a
/// repository that did not resolve, `["repo0", "pr3"]` for a pull request
/// that did not, and a longer path for a field inside one PR. Anything at or
/// below a PR alias taints that PR only — including a nested field error,
/// where the node is present but partly null and a null CI rollup would
/// otherwise read as green. A repo-level error taints every PR in that
/// repo. An error with no usable path taints the whole response.
///
/// Pure, so the scoping is unit-tested against synthetic responses.
pub(crate) fn batch_error_scope(body: &serde_json::Value, alias_map: &BatchAliasMap) -> BatchErrorScope {
    let Some(errors) = body
        .get("errors")
        .and_then(|e| e.as_array())
        .filter(|errors| !errors.is_empty())
    else {
        return BatchErrorScope::Clean;
    };
    let mut urls = std::collections::HashSet::new();
    for error in errors {
        let path = normalize_error_path(error);
        let Some((_, pr_aliases)) = path
            .first()
            .and_then(|repo| alias_map.iter().find(|(repo_alias, _)| repo_alias == repo))
        else {
            return BatchErrorScope::Whole;
        };
        match path
            .get(1)
            .and_then(|pr| pr_aliases.iter().find(|(pr_alias, _)| pr_alias == pr))
        {
            Some((_, url)) => {
                urls.insert(url.clone());
            }
            // The repo itself, or something under it this batch did not ask
            // for by PR alias: every PR in the repo is untrusted.
            None => urls.extend(pr_aliases.iter().map(|(_, url)| url.clone())),
        }
    }
    BatchErrorScope::Urls(urls)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphqlErrorClass {
    /// Primary or secondary GitHub API rate limit (HTTP 403/429, stderr text,
    /// or HTTP-200 GraphQL `type: "RATE_LIMITED"`).
    RateLimited,
    /// Pull-request-scoped `NOT_FOUND` (`Could not resolve to a PullRequest`).
    PrNotFound,
    /// Repository-scoped `NOT_FOUND`, `FORBIDDEN`, SAML enforcement, IP/OAuth
    /// access block, `INSUFFICIENT_SCOPES`, or credential failure.
    Inaccessible,
    /// Server-side timeout, 5xx, transport failure, or untyped transient error.
    Transient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopedUrlAction {
    PrNotFound,
    Inaccessible(String),
    FallbackCli,
}

fn normalize_error_path(error: &serde_json::Value) -> Vec<&str> {
    let mut segments: Vec<&str> = error
        .get("path")
        .and_then(|p| p.as_array())
        .map(|arr| arr.iter().filter_map(|segment| segment.as_str()).collect())
        .unwrap_or_default();
    if segments.first() == Some(&"query") && segments.get(1).is_some_and(|next| next.starts_with("repo")) {
        segments.remove(0);
    }
    segments
}

pub(crate) fn classify_graphql_error_entry(error: &serde_json::Value, alias_map: &BatchAliasMap) -> GraphqlErrorClass {
    let error_type = error.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let ext_code = error
        .get("extensions")
        .and_then(|ext| ext.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let message = error.get("message").and_then(|v| v.as_str()).unwrap_or("");
    let msg_lower = message.to_ascii_lowercase();
    let path = normalize_error_path(error);

    if error_type.eq_ignore_ascii_case("RATE_LIMITED")
        || ext_code.eq_ignore_ascii_case("RATE_LIMITED")
        || is_rate_limit_error(message)
    {
        return GraphqlErrorClass::RateLimited;
    }

    let matches_repo_alias = path
        .first()
        .and_then(|repo| alias_map.iter().find(|(repo_alias, _)| repo_alias == repo));
    let matches_pr_alias = matches_repo_alias.and_then(|(_, pr_aliases)| {
        path.get(1)
            .and_then(|pr| pr_aliases.iter().find(|(pr_alias, _)| pr_alias == pr))
    });

    if error_type == "NOT_FOUND"
        || msg_lower.contains("could not resolve to a pullrequest")
        || msg_lower.contains("could not resolve to a repository")
    {
        if msg_lower.contains("could not resolve to a pullrequest")
            || (error_type == "NOT_FOUND" && path.len() == 2 && matches_pr_alias.is_some())
        {
            return GraphqlErrorClass::PrNotFound;
        }
        if msg_lower.contains("could not resolve to a repository")
            || (error_type == "NOT_FOUND" && path.len() == 1 && matches_repo_alias.is_some())
        {
            return GraphqlErrorClass::Inaccessible;
        }
    }

    if matches!(error_type, "FORBIDDEN" | "INSUFFICIENT_SCOPES")
        || msg_lower.contains("resource not accessible")
        || msg_lower.contains("saml")
        || msg_lower.contains("ip allow list")
        || msg_lower.contains("oauth app access restrictions")
        || is_auth_failure_text(message)
    {
        return GraphqlErrorClass::Inaccessible;
    }

    GraphqlErrorClass::Transient
}

pub(crate) fn body_has_rate_limit_error(body: &serde_json::Value) -> bool {
    let empty_map = Vec::new();
    body.get("errors").and_then(|e| e.as_array()).is_some_and(|errors| {
        errors
            .iter()
            .any(|err| classify_graphql_error_entry(err, &empty_map) == GraphqlErrorClass::RateLimited)
    })
}

fn format_graphql_error_label(error: &serde_json::Value, fallback: &str) -> String {
    let error_type = error.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let message = error.get("message").and_then(|v| v.as_str()).unwrap_or(fallback);
    if !error_type.is_empty() {
        format!("{error_type}: {message}")
    } else {
        message.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WholeBatchInaccessible {
    /// Request-level auth/credential failure: no per-URL penalty.
    PassLevel(String),
    /// The response establishes that the whole chunk is inaccessible.
    Inaccessible(String),
}

fn is_request_auth_failure(error: &serde_json::Value) -> bool {
    let error_type = error.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let message = error.get("message").and_then(|v| v.as_str()).unwrap_or("");
    error_type.eq_ignore_ascii_case("INSUFFICIENT_SCOPES")
        || is_auth_failure_text(error_type)
        || is_auth_failure_text(message)
}

/// Classify a response whose errors leave the whole chunk without a usable
/// scoped result. `Inaccessible` is only chunk-wide when there is no `data`
/// object at all, or when the inaccessible error itself is path-less. If a
/// scoped `FORBIDDEN` is accompanied by an unrelated path-less error, the
/// scoped error must not condemn healthy repositories: return `None` so the
/// caller falls through to scoped classification or bisection.
pub(crate) fn classify_whole_batch_inaccessible(
    stderr: &str,
    body: Option<&serde_json::Value>,
    alias_map: &BatchAliasMap,
) -> Option<WholeBatchInaccessible> {
    if is_auth_failure_text(stderr) {
        return Some(WholeBatchInaccessible::PassLevel(stderr.trim().to_owned()));
    }
    let body = body?;
    let errors = body.get("errors").and_then(|e| e.as_array())?;
    let has_data = body.get("data").is_some_and(|data| data.is_object());
    errors.iter().find_map(|error| {
        if classify_graphql_error_entry(error, alias_map) != GraphqlErrorClass::Inaccessible {
            return None;
        }
        let path = normalize_error_path(error);
        let scoped_to_known_alias = path
            .first()
            .is_some_and(|segment| alias_map.iter().any(|(repo_alias, _)| repo_alias == segment));
        let pathless = path.is_empty() || path.iter().all(|segment| *segment == "query");
        // A repo-scoped inaccessible error must not condemn every PR in a
        // multi-repo chunk. Mark only that alias (via scoped classification
        // or bisection); chunk-wide Inaccessible is for path-less errors.
        if scoped_to_known_alias {
            return None;
        }
        if has_data && !pathless {
            return None;
        }
        let label = format_graphql_error_label(error, "GraphQL resource inaccessible");
        if is_request_auth_failure(error) {
            Some(WholeBatchInaccessible::PassLevel(label))
        } else {
            Some(WholeBatchInaccessible::Inaccessible(label))
        }
    })
}

fn classify_scoped_url_errors(body: &serde_json::Value, alias_map: &BatchAliasMap) -> HashMap<String, ScopedUrlAction> {
    let mut out: HashMap<String, ScopedUrlAction> = HashMap::new();
    let Some(errors) = body.get("errors").and_then(|e| e.as_array()) else {
        return out;
    };
    for error in errors {
        let path = normalize_error_path(error);
        let Some((repo_alias, pr_aliases)) = path
            .first()
            .and_then(|repo| alias_map.iter().find(|(repo_alias, _)| repo_alias == repo))
        else {
            continue;
        };
        let class = classify_graphql_error_entry(error, alias_map);
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("GraphQL field error")
            .to_owned();
        let affected: Vec<(&str, &String)> = match path
            .get(1)
            .and_then(|pr| pr_aliases.iter().find(|(pr_alias, _)| pr_alias == pr))
        {
            Some((pr_alias, url)) => vec![(pr_alias.as_str(), url)],
            None => pr_aliases
                .iter()
                .map(|(pr_alias, url)| (pr_alias.as_str(), url))
                .collect(),
        };
        let repo_obj = body.get("data").and_then(|d| d.get(repo_alias.as_str()));
        for (pr_alias, url) in affected {
            let pr_node = repo_obj.and_then(|r| r.as_object()).and_then(|r| r.get(pr_alias));
            let pr_is_null = pr_node.is_some_and(serde_json::Value::is_null);
            let pr_node_missing_or_null = pr_node.is_none_or(serde_json::Value::is_null);
            let at_repo_or_pr_depth =
                path.len() == 1 || (path.len() == 2 && path.get(1).is_some_and(|p| *p == pr_alias));
            let next = match class {
                GraphqlErrorClass::PrNotFound if pr_is_null => ScopedUrlAction::PrNotFound,
                GraphqlErrorClass::Inaccessible if pr_node_missing_or_null || at_repo_or_pr_depth => {
                    ScopedUrlAction::Inaccessible(message.clone())
                }
                GraphqlErrorClass::RateLimited
                | GraphqlErrorClass::PrNotFound
                | GraphqlErrorClass::Inaccessible
                | GraphqlErrorClass::Transient => ScopedUrlAction::FallbackCli,
            };
            out.entry(url.clone())
                .and_modify(|existing| {
                    *existing = match (&*existing, &next) {
                        (ScopedUrlAction::Inaccessible(_), _) => return,
                        (_, ScopedUrlAction::Inaccessible(_)) => next.clone(),
                        (_, ScopedUrlAction::FallbackCli) | (ScopedUrlAction::FallbackCli, _) => {
                            ScopedUrlAction::FallbackCli
                        }
                        (ScopedUrlAction::PrNotFound, ScopedUrlAction::PrNotFound) => ScopedUrlAction::PrNotFound,
                    };
                })
                .or_insert(next);
        }
    }
    out
}

/// repo_alias -> [(pr_alias, url)] — the aliases [`build_batch_query`] used
/// to request each PR's node, and that [`walk_batch_response`] uses to find
/// that same node back out of the response.
pub(crate) type BatchAliasMap = Vec<(String, Vec<(String, String)>)>;

/// Builds the aliased GraphQL query for a batch of PRs, grouping by (owner,
/// repo) so multi-PR-per-repo sweeps (the common case) get one
/// `repository(...)` block instead of one per PR, with `fields` as each
/// `pullRequest(...)` block's selection set (callers pass [`PR_PROBE_FIELDS`]
/// for lifecycle probing or [`DEQUEUE_EVENTS_FIELDS`] for merge-queue
/// dequeue-event polling — same aliasing/grouping logic, different payload).
/// Every [`PR_NUMBER_PLACEHOLDER`] in `fields` becomes that block's PR number.
/// Also requests [`boss_gh_telemetry::RATE_LIMIT_SELECTION`] at the query's
/// top level so every batched call doubles as a quota reading, at zero extra
/// cost (querying `rateLimit` itself doesn't consume quota).
///
/// The selection is the full block (`cost limit remaining used resetAt`),
/// not just `remaining` as it used to be. `remaining` alone tells you the
/// shared budget moved but not who moved it or by how much; `cost` is the
/// per-call number that makes the spend attributable to this sweep rather
/// than inferable from the gap between two readings.
///
/// Returns the query alongside the alias map needed to walk the response
/// back out.
///
/// Pure and side-effect-free so the alias-construction logic — grouping
/// multiple PRs per repo and multiple repos per batch — can be
/// unit-tested without a live `gh` call.
pub(crate) fn build_batch_query(
    order: &[String],
    parsed: &HashMap<String, (String, String, u64)>,
    fields: &str,
) -> (String, BatchAliasMap) {
    let mut by_repo: std::collections::BTreeMap<(String, String), Vec<&String>> = std::collections::BTreeMap::new();
    for url in order {
        let (owner, repo, _) = &parsed[url];
        by_repo.entry((owner.clone(), repo.clone())).or_default().push(url);
    }

    let mut query = format!("{{ {}", boss_gh_telemetry::RATE_LIMIT_SELECTION);
    let mut alias_map: BatchAliasMap = Vec::new();
    for (repo_idx, ((owner, repo), urls)) in by_repo.iter().enumerate() {
        let repo_alias = format!("repo{repo_idx}");
        query.push_str(&format!(
            " {repo_alias}: repository(owner: \"{owner}\", name: \"{repo}\") {{"
        ));
        let mut pr_aliases = Vec::with_capacity(urls.len());
        for (pr_idx, url) in urls.iter().enumerate() {
            let number = parsed[url.as_str()].2;
            let pr_alias = format!("pr{pr_idx}");
            let fields = fields.replace(PR_NUMBER_PLACEHOLDER, &number.to_string());
            query.push_str(&format!(" {pr_alias}: pullRequest(number: {number}) {{ {fields} }}"));
            pr_aliases.push((pr_alias, (*url).clone()));
        }
        query.push_str(" }");
        alias_map.push((repo_alias, pr_aliases));
    }
    query.push_str(" }");
    (query, alias_map)
}

/// Walks the batched GraphQL response body back out by the same aliases
/// [`build_batch_query`] used to request it, returning for each URL either
/// its raw PR node (for the caller to flatten + parse) or `None` when the
/// node came back null (PR force-deleted/transferred).
///
/// Pure and side-effect-free so the response-walk — including the
/// null-node branch — can be unit-tested against a synthetic response
/// without a live `gh` call.
pub(crate) fn walk_batch_response<'a>(
    body: &'a serde_json::Value,
    alias_map: &BatchAliasMap,
) -> Vec<(String, Option<&'a serde_json::Value>)> {
    let mut out = Vec::new();
    for (repo_alias, pr_aliases) in alias_map {
        let repo_node = &body["data"][repo_alias.as_str()];
        for (pr_alias, url) in pr_aliases {
            let pr_node = &repo_node[pr_alias.as_str()];
            out.push((url.clone(), if pr_node.is_null() { None } else { Some(pr_node) }));
        }
    }
    out
}

impl CommandMergeProbe {
    /// Probe scoped errors and singleton bisection leaves in their incoming
    /// attendance order, within the same deadline as their parent batches.
    async fn probe_each_individually(
        &self,
        urls: &[String],
        deadline: tokio::time::Instant,
    ) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        let _fallback = crate::probe_budget::start_fallback(urls);
        let mut out = HashMap::new();
        for url in urls {
            if tokio::time::Instant::now() < deadline {
                crate::probe_budget::attend(std::slice::from_ref(url));
            }
            let result = crate::probe_budget::bounded(deadline, self.probe_via_cli(url))
                .await
                .and_then(|result| result.map_err(|err| err.to_string()));
            if result.is_ok() {
                crate::probe_budget::completed(url);
            }
            out.insert(url.clone(), result);
        }
        out
    }
}

/// Reshape one aliased `pullRequest(...)` node from [`probe_batch_via_graphql`]'s
/// batched response into the flat JSON document shape `gh pr view --json`
/// produces (`labels`/`reviews`/`statusCheckRollup` as plain arrays rather
/// than `{ nodes: [...] }` connections), so [`parse_probe_json`] can parse
/// it unmodified.
pub(crate) fn flatten_batched_pr_node(node: &serde_json::Value) -> serde_json::Value {
    let labels = node["labels"]["nodes"].as_array().cloned().unwrap_or_default();
    let reviews = node["reviews"]["nodes"].as_array().cloned().unwrap_or_default();
    let rollup = node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    serde_json::json!({
        "state": node["state"],
        "mergedAt": node["mergedAt"],
        "closedAt": node["closedAt"],
        "mergeable": node["mergeable"],
        "mergeStateStatus": node["mergeStateStatus"],
        "baseRefOid": node["baseRefOid"],
        "baseRefTargetOid": node["baseRef"]["target"]["oid"],
        "headRefOid": node["headRefOid"],
        "headRefName": node["headRefName"],
        "baseRefName": node["baseRefName"],
        "defaultBranch": node["repository"]["defaultBranchRef"]["name"],
        "labels": labels,
        "statusCheckRollup": rollup,
        "ciRollupComplete": crate::probe_ci::rollup_complete(node),
        "ciHeadOid": node["commits"]["nodes"][0]["commit"]["oid"],
        "reviewDecision": node["reviewDecision"],
        "reviews": reviews,
        "mergeQueueEntry": node["mergeQueueEntry"],
        "autoMergeRequest": node["autoMergeRequest"],
        "mergeCommit": node["mergeCommit"],
        "updatedAt": node["updatedAt"],
        "id": node["id"],
        "isDraft": node["isDraft"],
    })
}

/// Cursor for the next rollup-context page, when GitHub reported one.
pub(crate) fn rollup_context_end_cursor(pr_node: &serde_json::Value) -> Option<String> {
    let contexts = &pr_node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
    let has_next = contexts["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false);
    if !has_next {
        return None;
    }
    contexts["pageInfo"]["endCursor"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn append_flat_rollup_nodes(flat: &mut serde_json::Value, extra: Vec<serde_json::Value>) {
    if extra.is_empty() {
        return;
    }
    if let Some(arr) = flat.get_mut("statusCheckRollup").and_then(|v| v.as_array_mut()) {
        arr.extend(extra);
    }
}

/// One cached `ETag` for a commit combined-status REST resource, plus the
/// combined-state string that resource resolved to the last time it was
/// fetched. Replayed verbatim on a `304 Not Modified` response, since a
/// `304` body carries no content.
#[derive(Debug, Clone)]
pub(crate) struct CachedCommitStatus {
    pub(crate) etag: String,
    pub(crate) state: Option<String>,
}

/// Outcome of a conditional `gh api -i <path>` REST GET, classified from
/// the raw process output. `gh` exits non-zero on a `304` (it treats any
/// non-2xx as an error), so the outcome must be read from the `-i`
/// status line in stdout rather than from the process exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConditionalGetOutcome {
    /// A 2xx response with a body and the `ETag` header, if GitHub sent one.
    Modified { body: String, etag: Option<String> },
    /// A `304` — the resource is unchanged since the cached `ETag` was captured.
    NotModified,
    /// Anything else: a spawn error, a non-2xx/304 status, or a response
    /// `gh -i` didn't shape the way this parser expects.
    Failed,
}

/// Split `gh api -i`'s stdout (HTTP status line, headers, a blank line,
/// then the body) into `(status_code, etag_header, body)`. Pure so it is
/// unit-testable without shelling out. Returns `None` when the first line
/// isn't a parseable status line (e.g. empty/garbled output).
///
/// Uses `str::lines()` rather than splitting on a literal `"\n\n"` because
/// `gh`'s own status line is `\n`-terminated while the header block it
/// copies verbatim from the HTTP response is `\r\n`-terminated — `lines()`
/// normalizes both.
pub(crate) fn parse_include_response(stdout: &str) -> Option<(u16, Option<String>, String)> {
    let mut lines = stdout.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let mut etag = None;
    for line in lines.by_ref() {
        if line.is_empty() {
            break; // blank line separates headers from the body
        }
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case("etag")
        {
            etag = Some(value.trim().to_owned());
        }
    }
    let body = lines.collect::<Vec<_>>().join("\n");
    Some((status, etag, body.trim().to_owned()))
}

/// Classify a `gh api -i <path> [-H "If-None-Match: …"]` invocation's raw
/// output into a [`ConditionalGetOutcome`]. Ignores `output.status` (see
/// [`ConditionalGetOutcome`]) in favour of the parsed status line.
pub(crate) fn classify_conditional_output(output: &std::process::Output) -> ConditionalGetOutcome {
    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_include_response(&stdout) {
        Some((304, _, _)) => ConditionalGetOutcome::NotModified,
        Some((status, etag, body)) if (200..300).contains(&status) => ConditionalGetOutcome::Modified { body, etag },
        _ => ConditionalGetOutcome::Failed,
    }
}

/// Apply a [`ConditionalGetOutcome`] for `api_path` against `cache`,
/// returning the resolved combined-state string. `NotModified` replays the
/// previously cached state without touching the cache; `Modified` parses
/// the fresh body and refreshes the cache entry when GitHub sent an
/// `ETag` (no `ETag` means nothing usable to conditionally request next
/// time, so the stale entry, if any, is left in place rather than wiped).
/// Pure w.r.t. the cache map so it is unit-testable without a live `gh`
/// call.
pub(crate) fn resolve_and_cache_combined_state(
    cache: &Mutex<HashMap<String, CachedCommitStatus>>,
    api_path: &str,
    outcome: ConditionalGetOutcome,
) -> Option<String> {
    match outcome {
        ConditionalGetOutcome::NotModified => cache
            .lock()
            .unwrap()
            .get(api_path)
            .and_then(|entry| entry.state.clone()),
        ConditionalGetOutcome::Modified { body, etag } => {
            let state = parse_combined_status_response(&body);
            if let Some(etag) = etag {
                cache.lock().unwrap().insert(
                    api_path.to_owned(),
                    CachedCommitStatus {
                        etag,
                        state: state.clone(),
                    },
                );
            }
            state
        }
        ConditionalGetOutcome::Failed => None,
    }
}

impl CommandMergeProbe {
    /// When `statusCheckRollup` is empty/null in `json_body`, fetches the
    /// legacy commit-status combined state (`pending` / `success` /
    /// `failure` / `error`) from GitHub's REST endpoint and returns it as
    /// a lowercase string. Returns `Ok(None)` when the rollup is non-empty
    /// (the caller should rely on rollup data in that case) or when the
    /// commit has zero recorded statuses. Transport, HTTP, rate-limit, and
    /// probe-deadline failures are returned as `Err`. The batched caller
    /// keeps rate-limit and deadline errors and treats transport/HTTP
    /// failures as absent combined state so mergeability and review still
    /// land. The CLI path ([`combined_state_lookup_outcome`]) treats
    /// rate-limit and probe-deadline failures as errors and every other
    /// lookup failure as absent combined state.
    ///
    /// This is the one sub-signal in the probe fetched over REST rather
    /// than GraphQL, so it's the one that can use a conditional request:
    /// a cached `ETag` for this resource is sent as `If-None-Match`, and
    /// an unchanged commit's status comes back as a free `304` instead of
    /// a full re-fetch (doc: `github-event-detection-webhooks-vs-polling`,
    /// §9.2).
    async fn fetch_commit_combined_state_for_empty_rollup(
        &self,
        json_body: &str,
        pr_url: &str,
    ) -> Result<Option<String>, String> {
        self.fetch_commit_combined_state_with_deadline(json_body, pr_url, crate::probe_budget::deadline())
            .await
    }

    async fn fetch_commit_combined_state_with_deadline(
        &self,
        json_body: &str,
        pr_url: &str,
        deadline: tokio::time::Instant,
    ) -> std::result::Result<Option<String>, String> {
        let root: serde_json::Value = serde_json::from_str(json_body.trim()).map_err(|err| err.to_string())?;
        let Some(api_path) = combined_status_path(&root, pr_url) else {
            return Ok(None);
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(crate::probe_budget::PROBE_DEADLINE_EXHAUSTED.to_owned());
        }

        let cached_etag = self
            .commit_status_cache
            .lock()
            .unwrap()
            .get(&api_path)
            .map(|entry| entry.etag.clone());
        let if_none_match = cached_etag.map(|etag| format!("If-None-Match: {etag}"));
        let mut args: Vec<&str> = vec![
            "api",
            &api_path,
            "-i",
            "--jq",
            "{state: .state, total_count: .total_count}",
        ];
        if let Some(header) = if_none_match.as_deref() {
            args.push("-H");
            args.push(header);
        }
        let mut measurement = crate::probe_budget::Measurement::start("probe_combined_status", 1);
        measurement.attempt();
        let _ = crate::probe_budget::CONTEXT.try_with(|c| c.order.lock().unwrap().attempt(pr_url));
        let output = crate::probe_budget::bounded(deadline, self.output(&args)).await?;
        let output = output.map_err(|err| format!("commit-status request failed: {err}"))?;
        measurement.complete();

        let outcome = classify_conditional_output(&output);
        if outcome == ConditionalGetOutcome::Failed {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_rate_limit_error(&stderr) || is_rate_limit_error(&String::from_utf8_lossy(&output.stdout)) {
                record_rate_limit_remaining(0, "rate_limit_rejection");
                let _ = RATE_LIMIT_REJECTED.try_with(|rejected| rejected.set(true));
            }
            return Err(format!("commit-status request failed: {}", stderr.trim()));
        }
        Ok(resolve_and_cache_combined_state(
            &self.commit_status_cache,
            &api_path,
            outcome,
        ))
    }
}

/// Rate-limit rejections, a paused GitHub traffic gate, and a probe
/// deadline that ran out before the REST lookup finished must stop the
/// probe so an empty rollup is not classified as Clean. Any other lookup
/// failure is ignored: the empty-rollup classifier still has
/// mergeability, review, and labels.
pub(crate) fn combined_state_lookup_outcome(
    result: std::result::Result<Option<String>, String>,
) -> std::result::Result<Option<String>, String> {
    match result {
        Ok(state) => Ok(state),
        Err(err) if crate::poll_metrics::is_rate_limit_error(&err) => Err(err),
        Err(err) if crate::probe_budget::is_deadline_error(&err) => Err(err),
        Err(err) if boss_github::is_github_paused_message(&err) => Err(err),
        Err(err) => {
            tracing::debug!(
                error = %err,
                "commit-status lookup failed; continuing without combined state"
            );
            Ok(None)
        }
    }
}

/// Terminal observations and populated rollups are complete without REST.
fn combined_status_path(root: &serde_json::Value, pr_url: &str) -> Option<String> {
    if root.get("state").and_then(|v| v.as_str()) != Some("OPEN")
        || !root.get("statusCheckRollup")?.as_array()?.is_empty()
    {
        return None;
    }
    let head = root.get("headRefOid")?.as_str().filter(|s| !s.is_empty())?;
    let repo = repo_from_pr_url(pr_url)?;
    Some(format!("repos/{repo}/commits/{head}/status"))
}

/// Pure parser for GitHub's `repos/{owner}/{repo}/commits/{sha}/status`
/// response shape (`{state, total_count}`). A commit with zero recorded
/// statuses reports `state:"pending"` even though there is nothing to
/// wait on — keying on `total_count` collapses that case to `None`. The
/// empty-rollup classifier treats absent combined state as `Clean` on the
/// lifecycle `ci` field (repos with no checks). Observation completeness
/// still refuses to settle without CI-role evidence.
pub(crate) fn parse_combined_status_response(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let total_count = v.get("total_count").and_then(|t| t.as_u64()).unwrap_or(0);
    if total_count == 0 {
        return None;
    }
    let state = v.get("state").and_then(|s| s.as_str())?.trim().to_ascii_lowercase();
    if state.is_empty() { None } else { Some(state) }
}

/// Parse the raw JSON document `gh pr view --json …` returns into a
/// [`PrLifecycleProbe`]. Invalid JSON is an error. Missing or incomplete
/// check data never establishes CI success, while observed failures retain
/// the existing fast-fail classification.
///
/// `combined_state` is the optional result from the legacy commit-status
/// REST API (`pending` / `success` / `failure` / `error`). It is only
/// consulted when `statusCheckRollup` is empty — see
/// [`fetch_commit_combined_state_for_empty_rollup`].
pub(crate) fn parse_probe_json(url: &str, body: &str, combined_state: Option<&str>) -> Result<PrLifecycleProbe> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("`gh pr view {url}` returned an empty document"));
    }
    let root: serde_json::Value =
        serde_json::from_str(trimmed).with_context(|| format!("failed to parse `gh pr view {url}` JSON"))?;
    // A force-push can race a batched probe. Never attribute a previous
    // commit's rollup to the newly observed PR head.
    if let Some(ci_head) = root.get("ciHeadOid").and_then(|v| v.as_str())
        && root.get("state").and_then(|v| v.as_str()) == Some("OPEN")
        && root.get("headRefOid").and_then(|v| v.as_str()) != Some(ci_head)
    {
        return Err(anyhow!("CI rollup commit does not match current PR head for {url}"));
    }
    let raw_state = root.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let merged_at = root.get("mergedAt").and_then(|v| v.as_str()).unwrap_or("");
    let mergeable = root.get("mergeable").and_then(|v| v.as_str()).unwrap_or("");
    let merge_state_status = root.get("mergeStateStatus").and_then(|v| v.as_str()).unwrap_or("");
    let base_ref_oid = root
        .get("baseRefOid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let base_branch_tip_oid = root
        .get("baseRefTargetOid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let head_ref_oid = root
        .get("headRefOid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let head_ref_name = root
        .get("headRefName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let base_ref_name = root
        .get("baseRefName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let labels = root
        .get("labels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("name").and_then(|n| n.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let rollup = root
        .get("statusCheckRollup")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    // Per-org reclassification: a status check that GitHub reports as a
    // required CI check but that semantically gates merge on a human
    // approval signal (e.g. LinkedIn's `Owner Approval` / LI-ACL) is
    // partitioned out of the rollup before CI classification and fed
    // into the review-signal axis instead. Outside the configured orgs
    // the partition is a no-op and the rollup is classified normally.
    let owner = owner_from_pr_url(url).unwrap_or("");
    let review_signal_names = review_signal_checks_for_owner(owner);
    let pr_checks = head_checks_from_leaves(&rollup, review_signal_names);
    let (review_signal_leaves, ci_leaves): (Vec<serde_json::Value>, Vec<serde_json::Value>) = rollup
        .into_iter()
        .partition(|leaf| leaf_matches_check_name(leaf, review_signal_names));
    let classified = classify_ci_full(&ci_leaves, combined_state);
    let ci_checks = crate::probe_ci::capture_checks(&root, owner, classified.status.clone());
    // Lifecycle consumers still key off the existing classifier. Observation
    // strictness lives on `ci_checks` (`completeness`, `required_status`,
    // `settled()`), not on this field.
    let ci = classified.status;
    let outstanding_required_checks = classified.outstanding_names;
    // Read from the same post-partition leaf set `classify_ci` sees, so the
    // two readers of the Trunk leaf can never disagree about which leaves
    // were in scope. (The partition above only ever moves per-org review
    // signal checks, never Trunk's.)
    let trunk_queue_check_failure = trunk_queue_check_failure(&ci_leaves);
    let (trunk_queue_check_branch, trunk_queue_details_url) = base_ref_name
        .as_deref()
        .and_then(|branch| trunk_queue_details_for_branch(&ci_leaves, branch))
        .map(|(branch, url)| (Some(branch), Some(url)))
        .unwrap_or((None, None));
    let state = classify_state(raw_state, merged_at, mergeable, ci);
    let review_signal = classify_review_signal(&review_signal_leaves);
    let review_decision = root.get("reviewDecision").and_then(|v| v.as_str()).unwrap_or("");
    let reviews = root
        .get("reviews")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let review = classify_review(review_decision, &reviews, review_signal);
    // `mergeQueueEntry` is non-null when the PR is in GitHub's merge queue.
    // Null, missing, or explicit JSON null → not in queue. When present, pull
    // the sub-state fields (state / position / enqueuedAt) too — the batched
    // GraphQL probe's `PR_PROBE_FIELDS` selection set requests them inline;
    // the single-PR `gh pr view` probe path stamps them separately (see
    // `CommandMergeProbe::probe`) since `mergeQueueEntry` isn't a `--json`
    // field there.
    let merge_queue_entry_node = root.get("mergeQueueEntry").filter(|v| !v.is_null());
    let in_merge_queue = merge_queue_entry_node.is_some();
    let merge_queue_entry_state = merge_queue_entry_node
        .and_then(|v| v.get("state"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let merge_queue_position = merge_queue_entry_node
        .and_then(|v| v.get("position"))
        .and_then(|v| v.as_i64());
    let merge_queue_enqueued_at = merge_queue_entry_node
        .and_then(|v| v.get("enqueuedAt"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    // `autoMergeRequest` is non-null while GitHub auto-merge is armed for
    // this PR (the "Merge When Ready" state before it reaches a merge
    // queue, or on repos with no merge queue at all). Null, missing, or
    // explicit JSON null → auto-merge not requested / already resolved.
    let auto_merge_request_node = root.get("autoMergeRequest").filter(|v| !v.is_null());
    let auto_merge_enabled = auto_merge_request_node.is_some();
    let auto_merge_enabled_at = auto_merge_request_node
        .and_then(|v| v.get("enabledAt"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    // `mergeCommit` is non-null once the PR has merged (null while open, and
    // on the rare merged PR where GitHub omitted the field entirely — the
    // post-merge review trigger falls back to `head_ref_oid` for that case).
    let merge_commit_oid = root
        .get("mergeCommit")
        .filter(|v| !v.is_null())
        .and_then(|v| v.get("oid"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let updated_at = root
        .get("updatedAt")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_draft = root.get("isDraft").and_then(|v| v.as_bool());
    let node_id = root
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(PrLifecycleProbe {
        is_draft,
        node_id,
        url: url.to_owned(),
        state,
        ci_checks: Some(ci_checks),
        base_ref_oid,
        base_branch_tip_oid,
        head_ref_oid,
        head_ref_name,
        base_branch_error: boss_github::require_default_branch(
            base_ref_name.as_deref(),
            root["defaultBranch"].as_str(),
        )
        .err(),
        base_ref_name,
        github_merge_queue_available: None,
        labels,
        review,
        in_merge_queue,
        merge_queue_entry_state,
        merge_queue_position,
        merge_queue_enqueued_at,
        raw_mergeable: mergeable.to_owned(),
        raw_merge_state_status: merge_state_status.to_owned(),
        auto_merge_enabled,
        auto_merge_enabled_at,
        trunk_queue_check_failure,
        trunk_queue_details_url,
        trunk_queue_check_branch,
        merge_commit_oid,
        updated_at,
        outstanding_required_checks,
        pr_checks,
    })
}

#[cfg(test)]
mod head_check_display_tests {
    use super::{append_flat_rollup_nodes, flatten_batched_pr_node, parse_probe_json, rollup_context_end_cursor};
    use crate::tests::{check_run, json_doc};

    #[test]
    fn parse_probe_json_lists_review_signal_and_trunk_on_the_head() {
        let rollup = serde_json::json!([
            check_run("ci/build", "COMPLETED", "SUCCESS"),
            check_run("Owner Approval", "IN_PROGRESS", ""),
            check_run("Trunk Merge Queue (main)", "COMPLETED", "FAILURE"),
        ]);
        let body = json_doc("OPEN", "", "MERGEABLE", "CLEAN", ("base-1", "head-1"), &[], rollup);
        let probe = parse_probe_json("https://github.com/linkedin-multiproduct/mono/pull/1", &body, None).unwrap();
        let names: Vec<&str> = probe.pr_checks.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"ci/build"));
        assert!(names.contains(&"Owner Approval"));
        assert!(names.contains(&"Trunk Merge Queue (main)"));
        match probe.state {
            crate::PrLifecycleState::Open(open) => {
                assert_eq!(open.ci, crate::OpenPrCiStatus::Clean);
            }
            other => panic!("expected Open, got {other:?}"),
        }
    }

    #[test]
    fn parse_probe_json_lists_more_than_thirty_contexts() {
        let rollup: Vec<serde_json::Value> = (0..31)
            .map(|i| check_run(&format!("check-{i:02}"), "COMPLETED", "SUCCESS"))
            .collect();
        let body = json_doc(
            "OPEN",
            "",
            "MERGEABLE",
            "CLEAN",
            ("base-1", "head-1"),
            &[],
            serde_json::Value::Array(rollup),
        );
        let probe = parse_probe_json("https://github.com/example/repo/pull/31", &body, None).unwrap();
        assert_eq!(probe.pr_checks.len(), 31);
    }

    #[test]
    fn remaining_context_pages_append_into_the_flat_rollup() {
        let first: Vec<serde_json::Value> = (0..30)
            .map(|i| check_run(&format!("check-{i:02}"), "COMPLETED", "SUCCESS"))
            .collect();
        let extra = vec![check_run("check-30", "COMPLETED", "SUCCESS")];
        let node = serde_json::json!({
            "state": "OPEN",
            "mergedAt": "",
            "closedAt": "",
            "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN",
            "baseRefOid": "base-1",
            "headRefOid": "head-1",
            "labels": { "nodes": [] },
            "reviews": { "nodes": [] },
            "commits": { "nodes": [{ "commit": {
                "oid": "head-1",
                "statusCheckRollup": { "contexts": {
                    "pageInfo": { "hasNextPage": true, "endCursor": "cursor30" },
                    "nodes": first
                }}
            }}]}
        });
        assert_eq!(rollup_context_end_cursor(&node).as_deref(), Some("cursor30"));
        let mut flat = flatten_batched_pr_node(&node);
        append_flat_rollup_nodes(&mut flat, extra);
        let probe = parse_probe_json("https://github.com/example/repo/pull/32", &flat.to_string(), None).unwrap();
        assert_eq!(probe.pr_checks.len(), 31);
        assert!(probe.pr_checks.iter().any(|c| c.name == "check-30"));
    }
}
