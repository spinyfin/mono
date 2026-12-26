//! CI check-run helpers: provider classification, job-id parsing, and
//! the REST fetchers used by the merge-queue rebounce detector
//! (`/commits/{sha}/check-runs` and the legacy `/commits/{sha}/status`
//! combined-status endpoint that Buildkite still posts to on mono).

use crate::gh_runner::gh_output;

/// Verdict bucket a single check-rollup leaf (`CheckRun` or `StatusContext`)
/// contributes to. Shared by the GraphQL rollup classifier
/// (`classify_rollup_leaf`) and the REST `/commits/{sha}/status`
/// parser ([`parse_commit_statuses_for_failures`]) so the two paths
/// cannot drift on which states count as failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafVerdict {
    /// Terminal success (`SUCCESS`, or `NEUTRAL` / `SKIPPED` for `CheckRun`).
    Pass,
    /// Terminal failure. `conclusion` is the uppercased state or conclusion token
    /// (e.g. `FAILURE` / `ERROR` / `TIMED_OUT`) kept for the worker prompt /
    /// `ci_remediations.failed_checks` JSON — matching the GraphQL
    /// rollup path's spelling.
    Fail { conclusion: String },
    /// Non-terminal (`PENDING` / `EXPECTED` / unknown).
    InFlight,
}

/// Classify a legacy commit-status / `StatusContext` `state` value.
/// Accepts either case; GitHub's REST combined-status endpoint returns
/// lowercase (`failure`) while GraphQL returns uppercase (`FAILURE`).
///
/// Values per GitHub's commit-status API: SUCCESS / FAILURE / ERROR /
/// PENDING / EXPECTED. Only `FAILURE` and `ERROR` are terminal fails.
pub fn classify_status_context_state(state: &str) -> LeafVerdict {
    let upper = state.to_ascii_uppercase();
    match upper.as_str() {
        "SUCCESS" => LeafVerdict::Pass,
        "FAILURE" | "ERROR" => LeafVerdict::Fail { conclusion: upper },
        // PENDING (running), EXPECTED (branch protection lists the
        // context but no run has reported yet), empty, or anything
        // else GitHub may add later → wait for a terminal verdict.
        _ => LeafVerdict::InFlight,
    }
}

/// Closed set of conclusion strings that count as "failure" for the
/// required-check predicate. `ACTION_REQUIRED` is surfaced as a failure
/// because the worker cannot approve manual workflows; `ERROR` is the
/// legacy-commit-status equivalent of `FAILURE`. Case-insensitive. Shared
/// by the merge poller and the progression brief so they cannot drift.
pub fn is_failure_conclusion(c: &str) -> bool {
    matches!(
        c.to_ascii_uppercase().as_str(),
        "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE" | "ACTION_REQUIRED" | "STALE"
    )
}

/// Closed set of conclusion strings that count as "successful enough to
/// ignore" for the required-check predicate. Case-insensitive.
pub fn is_pass_conclusion(c: &str) -> bool {
    matches!(c.to_ascii_uppercase().as_str(), "SUCCESS" | "NEUTRAL" | "SKIPPED")
}

/// Verdict token of one GraphQL rollup leaf: a `CheckRun`'s `conclusion`, or a
/// `StatusContext`'s `state`. `None` when the leaf carries neither.
pub fn leaf_verdict_token(leaf: &serde_json::Value) -> Option<&str> {
    leaf.get("conclusion")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| leaf.get("state").and_then(|v| v.as_str()))
}

/// Classify one GraphQL `statusCheckRollup` leaf — a `CheckRun` or a
/// `StatusContext` — into Pass / Fail / InFlight. This is the single leaf
/// classifier: the merge poller and the progression brief both build on it.
///
/// `StatusContext` leaves (dispatched on `__typename`, or "has `state` but no
/// `conclusion`") carry the verdict in `state`. `CheckRun` leaves use
/// `conclusion`; an empty or missing conclusion, or an unknown one, is
/// in-flight rather than a guessed failure.
pub fn classify_rollup_leaf(leaf: &serde_json::Value) -> LeafVerdict {
    let typename = leaf.get("__typename").and_then(|v| v.as_str()).unwrap_or("");
    let has_status_context_shape = typename.eq_ignore_ascii_case("StatusContext")
        || (leaf.get("state").is_some() && leaf.get("conclusion").is_none());
    if has_status_context_shape {
        let state = leaf.get("state").and_then(|v| v.as_str()).unwrap_or("");
        return classify_status_context_state(state);
    }
    let conclusion = leaf
        .get("conclusion")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    if conclusion.is_empty() {
        LeafVerdict::InFlight
    } else if is_failure_conclusion(&conclusion) {
        LeafVerdict::Fail { conclusion }
    } else {
        // Pass, or an unknown conclusion shape (treated as in-flight rather
        // than misclassified as a failure).
        if is_pass_conclusion(&conclusion) {
            LeafVerdict::Pass
        } else {
            LeafVerdict::InFlight
        }
    }
}

/// True when a `CheckRun` or `StatusContext` leaf is a terminal failure.
pub fn leaf_is_failure(leaf: &serde_json::Value) -> bool {
    matches!(classify_rollup_leaf(leaf), LeafVerdict::Fail { .. })
}

/// True when a `CheckRun` or `StatusContext` leaf is a terminal pass.
pub fn leaf_is_pass(leaf: &serde_json::Value) -> bool {
    matches!(classify_rollup_leaf(leaf), LeafVerdict::Pass)
}

/// Classify a default-branch CI leaf for main-red wait verification and
/// release. PR rollup still treats `NEUTRAL` / `SKIPPED` as pass via
/// [`classify_rollup_leaf`]; those conclusions are not evidence that `main`
/// itself passed the check, so they stay in-flight here and the walker
/// continues to an older completed run.
pub fn classify_main_branch_leaf(leaf: &serde_json::Value) -> LeafVerdict {
    let typename = leaf.get("__typename").and_then(|v| v.as_str()).unwrap_or("");
    let has_status_context_shape = typename.eq_ignore_ascii_case("StatusContext")
        || (leaf.get("state").is_some() && leaf.get("conclusion").is_none());
    if has_status_context_shape {
        let state = leaf.get("state").and_then(|v| v.as_str()).unwrap_or("");
        return classify_status_context_state(state);
    }
    let conclusion = leaf
        .get("conclusion")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    if conclusion.is_empty() {
        LeafVerdict::InFlight
    } else if is_failure_conclusion(&conclusion) {
        LeafVerdict::Fail { conclusion }
    } else if conclusion == "SUCCESS" {
        LeafVerdict::Pass
    } else {
        LeafVerdict::InFlight
    }
}

/// CI provider inferred from a check's `targetUrl` host. The CI-watch
/// `CiLogReader` impls (Buildkite + GitHub Actions) dispatch on this;
/// the `Other` variant captures anything we don't know how to read
/// (status contexts from third-party services like Codecov, Sonar, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiProvider {
    Buildkite,
    GithubActions,
    Other,
}

/// One required check that failed at probe time. Captured pre-spawn so
/// the `ci_remediations.failed_checks` JSON is faithful to what the
/// engine saw and the worker prompt embeds the same data.
///
/// `conclusion` is GitHub's value, lowercased as returned by the REST
/// API (`failure`, `timed_out`, `action_required`, `startup_failure` —
/// see [`parse_check_runs_for_failures`] for why `cancelled`/`stale`
/// are excluded on this merge-queue path). `target_url` points
/// at the provider's job page; `provider` is inferred from its host;
/// `provider_job_id` is parsed from the URL when possible and `None`
/// when the format is unrecognised.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RequiredCheckFailure {
    /// Stable pipeline/step identity when already captured from the provider.
    pub job_key: Option<String>,
    pub name: String,
    pub conclusion: String,
    pub target_url: String,
    pub provider: CiProvider,
    pub provider_job_id: Option<String>,
}

/// A durable changed-test flake record cannot pass on this commit. `error`
/// records are deliberately excluded: they request classification on retry.
pub fn is_failed_flaky_changed_test(name: &str, conclusion: &str) -> bool {
    name.starts_with("flaky-changed-test:") && conclusion.eq_ignore_ascii_case("failure")
}

/// Infer the CI provider from a check's `targetUrl` host.
pub fn provider_for_url(url: &str) -> CiProvider {
    if url.is_empty() {
        return CiProvider::Other;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("buildkite.com") {
        return CiProvider::Buildkite;
    }
    // GitHub Actions URLs look like:
    //   https://github.com/<owner>/<repo>/actions/runs/<run-id>/job/<job-id>
    // (or the older /check-runs/ form). Either format → GHA.
    if lower.contains("github.com") && (lower.contains("/actions/") || lower.contains("/check-runs/")) {
        return CiProvider::GithubActions;
    }
    CiProvider::Other
}

/// Extract the provider's job id from a `targetUrl`. Buildkite job
/// ids ride in the URL fragment (`…/builds/<n>#<job-uuid>`); GitHub
/// Actions job ids are the last path segment after `/job/`. Returns
/// `None` for URLs that don't match either pattern — the worker
/// prompt then shows the raw URL and the worker shells out manually.
///
/// This is the single canonical implementation — `ci_log_reader`'s
/// `parse_buildkite_job_id`/`parse_gha_job_id` delegate here rather than
/// duplicating the logic, so the empty-id guard and fragment stripping
/// below can't drift between the two call sites again.
pub fn parse_provider_job_id(provider: CiProvider, url: &str) -> Option<String> {
    match provider {
        CiProvider::Buildkite => {
            let (_, frag) = url.split_once('#')?;
            if frag.is_empty() { None } else { Some(frag.to_owned()) }
        }
        CiProvider::GithubActions => {
            // …/actions/runs/<run-id>/job/<job-id>[?…][#…]
            let stripped = url.split('?').next().unwrap_or(url);
            let stripped = stripped.split('#').next().unwrap_or(stripped);
            let (_, tail) = stripped.rsplit_once("/job/")?;
            let id = tail.trim_end_matches('/');
            if id.is_empty() { None } else { Some(id.to_owned()) }
        }
        CiProvider::Other => None,
    }
}

/// Fetch the failing CI checks for a specific commit SHA via the GitHub
/// REST API. Used for merge-queue rebounce detection where the failing SHA is
/// the synthetic merge commit (`before_commit_sha`) assembled by the queue on
/// a `gh-readonly-queue/*` branch — not the PR head.
///
/// Reads **both** surfaces GitHub exposes for a commit's CI:
///   - `/commits/{sha}/check-runs` — modern check runs (GitHub Actions,
///     most CI integrations).
///   - `/commits/{sha}/status` — legacy commit statuses (Buildkite on
///     mono still posts only these; check-runs returns `total_count: 0`
///     for every mono merge-queue synthetic commit).
///
/// Status-context failures are classified with
/// [`classify_status_context_state`] — the same mapping the GraphQL
/// rollup path uses in `merge_poller::normalize_leaf` — so the two
/// "did CI fail" answers cannot drift apart.
///
/// `owner_repo` must be in `"owner/repo"` form (e.g. `"spinyfin/mono"`).
///
/// Returns failing checks as `RequiredCheckFailure` records so the
/// `ci_remediations.failed_checks` JSON can carry the build URL, job id,
/// and provider — the same data the CI-fix revision directive shows the
/// worker for per-branch failures. Best-effort: any network or parse error
/// on either endpoint contributes nothing from that surface; an empty
/// combined result is still a valid return so the caller can fall back to
/// a generic directive.
pub async fn fetch_failing_checks_for_commit(owner_repo: &str, commit_sha: &str) -> Vec<RequiredCheckFailure> {
    let mut failures = fetch_failing_check_runs(owner_repo, commit_sha).await;
    let status_failures = fetch_failing_commit_statuses(owner_repo, commit_sha).await;
    // Prefer check-run rows when both surfaces name the same check
    // (dedup by name, first wins). Check runs typically carry richer
    // job-id fragments; status contexts are the Buildkite-only fallback.
    for failure in status_failures {
        if !failures.iter().any(|f| f.name == failure.name) {
            failures.push(failure);
        }
    }
    failures
}

async fn fetch_failing_check_runs(owner_repo: &str, commit_sha: &str) -> Vec<RequiredCheckFailure> {
    let api_path = format!("repos/{owner_repo}/commits/{commit_sha}/check-runs");
    let output = gh_output(&["api", &api_path]).await;
    let output = match output {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            tracing::debug!(
                commit_sha,
                stderr = %String::from_utf8_lossy(&o.stderr),
                "github: gh api check-runs failed for merge-queue commit",
            );
            return Vec::new();
        }
        Err(err) => {
            tracing::debug!(?err, commit_sha, "github: failed to spawn gh for check-runs",);
            return Vec::new();
        }
    };
    parse_check_runs_for_failures(&output.stdout)
}

async fn fetch_failing_commit_statuses(owner_repo: &str, commit_sha: &str) -> Vec<RequiredCheckFailure> {
    let api_path = format!("repos/{owner_repo}/commits/{commit_sha}/status");
    let output = gh_output(&["api", &api_path]).await;
    let output = match output {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            tracing::debug!(
                commit_sha,
                stderr = %String::from_utf8_lossy(&o.stderr),
                "github: gh api commit status failed for merge-queue commit",
            );
            return Vec::new();
        }
        Err(err) => {
            tracing::debug!(?err, commit_sha, "github: failed to spawn gh for commit status",);
            return Vec::new();
        }
    };
    parse_commit_statuses_for_failures(&output.stdout)
}

/// Pure parser for the GitHub REST `/commits/{sha}/check-runs` response body.
/// Returns `RequiredCheckFailure` records for every completed check with a
/// failure-class conclusion. Extracted as a pure function for unit-testing
/// without a live `gh` call.
///
/// GitHub REST check-run conclusions: `success`, `failure`, `neutral`,
/// `cancelled`, `timed_out`, `action_required`, `skipped`, `stale`.
/// Buildkite also emits `startup_failure` (a Buildkite-specific value that
/// appears in the field even though it isn't in the GitHub schema).
pub fn parse_check_runs_for_failures(body: &[u8]) -> Vec<RequiredCheckFailure> {
    let body: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let runs = match body["check_runs"].as_array() {
        Some(arr) => arr,
        None => return Vec::new(),
    };
    let mut failures = Vec::new();
    for run in runs {
        if run["status"].as_str() != Some("completed") {
            continue;
        }
        let conclusion = match run["conclusion"].as_str() {
            Some(c) => c,
            None => continue,
        };
        // `cancelled` is deliberately excluded here (unlike
        // [`is_failure_conclusion`], which treats `CANCELLED` and `STALE` as
        // failures): the merge queue cancels sibling checks on dequeue, so
        // counting a cancellation as a "required check failure" on this
        // rebounce-detection path would misreport queue churn as a real CI
        // failure. `stale` is excluded for the same reason — GitHub marks a
        // check `stale` when a newer commit supersedes it mid-run.
        if !matches!(
            conclusion,
            "failure" | "timed_out" | "action_required" | "startup_failure"
        ) {
            continue;
        }
        let name = run["name"].as_str().unwrap_or_default().to_owned();
        // `details_url` points to the CI provider's build page (Buildkite
        // URL, GHA run URL, etc.) — the equivalent of GraphQL `targetUrl`.
        // Fall back to `html_url` (the GitHub check page) when absent.
        let target_url = run["details_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| run["html_url"].as_str())
            .unwrap_or_default()
            .to_owned();
        let provider = provider_for_url(&target_url);
        let provider_job_id = parse_provider_job_id(provider, &target_url);
        failures.push(RequiredCheckFailure {
            job_key: None,
            name,
            conclusion: conclusion.to_owned(),
            target_url,
            provider,
            provider_job_id,
        });
    }
    failures
}

/// Pure parser for the GitHub REST `/commits/{sha}/status` (combined
/// status) response body. Returns `RequiredCheckFailure` records for
/// every status context whose `state` is a terminal failure per
/// [`classify_status_context_state`].
///
/// This is the surface Buildkite posts on mono — check-runs are empty
/// for merge-queue synthetic commits, so without this parser every
/// mono queue ejection looks like "no failing checks". Field names
/// match the REST combined-status schema (`context`, `state`,
/// `target_url`); the GraphQL rollup path uses camelCase
/// (`targetUrl`) but the same state vocabulary.
pub fn parse_commit_statuses_for_failures(body: &[u8]) -> Vec<RequiredCheckFailure> {
    let body: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let statuses = match body["statuses"].as_array() {
        Some(arr) => arr,
        None => return Vec::new(),
    };
    let mut failures = Vec::new();
    for status in statuses {
        let state = status["state"].as_str().unwrap_or("");
        let conclusion = match classify_status_context_state(state) {
            LeafVerdict::Fail { conclusion } => conclusion,
            LeafVerdict::Pass | LeafVerdict::InFlight => continue,
        };
        let name = status["context"].as_str().unwrap_or_default().to_owned();
        if name.is_empty() {
            continue;
        }
        let target_url = status["target_url"].as_str().unwrap_or_default().to_owned();
        let provider = provider_for_url(&target_url);
        let provider_job_id = parse_provider_job_id(provider, &target_url);
        failures.push(RequiredCheckFailure {
            job_key: None,
            name,
            conclusion,
            target_url,
            provider,
            provider_job_id,
        });
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conclusion_predicates_partition_closed_sets() {
        let failures = [
            "FAILURE",
            "ERROR",
            "TIMED_OUT",
            "CANCELLED",
            "STARTUP_FAILURE",
            "ACTION_REQUIRED",
            "STALE",
        ];
        for c in failures {
            assert!(is_failure_conclusion(c), "{c} should be a failure");
            assert!(!is_pass_conclusion(c), "{c} must not also be a pass");
            assert!(is_failure_conclusion(&c.to_ascii_lowercase()));
        }
        for c in ["SUCCESS", "NEUTRAL", "SKIPPED"] {
            assert!(is_pass_conclusion(c), "{c} should be a pass");
            assert!(!is_failure_conclusion(c), "{c} must not also be a failure");
            assert!(is_pass_conclusion(&c.to_ascii_lowercase()));
        }
        for unknown in ["", "WAT", "in_progress", "queued"] {
            assert!(!is_failure_conclusion(unknown), "{unknown:?} must not be a failure");
            assert!(!is_pass_conclusion(unknown), "{unknown:?} must not be a pass");
        }
    }

    #[test]
    fn leaf_helpers_cover_check_runs_and_status_contexts() {
        let run_fail = serde_json::json!({"name": "a", "conclusion": "TIMED_OUT"});
        let run_pass = serde_json::json!({"name": "a", "conclusion": "SUCCESS"});
        let ctx_fail = serde_json::json!({"context": "b", "state": "ERROR"});
        let ctx_pass = serde_json::json!({"context": "b", "state": "SUCCESS"});
        let ctx_pending = serde_json::json!({"context": "b", "state": "PENDING"});
        let empty_run = serde_json::json!({"name": "a", "conclusion": ""});
        assert!(leaf_is_failure(&run_fail) && !leaf_is_pass(&run_fail));
        assert!(leaf_is_pass(&run_pass) && !leaf_is_failure(&run_pass));
        assert!(leaf_is_failure(&ctx_fail) && !leaf_is_pass(&ctx_fail));
        assert!(leaf_is_pass(&ctx_pass) && !leaf_is_failure(&ctx_pass));
        assert!(!leaf_is_failure(&ctx_pending) && !leaf_is_pass(&ctx_pending));
        assert!(!leaf_is_failure(&empty_run) && !leaf_is_pass(&empty_run));
        assert_eq!(leaf_verdict_token(&ctx_fail), Some("ERROR"));
        assert_eq!(leaf_verdict_token(&empty_run), None);
        let null_run = serde_json::json!({"__typename": "CheckRun", "status": "COMPLETED", "conclusion": null});
        assert_eq!(classify_rollup_leaf(&null_run), LeafVerdict::InFlight);
        assert_eq!(classify_rollup_leaf(&empty_run), LeafVerdict::InFlight);
        let typed_ctx = serde_json::json!({"__typename": "StatusContext", "state": "FAILURE"});
        assert_eq!(
            classify_rollup_leaf(&typed_ctx),
            LeafVerdict::Fail {
                conclusion: "FAILURE".into()
            }
        );
    }

    #[test]
    fn parse_check_runs_for_failures_returns_failing_entries() {
        let body = br#"{
            "check_runs": [
                {
                    "name": "ci/build",
                    "status": "completed",
                    "conclusion": "failure",
                    "details_url": "https://buildkite.com/org/mono/builds/1666#job-abc",
                    "html_url": "https://github.com/org/repo/runs/123"
                },
                {
                    "name": "ci/lint",
                    "status": "completed",
                    "conclusion": "success",
                    "details_url": "https://buildkite.com/org/mono/builds/1666#job-xyz",
                    "html_url": "https://github.com/org/repo/runs/124"
                },
                {
                    "name": "ci/deploy",
                    "status": "in_progress",
                    "conclusion": null,
                    "details_url": "https://buildkite.com/org/mono/builds/1667",
                    "html_url": "https://github.com/org/repo/runs/125"
                }
            ]
        }"#;
        let failures = parse_check_runs_for_failures(body);
        assert_eq!(failures.len(), 1, "only the failed completed check");
        assert_eq!(failures[0].name, "ci/build");
        assert_eq!(failures[0].conclusion, "failure");
        assert_eq!(
            failures[0].target_url,
            "https://buildkite.com/org/mono/builds/1666#job-abc"
        );
        assert_eq!(failures[0].provider, CiProvider::Buildkite);
        assert_eq!(failures[0].provider_job_id.as_deref(), Some("job-abc"));
    }

    #[test]
    fn parse_check_runs_for_failures_timed_out_and_action_required() {
        let body = br#"{
            "check_runs": [
                {
                    "name": "slow-check",
                    "status": "completed",
                    "conclusion": "timed_out",
                    "details_url": "https://buildkite.com/org/p/builds/42",
                    "html_url": ""
                },
                {
                    "name": "manual-check",
                    "status": "completed",
                    "conclusion": "action_required",
                    "details_url": "https://github.com/org/repo/actions/runs/99/job/7",
                    "html_url": ""
                }
            ]
        }"#;
        let failures = parse_check_runs_for_failures(body);
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].name, "slow-check");
        assert_eq!(failures[1].name, "manual-check");
        assert_eq!(failures[1].provider, CiProvider::GithubActions);
    }

    #[test]
    fn parse_check_runs_for_failures_falls_back_to_html_url_when_details_url_empty() {
        let body = br#"{
            "check_runs": [
                {
                    "name": "check",
                    "status": "completed",
                    "conclusion": "failure",
                    "details_url": "",
                    "html_url": "https://github.com/org/repo/runs/42"
                }
            ]
        }"#;
        let failures = parse_check_runs_for_failures(body);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].target_url, "https://github.com/org/repo/runs/42");
    }

    #[test]
    fn parse_check_runs_for_failures_empty_on_malformed_json() {
        assert!(parse_check_runs_for_failures(b"not json").is_empty());
        assert!(parse_check_runs_for_failures(b"{}").is_empty());
    }

    /// `provider_for_url` infers the CI provider purely from the host /
    /// path of the check's `targetUrl`. Buildkite is host-only; GitHub
    /// Actions additionally requires an `/actions/` or `/check-runs/`
    /// segment; everything else (including a bare github.com URL and the
    /// empty string) is `Other`. Matching is case-insensitive.
    #[test]
    fn provider_for_url_classifies_hosts() {
        use super::CiProvider::*;
        let cases: &[(&str, super::CiProvider)] = &[
            // Buildkite — host match is sufficient.
            ("https://buildkite.com/acme/mono/builds/42", Buildkite),
            ("https://buildkite.com/acme/mono/builds/42#01h-job-uuid", Buildkite),
            // GitHub Actions — github.com host PLUS an /actions/ or
            // /check-runs/ segment.
            (
                "https://github.com/anthropic/mono/actions/runs/123/job/456",
                GithubActions,
            ),
            ("https://github.com/anthropic/mono/check-runs/789", GithubActions),
            // Bare github.com without either segment → Other (e.g. a PR
            // or status URL we can't read logs from).
            ("https://github.com/anthropic/mono/pull/7", Other),
            // Empty string and unrelated third-party hosts → Other.
            ("", Other),
            ("https://app.codecov.io/gh/anthropic/mono", Other),
            ("https://sonarcloud.io/dashboard?id=mono", Other),
            // Case-insensitivity: an upper/mixed-case host still matches.
            ("HTTPS://BuildKite.COM/Acme/Mono/Builds/42", Buildkite),
            ("https://GITHUB.com/anthropic/mono/ACTIONS/runs/1/job/2", GithubActions),
        ];
        for (url, expected) in cases {
            assert_eq!(super::provider_for_url(url), *expected, "provider_for_url({url:?})",);
        }
    }

    /// Status-context state classification is the single spelling of
    /// "did this legacy commit status fail" shared with
    /// `merge_poller::normalize_leaf`. FAILURE and ERROR terminal-fail;
    /// SUCCESS passes; everything else waits.
    #[test]
    fn classify_status_context_state_matches_rollup_rules() {
        assert_eq!(classify_status_context_state("SUCCESS"), LeafVerdict::Pass);
        assert_eq!(classify_status_context_state("success"), LeafVerdict::Pass);
        assert_eq!(
            classify_status_context_state("FAILURE"),
            LeafVerdict::Fail {
                conclusion: "FAILURE".into()
            }
        );
        // REST combined-status returns lowercase; conclusion is uppercased
        // to match the GraphQL rollup path's spelling.
        assert_eq!(
            classify_status_context_state("failure"),
            LeafVerdict::Fail {
                conclusion: "FAILURE".into()
            }
        );
        assert_eq!(
            classify_status_context_state("error"),
            LeafVerdict::Fail {
                conclusion: "ERROR".into()
            }
        );
        assert_eq!(classify_status_context_state("PENDING"), LeafVerdict::InFlight);
        assert_eq!(classify_status_context_state("EXPECTED"), LeafVerdict::InFlight);
        assert_eq!(classify_status_context_state(""), LeafVerdict::InFlight);
    }

    /// Regression (mono merge-queue ejections): Buildkite posts legacy
    /// commit statuses, not check runs. A queue-ejected commit whose CI
    /// is reported only via `/commits/{sha}/status` must still surface
    /// as failing checks — otherwise the rebounce detector refuses to
    /// flip the row (empty `failures` guard).
    #[test]
    fn parse_commit_statuses_for_failures_returns_failing_contexts() {
        let body = br#"{
            "state": "failure",
            "total_count": 3,
            "statuses": [
                {
                    "context": "buildkite/mono/checks",
                    "state": "failure",
                    "target_url": "https://buildkite.com/spinyfin/mono/builds/42#job-abc"
                },
                {
                    "context": "buildkite/mono/bazel-build-test",
                    "state": "failure",
                    "target_url": "https://buildkite.com/spinyfin/mono/builds/42#job-def"
                },
                {
                    "context": "buildkite/mono/lint",
                    "state": "success",
                    "target_url": "https://buildkite.com/spinyfin/mono/builds/42#job-ghi"
                },
                {
                    "context": "codecov/project",
                    "state": "pending",
                    "target_url": "https://codecov.io/gh/spinyfin/mono"
                }
            ]
        }"#;
        let failures = parse_commit_statuses_for_failures(body);
        assert_eq!(failures.len(), 2, "only terminal-fail statuses");
        assert_eq!(failures[0].name, "buildkite/mono/checks");
        assert_eq!(failures[0].conclusion, "FAILURE");
        assert_eq!(
            failures[0].target_url,
            "https://buildkite.com/spinyfin/mono/builds/42#job-abc"
        );
        assert_eq!(failures[0].provider, CiProvider::Buildkite);
        assert_eq!(failures[0].provider_job_id.as_deref(), Some("job-abc"));
        assert_eq!(failures[1].name, "buildkite/mono/bazel-build-test");
        assert_eq!(failures[1].conclusion, "FAILURE");
    }

    #[test]
    fn parse_commit_statuses_for_failures_treats_error_as_failure() {
        let body = br#"{
            "state": "failure",
            "statuses": [
                {
                    "context": "ci/crash",
                    "state": "error",
                    "target_url": "https://buildkite.com/org/p/builds/1"
                }
            ]
        }"#;
        let failures = parse_commit_statuses_for_failures(body);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].conclusion, "ERROR");
    }

    #[test]
    fn parse_commit_statuses_for_failures_empty_on_malformed_or_green() {
        assert!(parse_commit_statuses_for_failures(b"not json").is_empty());
        assert!(parse_commit_statuses_for_failures(b"{}").is_empty());
        let green = br#"{
            "state": "success",
            "statuses": [
                {"context": "ci", "state": "success", "target_url": ""}
            ]
        }"#;
        assert!(parse_commit_statuses_for_failures(green).is_empty());
    }

    /// `parse_provider_job_id` extracts the provider-native job id from the
    /// `targetUrl`. Buildkite ids ride in the URL fragment (after `#`);
    /// GitHub Actions ids are the last path segment after `/job/` (with any
    /// `?query` stripped and a trailing `/` trimmed). Anything that doesn't
    /// match — or `CiProvider::Other` — yields `None`.
    #[test]
    fn parse_provider_job_id_extracts_or_none() {
        use super::CiProvider::*;
        // Buildkite: fragment after '#'.
        assert_eq!(
            super::parse_provider_job_id(Buildkite, "https://buildkite.com/acme/mono/builds/123#job-uuid",),
            Some("job-uuid".to_owned()),
        );
        // Buildkite with no fragment → None.
        assert_eq!(
            super::parse_provider_job_id(Buildkite, "https://buildkite.com/acme/mono/builds/123"),
            None,
        );
        // Buildkite with an empty fragment (trailing '#' and nothing after)
        // → None, not `Some("")`. A `Some("")` job id would satisfy
        // `provider_job_id.is_some()` in `ci_watch::fetch_and_store_log_excerpt`
        // and get picked over a sibling check with a real job id.
        assert_eq!(
            super::parse_provider_job_id(Buildkite, "https://buildkite.com/acme/mono/builds/42#"),
            None,
        );
        // GitHub Actions: last segment after '/job/'.
        assert_eq!(
            super::parse_provider_job_id(
                GithubActions,
                "https://github.com/anthropic/mono/actions/runs/12345/job/67890",
            ),
            Some("67890".to_owned()),
        );
        // GitHub Actions: '?query' is stripped before extracting.
        assert_eq!(
            super::parse_provider_job_id(
                GithubActions,
                "https://github.com/anthropic/mono/actions/runs/12345/job/67890?check_suite_focus=true",
            ),
            Some("67890".to_owned()),
        );
        // GitHub Actions: trailing '/' is trimmed.
        assert_eq!(
            super::parse_provider_job_id(
                GithubActions,
                "https://github.com/anthropic/mono/actions/runs/12345/job/67890/",
            ),
            Some("67890".to_owned()),
        );
        // GitHub Actions URL with no '/job/' segment → None.
        assert_eq!(
            super::parse_provider_job_id(GithubActions, "https://github.com/anthropic/mono/actions/runs/12345",),
            None,
        );
        // GitHub Actions: a '#step:' fragment (routinely present on job
        // URLs) is stripped, not appended to the id.
        assert_eq!(
            super::parse_provider_job_id(
                GithubActions,
                "https://github.com/anthropic/mono/actions/runs/12345/job/67890#step:5:1",
            ),
            Some("67890".to_owned()),
        );
        // GitHub Actions: an empty id after '/job/' → None.
        assert_eq!(
            super::parse_provider_job_id(
                GithubActions,
                "https://github.com/anthropic/mono/actions/runs/12345/job/",
            ),
            None,
        );
        // CiProvider::Other never parses a job id, regardless of the URL.
        assert_eq!(
            super::parse_provider_job_id(Other, "https://buildkite.com/acme/mono/builds/1#x"),
            None,
        );
        assert_eq!(super::parse_provider_job_id(Other, ""), None);
    }

    #[test]
    fn parse_main_check_history_classifies_failing_passing_retry_and_unobserved() {
        let payload = serde_json::json!({
            "data": {
                "repository": {
                    "defaultBranchRef": {
                        "name": "main",
                        "target": {
                            "history": {
                                "nodes": [
                                    {
                                        "oid": "2222222222222222222222222222222222222222",
                                        "statusCheckRollup": {
                                            "contexts": {
                                                "nodes": [
                                                    {
                                                        "__typename": "CheckRun",
                                                        "name": "bazel-build-test",
                                                        "conclusion": null,
                                                        "completedAt": null,
                                                        "detailsUrl": "https://buildkite.com/acme/mono/builds/201"
                                                    },
                                                    {
                                                        "__typename": "CheckRun",
                                                        "name": "retry-check",
                                                        "conclusion": "FAILURE",
                                                        "completedAt": "2026-12-14T01:00:00Z",
                                                        "detailsUrl": "https://buildkite.com/acme/mono/builds/200"
                                                    },
                                                    {
                                                        "__typename": "CheckRun",
                                                        "name": "retry-check",
                                                        "conclusion": "SUCCESS",
                                                        "completedAt": "2026-12-14T01:10:00Z",
                                                        "detailsUrl": "https://buildkite.com/acme/mono/builds/202"
                                                    }
                                                ]
                                            }
                                        }
                                    },
                                    {
                                        "oid": "1111111111111111111111111111111111111111",
                                        "statusCheckRollup": {
                                            "contexts": {
                                                "nodes": [
                                                    {
                                                        "__typename": "StatusContext",
                                                        "context": "bazel-build-test",
                                                        "state": "FAILURE",
                                                        "createdAt": "2026-12-14T00:30:00Z",
                                                        "targetUrl": "https://buildkite.com/acme/mono/builds/199"
                                                    }
                                                ]
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        });
        let snapshot = super::parse_main_check_history(&payload).expect("parses");
        assert_eq!(snapshot.default_branch, "main");
        // Tip has in-flight bazel-build-test, so status falls back to latest completed (failing on 1111...).
        assert_eq!(
            snapshot.status_for_check("bazel-build-test"),
            super::MainCheckStatus::Failing {
                commit_sha: "1111111111111111111111111111111111111111".to_owned(),
                build_url: Some("https://buildkite.com/acme/mono/builds/199".to_owned()),
                conclusion: Some("FAILURE".to_owned()),
            }
        );
        // Same-commit retry with later SUCCESS timestamp resolves to Passing.
        assert_eq!(
            snapshot.status_for_check("retry-check"),
            super::MainCheckStatus::Passing {
                commit_sha: "2222222222222222222222222222222222222222".to_owned(),
                build_url: Some("https://buildkite.com/acme/mono/builds/202".to_owned()),
            }
        );
        assert!(snapshot.check_passed_on_commit("22222222", "retry-check"));
        assert!(!snapshot.check_passed_on_commit("11111111", "bazel-build-test"));
        assert_eq!(
            snapshot.status_for_check("missing-check"),
            super::MainCheckStatus::Unobserved
        );
    }

    fn leaf(name: &str, verdict: LeafVerdict, ts: &str, url: &str) -> MainCommitCheckLeaf {
        MainCommitCheckLeaf {
            name: name.to_owned(),
            verdict,
            timestamp: Some(ts.to_owned()),
            url: Some(url.to_owned()),
        }
    }

    #[test]
    fn passing_older_commit_does_not_release_an_in_flight_failing_tip() {
        let snapshot = MainCheckSnapshot {
            default_branch: "main".to_owned(),
            commits: vec![
                MainCommitChecks {
                    oid: "m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2".to_owned(),
                    checks: vec![leaf(
                        "bazel-build-test",
                        LeafVerdict::InFlight,
                        "2026-12-14T02:00:00Z",
                        "https://buildkite.com/acme/mono/builds/2",
                    )],
                    contexts_truncated: false,
                },
                MainCommitChecks {
                    oid: "m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1".to_owned(),
                    checks: vec![leaf(
                        "bazel-build-test",
                        LeafVerdict::Pass,
                        "2026-12-14T01:00:00Z",
                        "https://buildkite.com/acme/mono/builds/1",
                    )],
                    contexts_truncated: false,
                },
            ],
        };
        assert_eq!(
            snapshot.status_for_check_since("bazel-build-test", Some("m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2m2")),
            MainCheckStatus::Unobserved
        );
        assert_eq!(
            snapshot.status_for_check("bazel-build-test"),
            MainCheckStatus::Passing {
                commit_sha: "m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1m1".to_owned(),
                build_url: Some("https://buildkite.com/acme/mono/builds/1".to_owned()),
            }
        );
    }

    #[test]
    fn skipped_and_neutral_are_not_main_branch_passes() {
        let skipped = serde_json::json!({"__typename": "CheckRun", "name": "a", "conclusion": "SKIPPED"});
        let neutral = serde_json::json!({"__typename": "CheckRun", "name": "a", "conclusion": "NEUTRAL"});
        let success = serde_json::json!({"__typename": "CheckRun", "name": "a", "conclusion": "SUCCESS"});
        assert_eq!(classify_main_branch_leaf(&skipped), LeafVerdict::InFlight);
        assert_eq!(classify_main_branch_leaf(&neutral), LeafVerdict::InFlight);
        assert_eq!(classify_main_branch_leaf(&success), LeafVerdict::Pass);
        assert_eq!(classify_rollup_leaf(&skipped), LeafVerdict::Pass);
        assert_eq!(classify_rollup_leaf(&neutral), LeafVerdict::Pass);

        let snapshot = parse_main_check_history(&serde_json::json!({
            "data": {
                "repository": {
                    "defaultBranchRef": {
                        "name": "main",
                        "target": {
                            "history": {
                                "nodes": [
                                    {
                                        "oid": "n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2",
                                        "statusCheckRollup": {
                                            "contexts": {
                                                "pageInfo": {"hasNextPage": false},
                                                "nodes": [{
                                                    "__typename": "CheckRun",
                                                    "name": "bazel-build-test",
                                                    "conclusion": "SKIPPED",
                                                    "completedAt": "2026-12-14T02:00:00Z",
                                                    "detailsUrl": "https://example.test/skip"
                                                }]
                                            }
                                        }
                                    },
                                    {
                                        "oid": "n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1",
                                        "statusCheckRollup": {
                                            "contexts": {
                                                "pageInfo": {"hasNextPage": false},
                                                "nodes": [{
                                                    "__typename": "CheckRun",
                                                    "name": "bazel-build-test",
                                                    "conclusion": "SUCCESS",
                                                    "completedAt": "2026-12-14T01:00:00Z",
                                                    "detailsUrl": "https://example.test/pass"
                                                }]
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        }))
        .expect("parses");
        assert_eq!(
            snapshot.status_for_check_since("bazel-build-test", Some("n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2n2")),
            MainCheckStatus::Unobserved
        );
        assert_eq!(
            snapshot.status_for_check("bazel-build-test"),
            MainCheckStatus::Passing {
                commit_sha: "n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1".to_owned(),
                build_url: Some("https://example.test/pass".to_owned()),
            }
        );
    }

    #[test]
    fn truncated_context_page_does_not_treat_a_missing_check_as_absent() {
        let snapshot = parse_main_check_history(&serde_json::json!({
            "data": {
                "repository": {
                    "defaultBranchRef": {
                        "name": "main",
                        "target": {
                            "history": {
                                "nodes": [
                                    {
                                        "oid": "t2t2t2t2t2t2t2t2t2t2t2t2t2t2t2t2t2t2t2t2",
                                        "statusCheckRollup": {
                                            "contexts": {
                                                "pageInfo": {"hasNextPage": true},
                                                "nodes": [{
                                                    "__typename": "CheckRun",
                                                    "name": "unrelated-check",
                                                    "conclusion": "SUCCESS",
                                                    "completedAt": "2026-12-14T02:00:00Z",
                                                    "detailsUrl": "https://example.test/other"
                                                }]
                                            }
                                        }
                                    },
                                    {
                                        "oid": "t1t1t1t1t1t1t1t1t1t1t1t1t1t1t1t1t1t1t1t1",
                                        "statusCheckRollup": {
                                            "contexts": {
                                                "pageInfo": {"hasNextPage": false},
                                                "nodes": [{
                                                    "__typename": "CheckRun",
                                                    "name": "bazel-build-test",
                                                    "conclusion": "SUCCESS",
                                                    "completedAt": "2026-12-14T01:00:00Z",
                                                    "detailsUrl": "https://example.test/pass"
                                                }]
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        }))
        .expect("parses");
        assert!(snapshot.commits[0].contexts_truncated);
        assert_eq!(
            snapshot.status_for_check("bazel-build-test"),
            MainCheckStatus::Unobserved
        );
    }
}

/// Latest completed status for a single check on the repository's default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MainCheckStatus {
    /// Latest completed run for the check on the default branch failed.
    Failing {
        commit_sha: String,
        build_url: Option<String>,
        conclusion: Option<String>,
    },
    /// Latest completed run for the check on the default branch passed.
    Passing {
        commit_sha: String,
        build_url: Option<String>,
    },
    /// No completed run for the check was observed in recent default-branch history.
    Unobserved,
}

/// Single check-run or commit-status leaf observed on one default-branch commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainCommitCheckLeaf {
    pub name: String,
    pub verdict: LeafVerdict,
    pub timestamp: Option<String>,
    pub url: Option<String>,
}

/// Check rollup leaves observed on one default-branch commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainCommitChecks {
    pub oid: String,
    pub checks: Vec<MainCommitCheckLeaf>,
    /// True when GitHub's first-100 context page did not include every
    /// check on this commit. A waited-on check missing from that page
    /// must stay unknown rather than being treated as absent.
    pub contexts_truncated: bool,
}

/// Recent default-branch check history, ordered newest commit first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainCheckSnapshot {
    pub default_branch: String,
    pub commits: Vec<MainCommitChecks>,
}

impl MainCheckSnapshot {
    /// Latest completed verdict for `check_name` walking newest commits first.
    /// In-flight, skipped, and neutral runs on newer commits are skipped in
    /// favour of the latest completed success or failure; multiple runs on the
    /// same commit pick the latest timestamp (preferring `Pass` on tie so green
    /// retries win).
    pub fn status_for_check(&self, check_name: &str) -> MainCheckStatus {
        self.status_for_check_since(check_name, None)
    }

    /// Like [`Self::status_for_check`], but a `Passing` result is only returned
    /// when the passing commit is newer than, or is a successful rebuild of,
    /// `failing_main_sha` in `commits` order (newest first).
    ///
    /// When `failing_main_sha` is present in the sampled window, older commits
    /// are ignored so an in-flight rebuild of the failing tip cannot release a
    /// wait on the strength of an earlier green commit. When the failing SHA
    /// is not in the window, any completed verdict in the sampled (newer)
    /// history is used.
    pub fn status_for_check_since(&self, check_name: &str, failing_main_sha: Option<&str>) -> MainCheckStatus {
        let needle = check_name.trim();
        if needle.is_empty() {
            return MainCheckStatus::Unobserved;
        }
        let failing_idx = failing_main_sha
            .map(str::trim)
            .filter(|sha| sha.len() >= 7)
            .and_then(|sha| self.commits.iter().position(|commit| oid_matches(&commit.oid, sha)));
        for (idx, commit) in self.commits.iter().enumerate() {
            if failing_idx.is_some_and(|failing| idx > failing) {
                break;
            }
            if let Some(leaf) = latest_terminal_leaf(&commit.checks, needle) {
                return match &leaf.verdict {
                    LeafVerdict::Pass => MainCheckStatus::Passing {
                        commit_sha: commit.oid.clone(),
                        build_url: leaf.url.clone(),
                    },
                    LeafVerdict::Fail { conclusion } => MainCheckStatus::Failing {
                        commit_sha: commit.oid.clone(),
                        build_url: leaf.url.clone(),
                        conclusion: Some(conclusion.clone()),
                    },
                    LeafVerdict::InFlight => continue,
                };
            }
            if commit.contexts_truncated {
                return MainCheckStatus::Unobserved;
            }
        }
        MainCheckStatus::Unobserved
    }

    /// True if `commit_sha` (full or >= 7 char prefix) appears in the sampled
    /// default-branch history and its latest terminal verdict for `check_name`
    /// is `Pass`.
    pub fn check_passed_on_commit(&self, commit_sha: &str, check_name: &str) -> bool {
        let claimed = commit_sha.trim().to_ascii_lowercase();
        let needle = check_name.trim();
        if claimed.len() < 7 || needle.is_empty() {
            return false;
        }
        self.commits.iter().any(|commit| {
            oid_matches(&commit.oid, &claimed)
                && matches!(
                    latest_terminal_leaf(&commit.checks, needle).map(|leaf| &leaf.verdict),
                    Some(LeafVerdict::Pass)
                )
        })
    }
}

fn oid_matches(oid: &str, claimed: &str) -> bool {
    let oid = oid.trim().to_ascii_lowercase();
    let claimed = claimed.trim().to_ascii_lowercase();
    claimed.len() >= 7 && (oid.starts_with(&claimed) || claimed.starts_with(&oid))
}

fn latest_terminal_leaf<'a>(checks: &'a [MainCommitCheckLeaf], needle: &str) -> Option<&'a MainCommitCheckLeaf> {
    let mut best: Option<&MainCommitCheckLeaf> = None;
    for leaf in checks {
        if leaf.name.trim() != needle || matches!(leaf.verdict, LeafVerdict::InFlight) {
            continue;
        }
        let replace = match best {
            None => true,
            Some(prev) => match (leaf.timestamp.as_deref(), prev.timestamp.as_deref()) {
                (Some(a), Some(b)) if a != b => a > b,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                _ => matches!(leaf.verdict, LeafVerdict::Pass) && !matches!(prev.verdict, LeafVerdict::Pass),
            },
        };
        if replace {
            best = Some(leaf);
        }
    }
    best
}

/// Parse the GitHub GraphQL default-branch check-history response into a
/// [`MainCheckSnapshot`]. Returns an error when the response carries GraphQL
/// errors or omits `defaultBranchRef`.
pub fn parse_main_check_history(value: &serde_json::Value) -> anyhow::Result<MainCheckSnapshot> {
    if let Some(errors) = value.get("errors") {
        anyhow::bail!("GitHub main check history query returned errors: {errors}");
    }
    let default_ref = value
        .pointer("/data/repository/defaultBranchRef")
        .filter(|v| !v.is_null())
        .ok_or_else(|| anyhow::anyhow!("GitHub main check history missing defaultBranchRef"))?;
    let default_branch = default_ref
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("main")
        .to_owned();
    let nodes = default_ref
        .pointer("/target/history/nodes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("GitHub main check history missing history nodes"))?;
    let mut commits = Vec::with_capacity(nodes.len());
    for node in nodes {
        let Some(oid) = node.get("oid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let contexts = node.pointer("/statusCheckRollup/contexts");
        let contexts_truncated = contexts
            .and_then(|v| v.pointer("/pageInfo/hasNextPage"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let context_nodes = contexts.and_then(|v| v.get("nodes")).and_then(|v| v.as_array());
        let mut checks = Vec::new();
        if let Some(context_nodes) = context_nodes {
            for ctx in context_nodes {
                let Some(name) = ctx
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| ctx.get("context").and_then(|v| v.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let verdict = classify_main_branch_leaf(ctx);
                let timestamp = ctx
                    .get("completedAt")
                    .and_then(|v| v.as_str())
                    .or_else(|| ctx.get("createdAt").and_then(|v| v.as_str()))
                    .map(str::to_owned);
                let url = ctx
                    .get("detailsUrl")
                    .and_then(|v| v.as_str())
                    .or_else(|| ctx.get("targetUrl").and_then(|v| v.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                checks.push(MainCommitCheckLeaf {
                    name: name.to_owned(),
                    verdict,
                    timestamp,
                    url,
                });
            }
        }
        commits.push(MainCommitChecks {
            oid: oid.to_owned(),
            checks,
            contexts_truncated,
        });
    }
    Ok(MainCheckSnapshot {
        default_branch,
        commits,
    })
}

/// Async probe for reading a repository's default-branch (`main`) CI status.
/// Mockable in completion and merge-poller tests.
#[async_trait::async_trait]
pub trait MainCiProbe: Send + Sync {
    async fn fetch_main_checks(&self, repo_slug: &str) -> anyhow::Result<MainCheckSnapshot>;
}

/// Shared GraphQL query for recent default-branch check history. Ten commits
/// is an explicitly sampled window. `pageInfo.hasNextPage` on each commit's
/// contexts keeps a truncated first-100 list unknown rather than silently
/// omitting a check.
pub const DEFAULT_BRANCH_CHECK_HISTORY_QUERY: &str = "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){defaultBranchRef{name target{... on Commit{history(first:10){nodes{oid committedDate statusCheckRollup{contexts(first:100){pageInfo{hasNextPage} nodes{__typename ... on CheckRun{name conclusion completedAt detailsUrl} ... on StatusContext{context state createdAt targetUrl}}}}}}}}}}}";

/// Fetch the raw GitHub GraphQL default-branch check-history payload used by
/// both main-red wait verification and the progression brief.
pub async fn fetch_default_branch_check_history(repo_slug: &str) -> anyhow::Result<serde_json::Value> {
    let (owner, name) = repo_slug
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("invalid repository slug `{repo_slug}`"))?;
    let output = crate::gh_runner::run_gh(
        &[
            "api",
            "graphql",
            "-f",
            &format!("query={DEFAULT_BRANCH_CHECK_HISTORY_QUERY}"),
            "-f",
            &format!("owner={owner}"),
            "-f",
            &format!("name={name}"),
        ],
        "default branch CI history",
    )
    .await?;
    let value: serde_json::Value = serde_json::from_str(&output)?;
    if let Some(errors) = value.get("errors") {
        anyhow::bail!("GitHub default-branch check history query returned errors: {errors}");
    }
    Ok(value)
}

/// Production [`MainCiProbe`] backed by `gh api graphql` against the
/// repository's `defaultBranchRef` recent commit history.
#[derive(Debug, Default, Clone, Copy)]
pub struct CommandMainCiProbe;

#[async_trait::async_trait]
impl MainCiProbe for CommandMainCiProbe {
    async fn fetch_main_checks(&self, repo_slug: &str) -> anyhow::Result<MainCheckSnapshot> {
        parse_main_check_history(&fetch_default_branch_check_history(repo_slug).await?)
    }
}
