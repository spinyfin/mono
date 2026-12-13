//! CI provider abstraction for log-fetching and retrigger
//! (`tools/boss/docs/designs/merge-conflict-handling-in-review.md`
//! §"CI provider abstraction" / Phase 9 #25-#26).
//!
//! Mono builds on Buildkite. Flunge builds on Buildkite *and* GitHub
//! Actions. CI-failure *detection* is provider-agnostic (GitHub's
//! `statusCheckRollup` aggregates both); CI-failure *fixing* requires
//! reading the failing job's log, which is provider-specific. This
//! module owns that seam.
//!
//! The trait surface is intentionally thin: read the job log tail
//! (pre-spawn excerpt), read the full log (worker deeper dive), and
//! retry the failing unit. A fourth method returns a hint string the
//! worker prompt can embed so the worker knows which CLI to shell out
//! to.
//!
//! Provider inference from `targetUrl` host lives on
//! [`boss_github::CiProvider`]; this module re-exports the type and
//! adds the URL → id parsing helpers each impl needs to translate
//! GitHub's `targetUrl` into the provider-CLI arguments.
//!
//! The engine pre-spawn code (Phase 9 #27) and the retrigger
//! pre-triage (Phase 9 #28) compose these readers; the worker prompt
//! template (Phase 9 #29) embeds the `worker_cli_invocation_hint`
//! result. None of those callers ship in this commit — this module
//! is the seam they will pivot on.

use std::process::Stdio;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use tokio::process::Command;

pub mod bandaid;
pub mod classifier_window;
pub mod failure_detail;
pub mod flaky;
pub mod incomplete_build;
pub mod test_failures;
pub mod transient;

/// Bound on an individual GitHub/Buildkite CLI call made by CI recovery.
pub const PROVIDER_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

pub use boss_github::CiProvider;
pub use failure_detail::{
    CONTROL_EXCERPT_LINES, CollectedFailureDetail, FailureDetail, JobDetail, RecentTargetFailure, TargetDetail,
    TargetHistoryStatus, collect_failure_detail, control_excerpt, format_detailed_brief,
    format_detailed_brief_from_detail,
};
pub use flaky::TestPassEvidence;
pub use test_failures::{FAILING_TESTS_HEADING, brief_log_excerpt, gather_brief_excerpt};

/// One prior failed job from a bounded provider history lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentFailedJob {
    pub url: String,
    pub branch: String,
    pub job_id: String,
}

/// One recent execution of a pipeline step on `main` or another PR branch.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RecentJobRun {
    pub job_id: String,
    pub build_number: String,
    pub branch: String,
    pub state: String,
    pub host: Option<String>,
    pub web_url: Option<String>,
}

/// Reader + retrigger surface for one CI provider's failing-job
/// signals. The engine implements one reader per known provider; an
/// unknown / fallback reader returns errors so the worker can
/// classify the failure as `unfixable`.
#[async_trait]
pub trait CiLogReader: Send + Sync {
    /// Read the tail of the failing job's log. `n_lines` is the
    /// maximum number of trailing lines to return; impls fetch the
    /// full log and trim locally because neither `bk` nor `gh`
    /// exposes a server-side tail flag.
    async fn read_log_tail(&self, job_id: &str, n_lines: usize) -> Result<String>;

    /// Read the full job log (for the worker's deeper dive).
    async fn read_log_full(&self, job_id: &str) -> Result<String>;

    /// Structured provider host metadata; unavailable fields stay unknown.
    async fn read_host(&self, _job_id: &str) -> Result<(Option<String>, Option<String>)> {
        Ok((None, None))
    }

    /// Structured Buildkite build record (jobs, states, exit statuses, signal
    /// reasons, retry lineage, and agent host names) when the provider
    /// supports it. Returns `Ok(None)` for non-Buildkite providers or test
    /// readers without build metadata.
    async fn read_build_record(&self) -> Result<Option<BuildkiteBuild>> {
        Ok(None)
    }

    /// Passing target results from comparable recent builds, if available.
    /// Same-commit passes can prove flakiness; different-commit passes are
    /// baseline context only and never grant an infrastructure retry.
    async fn test_pass_evidence(&self, _job_id: &str, _targets: &[String]) -> Result<Option<TestPassEvidence>> {
        Ok(None)
    }

    /// Retry a single failing job via the provider API (Buildkite per-job
    /// retry). Returns the trimmed provider stdout (which may contain the new
    /// retry job URL/id).
    async fn retry_job(&self, _job_id: &str) -> Result<String> {
        Err(anyhow!("per-job retry not supported for this CI provider"))
    }

    /// Bounded recent failed jobs on this pipeline or repository, excluding
    /// the current build when the reader knows it. An error means history is
    /// unavailable, not that the target is stable.
    async fn list_recent_failed_jobs(&self) -> Result<Vec<RecentFailedJob>> {
        Err(anyhow!("recent-failure history unavailable"))
    }

    /// Bounded recent executions (passed and failed) of the named step across
    /// `main` and other PR branches, excluding the current build when known.
    async fn read_recent_job_history(
        &self,
        _step_key: Option<&str>,
        _job_name: Option<&str>,
    ) -> Result<Vec<RecentJobRun>> {
        let failed = self.list_recent_failed_jobs().await?;
        Ok(failed
            .into_iter()
            .map(|f| RecentJobRun {
                job_id: f.url.split_once('#').map(|(_, id)| id.to_owned()).unwrap_or_default(),
                build_number: parse_buildkite_build_id(&f.url)
                    .or_else(|| parse_gha_run_id(&f.url))
                    .unwrap_or_default(),
                branch: f.branch,
                state: "failed".to_owned(),
                host: None,
                web_url: Some(f.url),
            })
            .collect())
    }

    /// Re-trigger a failed build/run. The `id` argument is the
    /// provider-appropriate parent identifier — the **build number** for
    /// Buildkite (`PUT /pipelines/<slug>/builds/<n>/rebuild`, returning the
    /// rebuilt build's `web_url`) and the **run id** for GitHub Actions
    /// (`gh run rerun <run-id> --failed`, returning the same run id). Callers
    /// extract the correct id from the failing check's `target_url`
    /// using [`parse_buildkite_build_id`] / [`parse_gha_run_id`].
    async fn retrigger(&self, id: &str) -> Result<String>;

    /// Identifier-bearing CLI invocation hint the worker prompt
    /// embeds so the worker knows exactly which CLI to shell out to
    /// for a deeper look at the job. The string is informational and
    /// human-readable; not parsed back.
    fn worker_cli_invocation_hint(&self, job_id: &str) -> String;
}

/// `CiLogReader` for Buildkite. Wraps `bk job log --pipeline <slug>
/// --build-number <n> <job-uuid>` (for reads) and `bk build retry
/// <build-id>` (for the retrigger path). The binary path defaults to
/// `"bk"`; tests substitute a fake script via [`Self::with_binary`].
///
/// `bk job log` resolves its pipeline from the process cwd when no
/// `--pipeline`/`--build-number` flags are given, which fails with
/// `Error: failed to resolve a pipeline` unless cwd is a checkout of
/// that pipeline's repo. The engine never runs with cwd inside a
/// checkout, so the coordinates must be passed explicitly — callers
/// supply them at construction time (parsed from the failing check's
/// `target_url` via [`parse_buildkite_pipeline_slug`] /
/// [`parse_buildkite_build_id`]).
#[derive(Debug, Clone)]
pub struct BuildkiteLogReader {
    binary: String,
    pipeline_slug: String,
    build_number: String,
    build_url: Option<String>,
    metadata: std::sync::Arc<tokio::sync::OnceCell<Result<ValidatedBuildkiteBuild, String>>>,
}

impl BuildkiteLogReader {
    pub fn new(pipeline_slug: impl Into<String>, build_number: impl Into<String>) -> Self {
        Self {
            binary: "bk".to_owned(),
            pipeline_slug: pipeline_slug.into(),
            build_number: build_number.into(),
            build_url: None,
            metadata: Default::default(),
        }
    }

    /// Override the `bk` binary path. Used in tests to inject a fake
    /// script that returns canned responses.
    pub fn with_binary(
        binary: impl Into<String>,
        pipeline_slug: impl Into<String>,
        build_number: impl Into<String>,
    ) -> Self {
        Self {
            binary: binary.into(),
            pipeline_slug: pipeline_slug.into(),
            build_number: build_number.into(),
            build_url: None,
            metadata: Default::default(),
        }
    }

    async fn load_validated_metadata(&self) -> Result<&ValidatedBuildkiteBuild> {
        let url = self
            .build_url
            .as_deref()
            .context("Buildkite metadata requires the original build URL")?;
        self.metadata
            .get_or_init(|| async {
                fetch_validated_buildkite_build(&self.binary, url)
                    .await
                    .map_err(|err| format!("{err:#}"))
            })
            .await
            .as_ref()
            .map_err(|err| anyhow!("{err}"))
    }
}

#[async_trait]
impl CiLogReader for BuildkiteLogReader {
    async fn read_log_tail(&self, job_id: &str, n_lines: usize) -> Result<String> {
        let full = self.read_log_full(job_id).await?;
        Ok(tail_lines(&full, n_lines))
    }

    async fn read_log_full(&self, job_id: &str) -> Result<String> {
        run_capture(
            &self.binary,
            &[
                "job",
                "log",
                "--pipeline",
                &self.pipeline_slug,
                "--build-number",
                &self.build_number,
                job_id,
            ],
        )
        .await
    }

    async fn test_pass_evidence(&self, job_id: &str, targets: &[String]) -> Result<Option<TestPassEvidence>> {
        flaky::buildkite_pass_evidence(self, job_id, targets).await
    }

    async fn list_recent_failed_jobs(&self) -> Result<Vec<RecentFailedJob>> {
        let path = format!(
            "/pipelines/{}/builds?state=failed&per_page={}",
            self.pipeline_slug,
            crate::failure_detail::MAX_HISTORY_BUILDS + 1
        );
        let output = run_capture(&self.binary, &["api", &path]).await?;
        parse_buildkite_recent_failed_jobs(&output, &self.build_number, crate::failure_detail::MAX_HISTORY_BUILDS)
    }

    async fn read_recent_job_history(
        &self,
        step_key: Option<&str>,
        job_name: Option<&str>,
    ) -> Result<Vec<RecentJobRun>> {
        let mut combined = Vec::new();
        let main_path = format!("/pipelines/{}/builds?branch=main&per_page=8", self.pipeline_slug);
        if let Ok(main_out) = run_capture(&self.binary, &["api", &main_path]).await
            && let Ok(mut main_runs) =
                parse_buildkite_recent_job_runs(&main_out, &self.build_number, step_key, job_name, 8)
        {
            combined.append(&mut main_runs);
        }
        let all_path = format!("/pipelines/{}/builds?per_page=12", self.pipeline_slug);
        if let Ok(all_out) = run_capture(&self.binary, &["api", &all_path]).await
            && let Ok(other_runs) =
                parse_buildkite_recent_job_runs(&all_out, &self.build_number, step_key, job_name, 12)
        {
            for run in other_runs {
                if !combined
                    .iter()
                    .any(|existing| existing.build_number == run.build_number && existing.branch == run.branch)
                {
                    combined.push(run);
                }
            }
        }
        Ok(combined)
    }

    async fn read_host(&self, job_id: &str) -> Result<(Option<String>, Option<String>)> {
        let metadata = self.load_validated_metadata().await?;
        metadata
            .hosts
            .get(job_id)
            .cloned()
            .context("job missing from validated Buildkite build")
    }

    async fn read_build_record(&self) -> Result<Option<BuildkiteBuild>> {
        let metadata = self.load_validated_metadata().await?;
        Ok(Some(jobs_from_validated_ref(metadata)))
    }

    async fn retry_job(&self, job_id: &str) -> Result<String> {
        retry_buildkite_job(&self.binary, job_id).await
    }

    async fn retrigger(&self, id: &str) -> Result<String> {
        let endpoint = if self.build_url.is_some() {
            let metadata = self.load_validated_metadata().await?;
            format!("{}/rebuild", buildkite_build_api_path(&metadata.web_url)?)
        } else {
            format!("/pipelines/{}/builds/{id}/rebuild", self.pipeline_slug)
        };
        let output = run_capture(&self.binary, &["api", &endpoint, "--method", "PUT"]).await?;
        let response: serde_json::Value = serde_json::from_str(&output).context("parsing rebuilt Buildkite build")?;
        response["web_url"]
            .as_str()
            .map(str::to_owned)
            .context("rebuilt build has no web_url")
    }

    fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
        format!(
            "{} job log --pipeline {} --build-number {} {job_id}",
            self.binary, self.pipeline_slug, self.build_number
        )
    }
}

/// `CiLogReader` for GitHub Actions. Wraps `gh run view --log-failed
/// --job <job-id>` (for reads) and `gh run rerun <run-id> --failed`
/// (for the retrigger path). The binary path defaults to `"gh"`;
/// tests substitute a fake via [`Self::with_binary`].
#[derive(Debug, Clone)]
pub struct GithubActionsLogReader {
    binary: String,
    repository: Option<String>,
    run_id: Option<String>,
}

impl Default for GithubActionsLogReader {
    fn default() -> Self {
        Self::new()
    }
}

impl GithubActionsLogReader {
    pub fn new() -> Self {
        Self {
            binary: "gh".to_owned(),
            repository: None,
            run_id: None,
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            repository: None,
            run_id: None,
        }
    }

    /// Pin repository discovery for engine probes that run outside a checkout.
    pub fn with_repository(mut self, repository: impl Into<String>) -> Self {
        self.repository = Some(repository.into());
        self
    }

    /// Pin the current run so history listing can skip it.
    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        boss_github::check_github_traffic_allowed()?;
        let mut args = args.to_vec();
        if let Some(repository) = self.repository.as_deref() {
            args.extend(["--repo", repository]);
        }
        run_capture(&self.binary, &args).await
    }

    /// `gh api` paths that already embed `owner/repo` must not go through
    /// [`Self::run`], which appends `--repo`. The pause gate still runs
    /// before the spawn.
    async fn run_gh_api(&self, args: &[&str]) -> Result<String> {
        boss_github::check_github_traffic_allowed()?;
        run_capture(&self.binary, args).await
    }
}

#[async_trait]
impl CiLogReader for GithubActionsLogReader {
    async fn read_log_tail(&self, job_id: &str, n_lines: usize) -> Result<String> {
        let full = self.read_log_full(job_id).await?;
        Ok(tail_lines(&full, n_lines))
    }

    async fn read_log_full(&self, job_id: &str) -> Result<String> {
        self.run(&["run", "view", "--log-failed", "--job", job_id]).await
    }

    async fn list_recent_failed_jobs(&self) -> Result<Vec<RecentFailedJob>> {
        boss_github::check_github_traffic_allowed()?;
        let repo = self
            .repository
            .as_deref()
            .context("missing GitHub repository for failed-run history")?;
        let runs_path = format!(
            "repos/{repo}/actions/runs?status=failure&per_page={}",
            crate::failure_detail::MAX_HISTORY_BUILDS + 1
        );
        let raw = self.run_gh_api(&["api", &runs_path]).await?;
        let runs =
            parse_gha_recent_failed_runs(&raw, self.run_id.as_deref(), crate::failure_detail::MAX_HISTORY_BUILDS)?;
        let mut out = Vec::new();
        for (run_id, html_url, branch) in runs {
            let jobs_path = format!("repos/{repo}/actions/runs/{run_id}/jobs");
            let jobs_raw = self.run_gh_api(&["api", &jobs_path]).await?;
            for job_id in parse_gha_failed_job_ids(&jobs_raw) {
                out.push(RecentFailedJob {
                    url: format!("{html_url}/job/{job_id}"),
                    branch: branch.clone(),
                    job_id,
                });
                if out.len() >= crate::failure_detail::MAX_HISTORY_LOGS {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    async fn read_host(&self, job_id: &str) -> Result<(Option<String>, Option<String>)> {
        boss_github::check_github_traffic_allowed()?;
        let repo = self
            .repository
            .as_deref()
            .context("missing GitHub repository for runner metadata")?;
        let path = format!("repos/{repo}/actions/jobs/{job_id}");
        let raw = self.run_gh_api(&["api", &path]).await?;
        let job: serde_json::Value = serde_json::from_str(&raw)?;
        Ok((
            job["runner_name"].as_str().map(str::to_owned),
            job["labels"]
                .as_array()
                .and_then(|labels| {
                    labels
                        .iter()
                        .filter_map(|v| v.as_str())
                        .find(|s| matches!(*s, "Linux" | "Windows" | "macOS"))
                })
                .map(str::to_owned),
        ))
    }

    async fn retrigger(&self, id: &str) -> Result<String> {
        // `gh run rerun <run-id> --failed` re-runs failed jobs of an
        // existing workflow run; GHA reuses the same run id, so we
        // surface it back to the caller as the new id.
        self.run(&["run", "rerun", id, "--failed"]).await?;
        Ok(id.to_owned())
    }

    fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
        let suffix = self
            .repository
            .as_ref()
            .map(|repo| format!(" --repo {repo}"))
            .unwrap_or_default();
        format!("{} run view --log-failed --job {job_id}{suffix}", self.binary)
    }
}

/// Fallback reader for `CiProvider::Other`. Every method returns an
/// error; the worker's pre-spawn triage uses that to classify the
/// failure as `unfixable` without consuming the per-PR budget. A real
/// third provider ships its own impl.
#[derive(Debug, Clone, Default)]
pub struct UnknownProviderReader;

#[async_trait]
impl CiLogReader for UnknownProviderReader {
    async fn read_log_tail(&self, _job_id: &str, _n_lines: usize) -> Result<String> {
        Err(anyhow!("unknown CI provider: no log reader available"))
    }

    async fn read_log_full(&self, _job_id: &str) -> Result<String> {
        Err(anyhow!("unknown CI provider: no log reader available"))
    }

    async fn retrigger(&self, _id: &str) -> Result<String> {
        Err(anyhow!("unknown CI provider: cannot retrigger"))
    }

    fn worker_cli_invocation_hint(&self, _job_id: &str) -> String {
        "(no CLI available for this CI provider)".to_owned()
    }
}

/// Reader that never shells out to `bk`/`gh` (or any other CLI). Every
/// method returns a fixed error immediately.
///
/// Used as the default factory result under engine unit tests so
/// detection/revision paths that call [`reader_for`]-shaped factories
/// never touch the real CLIs or the macOS keychain. Production never
/// installs this; it always uses [`reader_for`].
#[derive(Debug, Clone, Default)]
pub struct NoOpCiLogReader;

#[async_trait]
impl CiLogReader for NoOpCiLogReader {
    async fn read_log_tail(&self, _job_id: &str, _n_lines: usize) -> Result<String> {
        Err(anyhow!("CI log fetch disabled (no-op reader)"))
    }

    async fn read_log_full(&self, _job_id: &str) -> Result<String> {
        Err(anyhow!("CI log fetch disabled (no-op reader)"))
    }

    async fn retrigger(&self, _id: &str) -> Result<String> {
        Err(anyhow!("CI log retrigger disabled (no-op reader)"))
    }

    fn worker_cli_invocation_hint(&self, _job_id: &str) -> String {
        "(CI log fetch disabled: no-op reader)".to_owned()
    }
}

/// In-memory reader that returns a fixed log body. Never shells out.
///
/// Tests that need the pre-spawn excerpt path to *succeed* (and store a
/// real `log_excerpt`) inject a [`CiLogReaderFactory`] that returns this
/// rather than the real CLI-backed readers.
#[derive(Debug, Clone)]
pub struct FixedContentLogReader {
    content: String,
    history: Option<Vec<RecentFailedJob>>,
}

impl FixedContentLogReader {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            history: None,
        }
    }

    /// Successful history lookup, including an empty window.
    pub fn with_history(mut self, jobs: Vec<RecentFailedJob>) -> Self {
        self.history = Some(jobs);
        self
    }
}

#[async_trait]
impl CiLogReader for FixedContentLogReader {
    async fn read_log_tail(&self, _job_id: &str, n_lines: usize) -> Result<String> {
        Ok(tail_lines(&self.content, n_lines))
    }

    async fn read_log_full(&self, _job_id: &str) -> Result<String> {
        Ok(self.content.clone())
    }

    async fn list_recent_failed_jobs(&self) -> Result<Vec<RecentFailedJob>> {
        self.history
            .clone()
            .ok_or_else(|| anyhow!("recent-failure history unavailable"))
    }

    async fn retrigger(&self, id: &str) -> Result<String> {
        Ok(id.to_owned())
    }

    fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
        format!("(fixed-content reader for {job_id})")
    }
}

/// Fallback reader for a *known* provider whose `target_url` didn't carry
/// the coordinates that provider's reader needs (currently: Buildkite's
/// pipeline slug + build number). Distinct from [`UnknownProviderReader`]
/// because the provider itself is known — what failed is parsing the
/// `target_url` — and the error message should say so rather than
/// claiming the provider is unknown.
#[derive(Debug, Clone)]
pub struct UnparseableCoordinatesReader {
    reason: String,
}

impl UnparseableCoordinatesReader {
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

#[async_trait]
impl CiLogReader for UnparseableCoordinatesReader {
    async fn read_log_tail(&self, _job_id: &str, _n_lines: usize) -> Result<String> {
        Err(anyhow!("buildkite log reader unavailable: {}", self.reason))
    }

    async fn read_log_full(&self, _job_id: &str) -> Result<String> {
        Err(anyhow!("buildkite log reader unavailable: {}", self.reason))
    }

    async fn retrigger(&self, _id: &str) -> Result<String> {
        Err(anyhow!("buildkite log reader unavailable: {}", self.reason))
    }

    fn worker_cli_invocation_hint(&self, _job_id: &str) -> String {
        format!("(no CLI available: {})", self.reason)
    }
}

/// Factory that builds a provider-specific [`CiLogReader`] from a failing
/// check's provider + `target_url`.
///
/// Production call sites pass [`reader_for`]. Engine unit tests default to
/// [`noop_reader_for`] so detection/revision paths never spawn real
/// `bk`/`gh` processes (or touch the macOS keychain under `HOME=/tmp`).
pub type CiLogReaderFactory = fn(CiProvider, &str) -> Box<dyn CiLogReader>;

/// Build a boxed reader for `provider`. Convenience factory the engine
/// pre-spawn / pre-triage code uses to dispatch on the provider inferred
/// from `target_url`.
///
/// `target_url` is the failing check's `target_url` as reported by
/// GitHub. For `CiProvider::Buildkite`, this function parses the pipeline
/// slug + build number out of it internally (via
/// [`parse_buildkite_pipeline_slug`] / [`parse_buildkite_build_id`]) —
/// [`BuildkiteLogReader`] needs both to resolve its pipeline without a
/// repo checkout in cwd. When the URL doesn't match the canonical shape,
/// falls back to [`UnparseableCoordinatesReader`] (naming the real cause)
/// rather than constructing a reader that would fail on every call with a
/// misleading "unknown provider" error. Other providers ignore
/// `target_url`; callers that don't have one may pass `""`.
pub fn reader_for(provider: CiProvider, target_url: &str) -> Box<dyn CiLogReader> {
    reader_for_with_binaries(provider, target_url, "bk", "gh")
}

/// Factory that always returns [`NoOpCiLogReader`]. Never shells out.
///
/// Default under engine unit tests for the pre-spawn log-excerpt path;
/// production keeps using [`reader_for`].
pub fn noop_reader_for(_provider: CiProvider, _target_url: &str) -> Box<dyn CiLogReader> {
    Box::new(NoOpCiLogReader)
}

/// Same dispatch as [`reader_for`], but with the `bk`/`gh` binary paths
/// overridable. Lets tests point the constructed reader at a fake script
/// instead of the real CLI, so assertions about *which reader type got
/// built and with what coordinates* don't depend on whether `bk`/`gh`
/// happen to be installed or authenticated on the host running the test.
pub fn reader_for_with_binaries(
    provider: CiProvider,
    target_url: &str,
    bk_binary: &str,
    gh_binary: &str,
) -> Box<dyn CiLogReader> {
    match provider {
        CiProvider::Buildkite => match (
            parse_buildkite_pipeline_slug(target_url),
            parse_buildkite_build_id(target_url),
        ) {
            (Some(pipeline_slug), Some(build_number)) => {
                let mut reader = BuildkiteLogReader::with_binary(bk_binary, pipeline_slug, build_number);
                reader.build_url = Some(target_url.split('#').next().unwrap_or(target_url).to_owned());
                Box::new(reader)
            }
            _ => Box::new(UnparseableCoordinatesReader::new(format!(
                "could not parse pipeline slug and build number from target_url {target_url:?}"
            ))),
        },
        CiProvider::GithubActions => {
            let mut reader = GithubActionsLogReader::with_binary(gh_binary);
            if let Some(path) = target_url.strip_prefix("https://github.com/") {
                let mut parts = path.split('/');
                if let (Some(owner), Some(repo)) = (parts.next(), parts.next()) {
                    reader = reader.with_repository(format!("{owner}/{repo}"));
                }
            }
            if let Some(run_id) = parse_gha_run_id(target_url) {
                reader = reader.with_run_id(run_id);
            }
            Box::new(reader)
        }
        CiProvider::Other => Box::new(UnknownProviderReader),
    }
}

/// Extract the Buildkite build id from a `targetUrl`. Buildkite job
/// pages look like
/// `https://buildkite.com/<org>/<pipeline>/builds/<n>#<job-uuid>`;
/// the build id is the path segment after `/builds/`. Returns `None`
/// when the URL doesn't match the canonical shape.
pub fn parse_buildkite_build_id(url: &str) -> Option<String> {
    path_segment_after(url, "/builds/")
}

/// Extract the Buildkite pipeline slug from a `targetUrl`. Buildkite
/// job pages look like
/// `https://buildkite.com/<org>/<pipeline>/builds/<n>#<job-uuid>`;
/// the pipeline slug is the path segment immediately after the org.
/// Returns `None` when the URL doesn't match the canonical shape.
pub fn parse_buildkite_pipeline_slug(url: &str) -> Option<String> {
    boss_github::buildkite_url::pipeline(url)?
        .split_once('/')
        .map(|(_, slug)| slug.to_owned())
}

/// Extract the Buildkite job UUID from a `targetUrl`. Job UUIDs ride
/// in the URL fragment (`…/builds/<n>#<job-uuid>`).
///
/// Delegates to [`boss_github::parse_provider_job_id`] — the canonical
/// implementation lives there since `boss-github` cannot depend back on
/// this crate. Kept here (rather than switched over at call sites) so
/// existing callers/tests in this module are unaffected.
pub fn parse_buildkite_job_id(url: &str) -> Option<String> {
    boss_github::parse_provider_job_id(CiProvider::Buildkite, url)
}

/// Extract the GitHub Actions run id from a `targetUrl`. Run id is
/// the path segment after `/runs/`.
pub fn parse_gha_run_id(url: &str) -> Option<String> {
    path_segment_after(url, "/runs/")
}

/// Extract the path segment immediately following `marker` in `url`,
/// stopping at the next path separator, query, or fragment
/// (`/`, `?`, `#`). Returns `None` when `marker` is absent or the
/// segment is empty. Shared by [`parse_buildkite_build_id`] and
/// [`parse_gha_run_id`], whose URL shapes differ only in the marker.
fn path_segment_after(url: &str, marker: &str) -> Option<String> {
    let after = url.split_once(marker)?.1;
    let id = after.split(['/', '?', '#']).next().unwrap_or(after);
    if id.is_empty() { None } else { Some(id.to_owned()) }
}

/// Extract the GitHub Actions job id from a `targetUrl`. Job id is
/// the path segment after `/job/`.
///
/// Delegates to [`boss_github::parse_provider_job_id`] — see
/// [`parse_buildkite_job_id`] for why.
pub fn parse_gha_job_id(url: &str) -> Option<String> {
    boss_github::parse_provider_job_id(CiProvider::GithubActions, url)
}

/// Parse a Buildkite `GET /pipelines/.../builds?state=failed` array, skipping
/// `current_build_number` and keeping failed script jobs.
pub fn parse_buildkite_recent_failed_jobs(
    output: &str,
    current_build_number: &str,
    limit: usize,
) -> Result<Vec<RecentFailedJob>> {
    let builds: serde_json::Value = serde_json::from_str(output).context("parsing Buildkite failed-build list")?;
    let builds = builds
        .as_array()
        .context("Buildkite failed-build list is not an array")?;
    let mut out = Vec::new();
    for build in builds {
        let number = build["number"]
            .as_u64()
            .map(|n| n.to_string())
            .or_else(|| build["number"].as_str().map(str::to_owned))
            .unwrap_or_default();
        if number.is_empty() || number == current_build_number {
            continue;
        }
        let branch = build["branch"].as_str().unwrap_or_default().to_owned();
        let web_url = build["web_url"].as_str().unwrap_or_default().to_owned();
        if web_url.is_empty() {
            continue;
        }
        let Some(jobs) = build["jobs"].as_array() else {
            continue;
        };
        for job in jobs {
            if job["state"].as_str() != Some("failed") {
                continue;
            }
            if let Some(job_type) = job["type"].as_str()
                && job_type != "script"
            {
                continue;
            }
            let Some(job_id) = job["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            out.push(RecentFailedJob {
                url: format!("{web_url}#{job_id}"),
                branch: branch.clone(),
                job_id: job_id.to_owned(),
            });
            if out.len() >= limit {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// Parse a Buildkite `GET /pipelines/.../builds` array for recent completed
/// runs of `step_key` (or `job_name` when `step_key` is absent), skipping
/// `current_build_number`.
pub fn parse_buildkite_recent_job_runs(
    output: &str,
    current_build_number: &str,
    step_key: Option<&str>,
    job_name: Option<&str>,
    limit: usize,
) -> Result<Vec<RecentJobRun>> {
    let builds: serde_json::Value = serde_json::from_str(output).context("parsing Buildkite build history")?;
    let builds = builds.as_array().context("Buildkite build history is not an array")?;
    let mut out = Vec::new();
    let step_key = step_key.map(str::trim).filter(|s| !s.is_empty());
    let job_name = job_name.map(str::trim).filter(|s| !s.is_empty());
    for build in builds {
        let number = build["number"]
            .as_u64()
            .map(|n| n.to_string())
            .or_else(|| build["number"].as_str().map(str::to_owned))
            .unwrap_or_default();
        if number.is_empty() || number == current_build_number {
            continue;
        }
        let branch = build["branch"].as_str().unwrap_or_default().to_owned();
        let web_url = build["web_url"].as_str().unwrap_or_default().to_owned();
        let Some(jobs) = build["jobs"].as_array() else {
            continue;
        };
        for job in jobs {
            if let Some(job_type) = job["type"].as_str()
                && job_type != "script"
            {
                continue;
            }
            if job["retried"].as_bool().unwrap_or(false) {
                continue;
            }
            let state = job["state"].as_str().unwrap_or_default();
            if !matches!(state, "passed" | "failed" | "timed_out" | "expired") {
                continue;
            }
            let cand_key = job["step_key"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let cand_name = job["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let matched = if let Some(target_key) = step_key {
                cand_key == Some(target_key)
            } else if let Some(target_name) = job_name {
                cand_name == Some(target_name)
                    || cand_name.is_some_and(|n| target_name.ends_with(n))
                    || cand_key.is_some_and(|k| target_name.ends_with(k))
            } else {
                true
            };
            if !matched {
                continue;
            }
            let job_id = job["id"].as_str().unwrap_or_default();
            let job_url = if !web_url.is_empty() && !job_id.is_empty() {
                Some(format!("{web_url}#{job_id}"))
            } else if !web_url.is_empty() {
                Some(web_url.clone())
            } else {
                None
            };
            out.push(RecentJobRun {
                job_id: job_id.to_owned(),
                build_number: number.clone(),
                branch: branch.clone(),
                state: state.to_owned(),
                host: job["agent"]["name"].as_str().map(str::to_owned),
                web_url: job_url,
            });
            break;
        }
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// Parse GitHub Actions `GET /repos/.../actions/runs?status=failure`.
pub fn parse_gha_recent_failed_runs(
    output: &str,
    current_run_id: Option<&str>,
    limit: usize,
) -> Result<Vec<(String, String, String)>> {
    let body: serde_json::Value = serde_json::from_str(output).context("parsing GitHub Actions failed-run list")?;
    let runs = body["workflow_runs"]
        .as_array()
        .context("GitHub Actions failed-run list is missing workflow_runs")?;
    let mut out = Vec::new();
    for run in runs {
        let Some(id) = run["id"]
            .as_u64()
            .map(|n| n.to_string())
            .or_else(|| run["id"].as_str().map(str::to_owned))
        else {
            continue;
        };
        if current_run_id.is_some_and(|current| current == id) {
            continue;
        }
        let Some(html_url) = run["html_url"].as_str().filter(|url| !url.is_empty()) else {
            continue;
        };
        out.push((
            id,
            html_url.to_owned(),
            run["head_branch"].as_str().unwrap_or_default().to_owned(),
        ));
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// Parse GitHub Actions job ids with `conclusion=failure`.
pub fn parse_gha_failed_job_ids(output: &str) -> Vec<String> {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(output) else {
        return Vec::new();
    };
    body["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|job| job["conclusion"].as_str() == Some("failure"))
        .filter_map(|job| {
            job["id"]
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| job["id"].as_str().map(str::to_owned))
        })
        .collect()
}

/// One failed Buildkite build discovered on a `trunk-merge/*` construction
/// branch — the coordinates plus failed job ids a Trunk-eviction
/// remediation needs to fetch CI log evidence. See `tools/boss/docs/
/// investigations/buildkite-log-access-trunk-merge-2026-07-19.md` Finding 3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrunkEvictionBuild {
    pub pipeline_slug: String,
    pub build_number: String,
    /// Buildkite's own build page URL (`https://buildkite.com/<org>/
    /// <pipeline>/builds/<n>`). Appending `#<job-uuid>` to this yields the
    /// canonical shape [`parse_buildkite_pipeline_slug`] /
    /// [`parse_buildkite_build_id`] / [`parse_buildkite_job_id`] already
    /// parse, so callers can hand the result straight to those helpers.
    pub web_url: String,
    pub failed_job_ids: Vec<String>,
    /// Display labels and stable identities, index-aligned with `failed_job_ids`.
    pub failed_job_details: Vec<TrunkJobDetails>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrunkJobDetails {
    pub label: String,
    /// A stable step key, never a display-name fallback.
    pub step_key: Option<String>,
}

/// Pages of the org-wide failed-build search [`find_trunk_merge_eviction_build`]
/// is willing to walk before giving up. Bounded rather than exhaustive: this
/// is a best-effort evidence lookup, not the source of truth for whether an
/// eviction happened (the `ci_remediations` row and blocked chore are the
/// source of truth either way), so a couple of pages balances catching a
/// build pushed past the first page against not hammering the API on a
/// lookup that is already degrading gracefully to an empty result.
const MAX_EVICTION_BUILD_SEARCH_PAGES: u32 = 3;

/// Fetch every stable job identity in a build with one org-relative request.
pub async fn fetch_buildkite_step_keys(binary: &str, url: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let url = url.split('#').next().unwrap_or(url);
    let endpoint = buildkite_build_api_path(url)?;
    let output = run_capture(binary, &["api", &endpoint]).await?;
    parse_buildkite_step_keys(&output, url)
}

fn parse_buildkite_step_keys(output: &str, url: &str) -> Result<std::collections::BTreeMap<String, String>> {
    // Share the JSON parse and org `web_url` guard with [`parse_buildkite_build`],
    // but do not narrow by job type: trigger, block, and input steps can carry
    // a non-empty `step_key` even though their jobs are not `type == "script"`.
    Ok(parse_validated_buildkite_build(output, url)?
        .jobs
        .into_iter()
        .filter_map(|job| {
            let key = job.step_key.filter(|k| !k.trim().is_empty())?;
            Some((job.id, key))
        })
        .collect())
}

/// Discover the newest failed/failing Buildkite build whose branch is the
/// gating `trunk-merge/pr-<pr_number>/*` construction branch for a Trunk
/// merge-queue eviction.
///
/// Queries org-wide via `bk api "/builds?state[]=failed&state[]=failing&…"`
/// (the already-authenticated CLI passthrough — one call covers every
/// pipeline that might build the episode branch, e.g. both `flunge-ci` and
/// `flunge-release-frontend`) and filters client-side on the branch prefix:
/// Trunk's per-episode UUID cannot be obtained from the Trunk API, so an
/// exact-branch lookup isn't possible (see the investigation doc's
/// Finding 4). Deliberately excludes `trunk-temp/*` — that is the
/// assembly-candidate branch, not the gating test branch, and its build
/// outcome is not an eviction signal (verified counterexample in the
/// investigation: build #2282 on `trunk-temp/pr-978/…` failed while
/// `trunk-merge/pr-978/…` passed and the PR merged normally).
///
/// Two robustness gaps a single unpaginated `state=failed` page has: a busy
/// org can push the episode build past the first 100 results, and Buildkite
/// reports a build with one failed job but others still running as
/// `failing`, not `failed`, so a fast eviction signal can arrive before the
/// build reaches the terminal `failed` state. This walks up to
/// [`MAX_EVICTION_BUILD_SEARCH_PAGES`] pages and matches on both states to
/// close both gaps; it still degrades to `Ok(None)` (logged at `info` so the
/// miss is visible) rather than erroring when nothing is found.
///
/// Best-effort by design: an `Err` here (spawn failure, unparseable
/// response) should be treated by callers the same as `Ok(None)` — fall
/// back to generic worker instructions rather than fail remediation.
pub async fn find_trunk_merge_eviction_build(binary: &str, pr_number: u64) -> Result<Option<TrunkEvictionBuild>> {
    let branch_prefix = format!("trunk-merge/pr-{pr_number}/");
    for page in 1..=MAX_EVICTION_BUILD_SEARCH_PAGES {
        let path = format!("/builds?state[]=failed&state[]=failing&per_page=100&page={page}");
        let output = run_capture(binary, &["api", &path]).await?;
        let builds: serde_json::Value =
            serde_json::from_str(&output).context("parsing `bk api /builds?state[]=failed` response as JSON")?;
        if let Some(found) = parse_trunk_eviction_build(&builds, &branch_prefix) {
            return Ok(Some(found));
        }
        // A page shorter than the requested size is the last page —
        // no point issuing another request past it.
        let page_len = builds.as_array().map_or(0, Vec::len);
        if page_len < 100 {
            break;
        }
    }
    tracing::info!(
        pr_number,
        branch_prefix = %branch_prefix,
        pages_searched = MAX_EVICTION_BUILD_SEARCH_PAGES,
        "boss_ci_log_reader: no failed/failing trunk-merge build found for eviction across the pages searched",
    );
    Ok(None)
}

/// Pure parser for [`find_trunk_merge_eviction_build`]: picks the first
/// build in `builds` (a JSON array, assumed newest-first per Buildkite's
/// default list ordering) whose `branch` starts with `branch_prefix`.
/// Extracted as a pure function so tests can drive it without a live `bk`
/// call.
fn parse_trunk_eviction_build(builds: &serde_json::Value, branch_prefix: &str) -> Option<TrunkEvictionBuild> {
    let builds = builds.as_array()?;
    builds.iter().find_map(|build| {
        let branch = build.get("branch")?.as_str()?;
        if !branch.starts_with(branch_prefix) {
            return None;
        }
        let pipeline_slug = build.get("pipeline")?.get("slug")?.as_str()?.to_owned();
        let build_number = build.get("number")?.as_u64()?.to_string();
        let web_url = build.get("web_url")?.as_str()?.to_owned();
        let (failed_job_ids, failed_job_details) = build
            .get("jobs")?
            .as_array()?
            .iter()
            .filter(|job| job.get("state").and_then(|s| s.as_str()) == Some("failed"))
            .filter_map(|job| {
                let id = job.get("id")?.as_str()?.to_owned();
                let label = ["step_key", "name"]
                    .iter()
                    .find_map(|k| job.get(*k)?.as_str().filter(|s| !s.trim().is_empty()))
                    .unwrap_or_default()
                    .to_owned();
                Some((
                    id,
                    TrunkJobDetails {
                        label,
                        step_key: job["step_key"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned),
                    },
                ))
            })
            .unzip();
        Some(TrunkEvictionBuild {
            pipeline_slug,
            build_number,
            web_url,
            failed_job_ids,
            failed_job_details,
        })
    })
}

/// Trim `s` to its last `n` lines, preserving order. When nothing is
/// trimmed the text is returned as-is minus any trailing newline.
pub fn tail_lines(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= n {
        return s.trim_end_matches('\n').to_owned();
    }
    let start = lines.len() - n;
    lines[start..].join("\n")
}

/// Shell out to `binary` with `args`, capture stdout. Returns an
/// error annotated with the binary + args + stderr on non-zero exit
/// so the caller's logs make the failure mode obvious.
///
/// Retries a few times on `ETXTBSY`: a binary that was just written +
/// chmod'd (as our fake-CLI integration tests do, and as a freshly
/// deployed worker-CLI binary could be) can briefly still be held open
/// for writing by the kernel/filesystem, making it unspawnable for a
/// few milliseconds after `close()` returns.
async fn run_capture(binary: &str, args: &[&str]) -> Result<String> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut attempt = 0;
    let output = loop {
        attempt += 1;
        let spawn_result = Command::new(binary)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await;
        match spawn_result {
            Ok(output) => break output,
            // ETXTBSY (errno 26 on Unix): the binary is transiently open
            // for writing (e.g. we just chmod'd it). No `libc` dependency
            // in this crate, so the errno is inlined rather than adding one
            // just for this constant.
            Err(err) if err.raw_os_error() == Some(26) && attempt < MAX_ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(20 * u64::from(attempt))).await;
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to spawn `{binary} {}`", args.join(" ")));
            }
        }
    };
    if !output.status.success() {
        return Err(anyhow!(
            "`{binary} {}` failed (exit {:?}): {}",
            args.join(" "),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

// --------------------------------------------------------------------------
// Buildkite build/job records and the per-job retry, via the `bk` CLI.
//
// The engine's transient-CI retry needs two things the log reader does
// not give it: the structured job record (`state`, `exit_status`,
// `signal_reason`, retry lineage, and the build's branch) and a way to
// retry exactly one job. Both go through `bk api` / `bk job retry` on the
// already-authenticated CLI, like every other Buildkite access in this
// crate; no token handling lives here.
// --------------------------------------------------------------------------

/// One `jobs[]` entry of a Buildkite build, restricted to the fields the
/// transient classifier and retry ledger consume.
#[derive(Debug, Clone, PartialEq, Eq, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct BuildkiteJob {
    pub id: String,
    /// Buildkite job type (`script`, `trigger`, `waiter`, …). Empty is treated
    /// as script: Buildkite always sends `type` on current payloads, and the
    /// retry/selector consumers historically treated a missing type as a
    /// command job rather than dropping the row.
    #[builder(default)]
    pub job_type: String,
    /// Display label (`:white_check_mark: checks`).
    pub name: Option<String>,
    /// Stable step key (`checks`), when the pipeline declares one.
    pub step_key: Option<String>,
    /// Provider-reported script, used to distinguish real steps from placeholders.
    pub command: Option<String>,
    /// Buildkite agent name (host) that ran this job, when assigned.
    pub agent_name: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub outcome: JobOutcome,
    pub retry: JobRetry,
}

impl BuildkiteJob {
    /// Command jobs the retry, triage, and selector paths may act on.
    /// Empty `job_type` counts as script.
    pub fn is_script(&self) -> bool {
        self.job_type.is_empty() || self.job_type == "script"
    }
}

/// How a job ended: the structured fields the transient classifier reads
/// before it looks at any log.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobOutcome {
    pub state: String,
    pub exit_status: Option<i64>,
    pub signal_reason: Option<String>,
}

/// A job's place in Buildkite's retry lineage.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobRetry {
    /// `true` once a newer job supersedes this one via retry.
    pub superseded: bool,
    /// The job this one is a retry of, when it is one.
    pub source_job_id: Option<String>,
}

/// A Buildkite build as `bk api /pipelines/<slug>/builds/<n>` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct BuildkiteBuild {
    pub commit: String,
    pub number: u64,
    pub branch: String,
    pub state: String,
    pub web_url: String,
    pub jobs: Vec<BuildkiteJob>,
}

impl BuildkiteBuild {
    pub fn job(&self, job_id: &str) -> Option<&BuildkiteJob> {
        self.jobs.iter().find(|j| j.id == job_id)
    }

    /// Script jobs only. Retry, triage, and selector consumers must iterate
    /// this view: [`Self::jobs`] also holds trigger / waiter / block steps so
    /// incomplete-build recovery can veto a failed child build.
    pub fn script_jobs(&self) -> impl Iterator<Item = &BuildkiteJob> {
        self.jobs.iter().filter(|job| job.is_script())
    }
}

/// `bk` is scoped to its configured organization, so the API path is
/// org-relative: `/pipelines/<slug>/builds/<n>`. Accepts a build or job
/// URL (`…/builds/<n>[#<job-uuid>]`).
pub fn buildkite_build_api_path(url: &str) -> Result<String> {
    let url = url.split('#').next().unwrap_or(url);
    let path = url
        .strip_prefix("https://buildkite.com/")
        .context("invalid Buildkite URL")?;
    let parts: Vec<_> = path.split('/').collect();
    anyhow::ensure!(parts.len() == 4 && parts[2] == "builds", "invalid Buildkite build URL");
    Ok(format!("/pipelines/{}/builds/{}", parts[1], parts[3]))
}

/// Fetch the build (with its job records) that `url` points at.
pub async fn fetch_buildkite_build(binary: &str, url: &str) -> Result<BuildkiteBuild> {
    Ok(jobs_from_validated(fetch_validated_buildkite_build(binary, url).await?))
}

async fn fetch_validated_buildkite_build(binary: &str, url: &str) -> Result<ValidatedBuildkiteBuild> {
    let endpoint = buildkite_build_api_path(url)?;
    let output = run_capture(binary, &["api", &endpoint]).await?;
    parse_validated_buildkite_build(&output, url)
}

/// Parse a build response, rejecting one from a different organization
/// (the `web_url` echo must match the URL we asked about).
///
/// Keeps every job that has an id, including trigger / waiter / block
/// steps. Incomplete-build recovery needs the unfiltered list so a failed
/// trigger is not mistaken for infrastructure. Retry, triage, and selector
/// consumers iterate [`BuildkiteBuild::script_jobs`] rather than `jobs`.
pub fn parse_buildkite_build(output: &str, url: &str) -> Result<BuildkiteBuild> {
    Ok(jobs_from_validated(parse_validated_buildkite_build(output, url)?))
}

fn jobs_from_validated(parsed: ValidatedBuildkiteBuild) -> BuildkiteBuild {
    BuildkiteBuild {
        commit: parsed.commit,
        number: parsed.number,
        branch: parsed.branch,
        state: parsed.state,
        web_url: parsed.web_url,
        jobs: parsed.jobs,
    }
}

fn jobs_from_validated_ref(parsed: &ValidatedBuildkiteBuild) -> BuildkiteBuild {
    jobs_from_validated(ValidatedBuildkiteBuild {
        commit: parsed.commit.clone(),
        number: parsed.number,
        branch: parsed.branch.clone(),
        state: parsed.state.clone(),
        web_url: parsed.web_url.clone(),
        jobs: parsed.jobs.clone(),
        hosts: parsed.hosts.clone(),
        default_branch: parsed.default_branch.clone(),
        created_at: parsed.created_at.clone(),
    })
}

/// Shared JSON parse and organization `web_url` guard. Returns every job
/// that has an id, including trigger / block / input / waiter entries.
fn parse_validated_buildkite_build(output: &str, url: &str) -> Result<ValidatedBuildkiteBuild> {
    let build: serde_json::Value = serde_json::from_str(output).context("parsing `bk api` build response as JSON")?;
    let requested = url.split('#').next().unwrap_or(url);
    anyhow::ensure!(
        build["web_url"].as_str() == Some(requested),
        "Buildkite build URL differs from configured organization's response"
    );
    let jobs = build["jobs"]
        .as_array()
        .context("missing jobs")?
        .iter()
        .filter_map(|job| {
            Some(BuildkiteJob {
                id: job["id"].as_str()?.to_owned(),
                job_type: job["type"].as_str().unwrap_or_default().to_owned(),
                name: job["name"].as_str().map(str::to_owned),
                step_key: job["step_key"].as_str().map(str::to_owned),
                command: job["command"].as_str().map(str::to_owned),
                agent_name: job["agent"]["name"].as_str().map(str::to_owned),
                started_at: job["started_at"].as_str().map(str::to_owned),
                finished_at: job["finished_at"].as_str().map(str::to_owned),
                outcome: JobOutcome {
                    state: job["state"].as_str().unwrap_or_default().to_owned(),
                    exit_status: job["exit_status"].as_i64(),
                    signal_reason: job["signal_reason"].as_str().map(str::to_owned),
                },
                retry: JobRetry {
                    superseded: job["retried"].as_bool().unwrap_or(false),
                    source_job_id: job["retry_source"]["job_id"].as_str().map(str::to_owned),
                },
            })
        })
        .collect();
    let hosts = build["jobs"]
        .as_array()
        .context("missing jobs")?
        .iter()
        .filter_map(|job| {
            Some((
                job["id"].as_str()?.to_owned(),
                (
                    job["agent"]["hostname"]
                        .as_str()
                        .or_else(|| job["agent"]["name"].as_str())
                        .map(str::to_owned),
                    job["agent"]["meta_data"]
                        .as_array()
                        .and_then(|tags| {
                            tags.iter()
                                .filter_map(|tag| tag.as_str())
                                .find_map(|tag| tag.strip_prefix("os="))
                        })
                        .map(str::to_owned),
                ),
            ))
        })
        .collect();
    Ok(ValidatedBuildkiteBuild {
        default_branch: build["pipeline"]["default_branch"].as_str().map(str::to_owned),
        created_at: build["created_at"].as_str().map(str::to_owned),
        commit: build["commit"].as_str().unwrap_or_default().to_owned(),
        number: build["number"].as_u64().unwrap_or(0),
        branch: build["branch"].as_str().unwrap_or_default().to_owned(),
        state: build["state"].as_str().unwrap_or_default().to_owned(),
        web_url: requested.to_owned(),
        jobs,
        hosts,
    })
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct ValidatedBuildkiteBuild {
    default_branch: Option<String>,
    created_at: Option<String>,
    commit: String,
    number: u64,
    branch: String,
    state: String,
    web_url: String,
    jobs: Vec<BuildkiteJob>,
    hosts: std::collections::HashMap<String, (Option<String>, Option<String>)>,
}

/// Retry exactly one job (`bk job retry <job-uuid>`), never the whole
/// build. Returns the CLI's trimmed stdout (Buildkite echoes the new job's
/// URL / id) for the ledger.
pub async fn retry_buildkite_job(binary: &str, job_id: &str) -> Result<String> {
    anyhow::ensure!(!job_id.trim().is_empty(), "empty Buildkite job id");
    let out = run_capture(binary, &["job", "retry", "--yes", "--no-input", job_id])
        .await
        .map_err(|err| anyhow!("retrying Buildkite job {job_id}: {err:#}"))?;
    Ok(out.trim().to_owned())
}

/// Whether Buildkite reports a terminal job failure.
pub fn is_terminal_failure_state(state: &str) -> bool {
    matches!(state, "failed" | "timed_out" | "expired" | "canceled" | "cancelled")
}

/// Whether retrying would duplicate work or rerun a successful job.
pub fn is_in_flight_or_passed_state(state: &str) -> bool {
    matches!(
        state,
        "scheduled" | "assigned" | "accepted" | "running" | "waiting" | "passed" | "soft_failed"
    )
}

/// Follow retry lineage to its newest known job, bounded to 16 hops.
pub fn follow_retry_chain<'a>(build: &'a BuildkiteBuild, start_job_id: &str) -> Option<&'a BuildkiteJob> {
    let mut current = build.job(start_job_id)?;
    let mut hops = 0usize;
    while current.retry.superseded && hops < 16 {
        let Some(next) = build
            .script_jobs()
            .find(|j| j.retry.source_job_id.as_deref() == Some(current.id.as_str()))
        else {
            break;
        };
        current = next;
        hops += 1;
    }
    Some(current)
}

/// Extract the retried job id from CLI output containing a Buildkite URL.
pub fn parse_retry_job_id(stdout: &str) -> Option<String> {
    if let Some(id) = parse_buildkite_job_id(stdout.trim()) {
        return Some(id);
    }
    for token in stdout.split_whitespace() {
        if let Some(id) = parse_buildkite_job_id(token) {
            return Some(id);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write fake script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("chmod fake script");
        }
        path
    }

    // ---------- URL parsing -------------------------------------------------

    #[test]
    fn buildkite_build_id_parses_from_canonical_url() {
        let url = "https://buildkite.com/myorg/mypipe/builds/12345#abc-def-ghi";
        assert_eq!(parse_buildkite_build_id(url).as_deref(), Some("12345"));
    }

    #[test]
    fn buildkite_build_id_without_fragment_still_parses() {
        let url = "https://buildkite.com/myorg/mypipe/builds/777";
        assert_eq!(parse_buildkite_build_id(url).as_deref(), Some("777"));
    }

    #[test]
    fn buildkite_build_id_returns_none_for_non_buildkite_url() {
        assert!(parse_buildkite_build_id("https://example.com/foo").is_none());
        assert!(parse_buildkite_build_id("").is_none());
    }

    #[test]
    fn buildkite_pipeline_slug_parses_from_canonical_url() {
        let url = "https://buildkite.com/myorg/mypipeline/builds/1329#job-uuid";
        assert_eq!(parse_buildkite_pipeline_slug(url).as_deref(), Some("mypipeline"),);
    }

    #[test]
    fn buildkite_pipeline_slug_parses_without_fragment() {
        let url = "https://buildkite.com/myorg/mypipeline/builds/1329";
        assert_eq!(parse_buildkite_pipeline_slug(url).as_deref(), Some("mypipeline"),);
    }

    #[test]
    fn buildkite_pipeline_slug_returns_none_for_non_canonical_url() {
        assert!(parse_buildkite_pipeline_slug("https://example.com/foo").is_none());
        assert!(parse_buildkite_pipeline_slug("https://buildkite.com/org").is_none());
        assert!(parse_buildkite_pipeline_slug("").is_none());
    }

    #[test]
    fn buildkite_job_id_parses_from_fragment() {
        let url = "https://buildkite.com/o/p/builds/42#018f-1234-uuid";
        assert_eq!(parse_buildkite_job_id(url).as_deref(), Some("018f-1234-uuid"));
    }

    #[test]
    fn buildkite_job_id_returns_none_when_fragment_missing() {
        assert!(parse_buildkite_job_id("https://buildkite.com/o/p/builds/42").is_none());
        assert!(parse_buildkite_job_id("https://buildkite.com/o/p/builds/42#").is_none());
    }

    #[test]
    fn gha_run_id_parses_from_canonical_url() {
        let url = "https://github.com/owner/repo/actions/runs/9988776655/job/12345";
        assert_eq!(parse_gha_run_id(url).as_deref(), Some("9988776655"));
    }

    #[test]
    fn parse_buildkite_recent_failed_jobs_skips_current_build_and_non_script_jobs() {
        let json = r#"[{
            "number": 9,
            "branch": "pr-1",
            "web_url": "https://buildkite.com/org/pipe/builds/9",
            "jobs": [{"id": "cur", "state": "failed", "type": "script"}]
        },{
            "number": 8,
            "branch": "main",
            "web_url": "https://buildkite.com/org/pipe/builds/8",
            "jobs": [
                {"id": "wait", "state": "failed", "type": "waiter"},
                {"id": "old", "state": "failed", "type": "script"},
                {"id": "ok", "state": "passed", "type": "script"}
            ]
        }]"#;
        let jobs = parse_buildkite_recent_failed_jobs(json, "9", 5).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, "old");
        assert_eq!(jobs[0].branch, "main");
        assert_eq!(jobs[0].url, "https://buildkite.com/org/pipe/builds/8#old");
    }

    #[test]
    fn parse_gha_recent_failed_runs_skips_current_run() {
        let json = r#"{"workflow_runs":[
            {"id": 11, "html_url": "https://github.com/o/r/actions/runs/11", "head_branch": "pr-1"},
            {"id": 10, "html_url": "https://github.com/o/r/actions/runs/10", "head_branch": "main"}
        ]}"#;
        let runs = parse_gha_recent_failed_runs(json, Some("11"), 5).unwrap();
        assert_eq!(
            runs,
            vec![(
                "10".into(),
                "https://github.com/o/r/actions/runs/10".into(),
                "main".into()
            )]
        );
        assert_eq!(
            parse_gha_failed_job_ids(
                r#"{"jobs":[{"id": 99, "conclusion": "failure"},{"id": 98, "conclusion": "success"}]}"#
            ),
            vec!["99"]
        );
    }

    #[test]
    fn gha_run_id_parses_without_job_segment() {
        let url = "https://github.com/owner/repo/actions/runs/9988776655";
        assert_eq!(parse_gha_run_id(url).as_deref(), Some("9988776655"));
    }

    #[test]
    fn gha_run_id_returns_none_for_unrelated_url() {
        assert!(parse_gha_run_id("https://buildkite.com/x/y/builds/1").is_none());
    }

    #[test]
    fn gha_job_id_parses_from_canonical_url() {
        let url = "https://github.com/owner/repo/actions/runs/1/job/424242";
        assert_eq!(parse_gha_job_id(url).as_deref(), Some("424242"));
    }

    #[test]
    fn gha_job_id_strips_query_and_fragment() {
        let url = "https://github.com/owner/repo/actions/runs/1/job/424242?check_suite_focus=true#step:3";
        assert_eq!(parse_gha_job_id(url).as_deref(), Some("424242"));
    }

    #[test]
    fn gha_job_id_returns_none_without_job_segment() {
        assert!(parse_gha_job_id("https://github.com/o/r/actions/runs/1").is_none());
    }

    // ---------- parse_trunk_eviction_build ----------------------------------

    fn build_json(
        branch: &str,
        pipeline: &str,
        number: u64,
        web_url: &str,
        job_states: &[(&str, &str)],
    ) -> serde_json::Value {
        serde_json::json!({
            "branch": branch,
            "pipeline": { "slug": pipeline },
            "number": number,
            "web_url": web_url,
            "jobs": job_states.iter().map(|(id, state)| serde_json::json!({"id": id, "state": state, "step_key": format!("{id}-key")})).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn trunk_eviction_build_matches_branch_prefix() {
        let builds = serde_json::json!([build_json(
            "trunk-merge/pr-1007/d772adf2-6ba4-4abb-a3c2-2b785fe08af3",
            "flunge-ci",
            2364,
            "https://buildkite.com/flunge/flunge-ci/builds/2364",
            &[("job-abc", "failed"), ("job-def", "passed")],
        )]);
        let found = parse_trunk_eviction_build(&builds, "trunk-merge/pr-1007/").expect("build found");
        assert_eq!(found.pipeline_slug, "flunge-ci");
        assert_eq!(found.build_number, "2364");
        assert_eq!(found.web_url, "https://buildkite.com/flunge/flunge-ci/builds/2364");
        assert_eq!(found.failed_job_ids, vec!["job-abc".to_owned()]);
        assert_eq!(
            found.failed_job_details,
            vec![TrunkJobDetails {
                label: "job-abc-key".into(),
                step_key: Some("job-abc-key".into())
            }]
        );
    }

    #[test]
    fn trunk_eviction_build_excludes_trunk_temp_branch() {
        // Verified counterexample from the investigation: a `trunk-temp/*`
        // build can fail while the gating `trunk-merge/*` build passes —
        // `trunk-temp/*` must never be mistaken for an eviction signal.
        let builds = serde_json::json!([build_json(
            "trunk-temp/pr-978/d772adf2-6ba4-4abb-a3c2-2b785fe08af3",
            "flunge-ci",
            2282,
            "https://buildkite.com/flunge/flunge-ci/builds/2282",
            &[("job-xyz", "failed")],
        )]);
        assert!(parse_trunk_eviction_build(&builds, "trunk-merge/pr-978/").is_none());
    }

    #[test]
    fn trunk_eviction_build_ignores_other_prs() {
        let builds = serde_json::json!([build_json(
            "trunk-merge/pr-42/uuid-a",
            "flunge-ci",
            1,
            "https://buildkite.com/flunge/flunge-ci/builds/1",
            &[("job-a", "failed")],
        )]);
        assert!(parse_trunk_eviction_build(&builds, "trunk-merge/pr-1007/").is_none());
    }

    #[test]
    fn trunk_eviction_build_takes_first_matching_entry() {
        // Buildkite's default list order is newest-first; the parser takes
        // the first match rather than scanning for a "best" one.
        let builds = serde_json::json!([
            build_json(
                "trunk-merge/pr-1007/uuid-newest",
                "flunge-ci",
                2400,
                "https://buildkite.com/flunge/flunge-ci/builds/2400",
                &[("job-newest", "failed")],
            ),
            build_json(
                "trunk-merge/pr-1007/uuid-older",
                "flunge-ci",
                2364,
                "https://buildkite.com/flunge/flunge-ci/builds/2364",
                &[("job-older", "failed")],
            ),
        ]);
        let found = parse_trunk_eviction_build(&builds, "trunk-merge/pr-1007/").expect("build found");
        assert_eq!(found.build_number, "2400");
    }

    #[test]
    fn trunk_eviction_build_returns_none_for_empty_list() {
        assert!(parse_trunk_eviction_build(&serde_json::json!([]), "trunk-merge/pr-1/").is_none());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn find_trunk_merge_eviction_build_uses_full_coordinates_via_fake_bk() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
if [ "$1" = "api" ] && [ "$2" = "/builds?state[]=failed&state[]=failing&per_page=100&page=1" ]; then
    printf '%s\n' '[{"branch":"trunk-merge/pr-1007/d772adf2","pipeline":{"slug":"flunge-ci"},"number":2364,"web_url":"https://buildkite.com/flunge/flunge-ci/builds/2364","jobs":[{"id":"job-uuid-1","state":"failed"}]}]'
    exit 0
fi
echo "unhandled args: $@" 1>&2
exit 2
"#;
        let script_path = write_script(dir.path(), "bk", script);

        let found = find_trunk_merge_eviction_build(script_path.to_str().unwrap(), 1007)
            .await
            .unwrap()
            .expect("eviction build found");
        assert_eq!(found.pipeline_slug, "flunge-ci");
        assert_eq!(found.build_number, "2364");
        assert_eq!(found.failed_job_ids, vec!["job-uuid-1".to_owned()]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn step_keys_use_org_relative_endpoint_and_reject_other_orgs() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
[ "$1" = "api" ] && [ "$2" = "/pipelines/mono/builds/7" ] || exit 2
printf '%s\n' '{"web_url":"https://buildkite.com/expected/mono/builds/7","jobs":[{"type":"script","id":"one","step_key":"tests"},{"type":"script","id":"two","step_key":"lint"},{"type":"waiter","id":"three","name":"display only"}]}'
"#;
        let path = write_script(dir.path(), "bk", script);
        let binary = path.to_str().unwrap();
        let keys = fetch_buildkite_step_keys(binary, "https://buildkite.com/expected/mono/builds/7#one")
            .await
            .unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys["one"], "tests");
        assert_eq!(keys["two"], "lint");
        assert!(
            fetch_buildkite_step_keys(binary, "https://buildkite.com/other/mono/builds/7")
                .await
                .is_err()
        );
    }

    /// A full first page (100 results) with no branch-prefix match must
    /// fall through to page 2 rather than giving up — the pagination gap
    /// this closes: a busy org can push the episode build past the first
    /// 100 org-wide failed/failing builds.
    #[tokio::test]
    #[cfg(unix)]
    async fn find_trunk_merge_eviction_build_falls_through_to_page_two() {
        let dir = tempfile::tempdir().unwrap();
        let page_one_path = dir.path().join("page1.json");
        // Page 1: exactly 100 non-matching builds (a full page, so the
        // lookup must not stop here). Page 2: the actual match.
        let page_one: Vec<serde_json::Value> = (0..100)
            .map(|i| {
                serde_json::json!({
                    "branch": "unrelated/branch",
                    "pipeline": {"slug": "x"},
                    "number": i,
                    "web_url": "u",
                    "jobs": [],
                })
            })
            .collect();
        std::fs::write(&page_one_path, serde_json::to_string(&page_one).unwrap()).unwrap();

        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "api" ] && [ "$2" = "/builds?state[]=failed&state[]=failing&per_page=100&page=1" ]; then
    cat "{page_one}"
    exit 0
fi
if [ "$1" = "api" ] && [ "$2" = "/builds?state[]=failed&state[]=failing&per_page=100&page=2" ]; then
    printf '%s\n' '[{{"branch":"trunk-merge/pr-1007/d772adf2","pipeline":{{"slug":"flunge-ci"}},"number":2364,"web_url":"https://buildkite.com/flunge/flunge-ci/builds/2364","jobs":[{{"id":"job-uuid-1","state":"failed"}}]}}]'
    exit 0
fi
echo "unhandled args: $@" 1>&2
exit 2
"#,
            page_one = page_one_path.display(),
        );
        let script_path = write_script(dir.path(), "bk", &script);

        let found = find_trunk_merge_eviction_build(script_path.to_str().unwrap(), 1007)
            .await
            .unwrap()
            .expect("eviction build found on page 2");
        assert_eq!(found.build_number, "2364");
    }

    /// No match on any searched page degrades to `Ok(None)` rather than an
    /// error — the caller falls back to generic worker instructions.
    #[tokio::test]
    #[cfg(unix)]
    async fn find_trunk_merge_eviction_build_returns_none_when_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
if [ "$1" = "api" ]; then
    echo "[]"
    exit 0
fi
echo "unhandled args: $@" 1>&2
exit 2
"#;
        let script_path = write_script(dir.path(), "bk", script);

        let found = find_trunk_merge_eviction_build(script_path.to_str().unwrap(), 1007)
            .await
            .unwrap();
        assert!(found.is_none());
    }

    // ---------- tail_lines --------------------------------------------------

    #[test]
    fn tail_lines_returns_all_when_under_limit() {
        assert_eq!(tail_lines("a\nb\nc", 10), "a\nb\nc");
    }

    #[test]
    fn tail_lines_returns_last_n() {
        assert_eq!(tail_lines("a\nb\nc\nd\ne", 2), "d\ne");
    }

    #[test]
    fn tail_lines_zero_returns_empty() {
        assert_eq!(tail_lines("a\nb\nc", 0), "");
    }

    #[test]
    fn tail_lines_handles_trailing_newline() {
        assert_eq!(tail_lines("a\nb\nc\n", 10), "a\nb\nc");
    }

    // ---------- worker_cli_invocation_hint ----------------------------------

    #[test]
    fn buildkite_invocation_hint_embeds_job_id_and_coordinates() {
        let r = BuildkiteLogReader::new("mypipeline", "1329");
        assert_eq!(
            r.worker_cli_invocation_hint("abc-uuid"),
            "bk job log --pipeline mypipeline --build-number 1329 abc-uuid"
        );
    }

    #[test]
    fn gha_invocation_hint_embeds_job_id() {
        let r = GithubActionsLogReader::new();
        assert_eq!(r.worker_cli_invocation_hint("99"), "gh run view --log-failed --job 99");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn gha_log_probe_pins_repo_outside_a_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), "gh", "#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
        let reader = reader_for_with_binaries(
            CiProvider::GithubActions,
            "https://github.com/owner/repo/actions/runs/1/job/2",
            "bk",
            script.to_str().unwrap(),
        );
        let output = reader.read_log_full("2").await.unwrap();
        assert_eq!(output, "run\nview\n--log-failed\n--job\n2\n--repo\nowner/repo\n");
    }

    #[test]
    fn unknown_invocation_hint_is_descriptive() {
        let r = UnknownProviderReader;
        assert!(r.worker_cli_invocation_hint("ignored").contains("no CLI"));
    }

    // ---------- reader_for dispatch -----------------------------------------

    #[tokio::test]
    async fn noop_reader_for_errors_without_spawning() {
        // Hermetic: NoOpCiLogReader never builds a Command, so this stays
        // green whether or not `bk`/`gh` are on PATH.
        let r = noop_reader_for(CiProvider::Buildkite, "https://buildkite.com/o/p/builds/1#j");
        let err = r.read_log_tail("j", 10).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("no-op reader"),
            "expected no-op diagnostic, got: {err:#}"
        );
        assert!(r.read_log_full("j").await.is_err());
        assert!(r.retrigger("j").await.is_err());
        assert!(r.worker_cli_invocation_hint("j").contains("no-op"));
    }

    #[tokio::test]
    async fn fixed_content_reader_returns_canned_tail() {
        let r = FixedContentLogReader::new("line-a\nline-b\nline-c\n");
        assert_eq!(r.read_log_tail("j", 2).await.unwrap(), "line-b\nline-c");
        assert_eq!(r.read_log_full("j").await.unwrap(), "line-a\nline-b\nline-c\n");
        assert_eq!(r.retrigger("run-1").await.unwrap(), "run-1");
    }

    #[tokio::test]
    async fn reader_for_unknown_provider_errors_on_every_method() {
        let r = reader_for(CiProvider::Other, "");
        assert!(r.read_log_tail("j", 10).await.is_err());
        assert!(r.read_log_full("j").await.is_err());
        assert!(r.retrigger("j").await.is_err());
    }

    #[tokio::test]
    async fn reader_for_buildkite_without_coordinates_reports_parse_failure() {
        // No `target_url` match → no (pipeline, build) pair. Falling back to
        // `UnparseableCoordinatesReader` avoids constructing a
        // `BuildkiteLogReader` that would just fail on every call with
        // "failed to resolve a pipeline" (the exact bug this
        // coordinate-threading fixes), and names the real failure cause
        // instead of claiming the provider is unknown.
        let r = reader_for(CiProvider::Buildkite, "https://example.com/not-a-buildkite-url");
        let err = r.read_log_full("j").await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("buildkite log reader unavailable") && msg.contains("could not parse"),
            "expected a parse-failure diagnostic, got: {msg}"
        );
    }

    #[test]
    fn reader_for_buildkite_default_binaries_wire_bk() {
        // Host-independent coverage of the one-line delegation in
        // `reader_for` (`reader_for_with_binaries(provider, target_url, "bk",
        // "gh")`). `worker_cli_invocation_hint` reads `self.binary`, so a
        // swap or typo of either literal now genuinely fails this test
        // instead of only showing up in production. Uses the trait's own
        // `worker_cli_invocation_hint` accessor rather than a spawn, so it's
        // hermetic on all three host states.
        let r = reader_for(
            CiProvider::Buildkite,
            "https://buildkite.com/myorg/mypipeline/builds/1329#job-uuid",
        );
        assert_eq!(
            r.worker_cli_invocation_hint("j"),
            "bk job log --pipeline mypipeline --build-number 1329 j"
        );

        // Pin the coupling itself: a fake binary name must show up verbatim
        // in the hint, proving the hint isn't just a hardcoded "bk" literal.
        let r = reader_for_with_binaries(
            CiProvider::Buildkite,
            "https://buildkite.com/myorg/mypipeline/builds/1329#job-uuid",
            "FAKEBK",
            "gh",
        );
        assert_eq!(
            r.worker_cli_invocation_hint("j"),
            "FAKEBK job log --pipeline mypipeline --build-number 1329 j"
        );
    }

    #[test]
    fn reader_for_github_actions_default_binaries_wire_gh() {
        let r = reader_for(CiProvider::GithubActions, "x");
        assert_eq!(r.worker_cli_invocation_hint("j"), "gh run view --log-failed --job j");

        // Pin the coupling itself: a fake binary name must show up verbatim
        // in the hint, proving the hint isn't just a hardcoded "gh" literal.
        let r = reader_for_with_binaries(CiProvider::GithubActions, "x", "bk", "FAKEGH");
        assert_eq!(
            r.worker_cli_invocation_hint("j"),
            "FAKEGH run view --log-failed --job j"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn reader_for_buildkite_with_canonical_url_builds_working_reader() {
        // Confirms the canonical URL resolves to a real `BuildkiteLogReader`
        // wired with the right coordinates (not the `UnparseableCoordinatesReader`
        // fallback) by routing through a fake `bk` binary and inspecting the
        // coordinates it actually received. This must not shell out to the
        // real `bk` CLI: whether that spawn succeeds, fails to spawn, or
        // fails with an auth/config error depends entirely on host state
        // (installed vs. absent, configured vs. not), none of which this
        // test is about.
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
if [ "$1" = "job" ] && [ "$2" = "log" ]; then
    if [ "$3" != "--pipeline" ] || [ "$5" != "--build-number" ]; then
        echo "missing --pipeline/--build-number flags: $@" 1>&2
        exit 3
    fi
    echo "coordinates: pipeline=$4 build=$6 job=$7"
    exit 0
fi
echo "unhandled args: $@" 1>&2
exit 2
"#;
        let script_path = write_script(dir.path(), "bk", script);

        let r = reader_for_with_binaries(
            CiProvider::Buildkite,
            "https://buildkite.com/myorg/mypipeline/builds/1329#job-uuid",
            script_path.to_str().unwrap(),
            "gh",
        );
        let log = r
            .read_log_full("j")
            .await
            .expect("expected a real BuildkiteLogReader to spawn the fake `bk` successfully");
        assert_eq!(log.trim(), "coordinates: pipeline=mypipeline build=1329 job=j");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn reader_for_github_actions_ignores_target_url() {
        // GithubActionsLogReader doesn't need target_url; confirm dispatch
        // still builds a working (non-fallback) reader regardless of its
        // shape. Routed through a fake `gh` binary (rather than the real
        // CLI) so the assertion doesn't depend on whether the test host has
        // `gh` installed/authenticated, and instead directly checks the
        // constructed reader actually invokes `gh` with the expected args —
        // the `UnknownProviderReader` fallback would never spawn anything.
        let dir = tempfile::tempdir().unwrap();
        let script = "#!/bin/sh\necho \"invoked: $@\"\nexit 0\n";
        let script_path = write_script(dir.path(), "gh", script);

        let r = reader_for_with_binaries(
            CiProvider::GithubActions,
            "not a url at all",
            "bk",
            script_path.to_str().unwrap(),
        );
        let log = r
            .read_log_full("j")
            .await
            .expect("expected a real GithubActionsLogReader to spawn the fake `gh` successfully");
        assert_eq!(log.trim(), "invoked: run view --log-failed --job j");
    }

    // ---------- integration: fake bk / fake gh ------------------------------
    //
    // The Buildkite and GHA impls shell out, so they're covered by
    // integration tests that drop a fake script in a temp dir and
    // point the reader at it. The script switches on its argv and
    // emits canned responses, exactly matching what each CLI prints
    // on success / failure paths.

    #[cfg(unix)]
    mod fake_cli_integration {
        use super::*;

        // ---- Buildkite ----------------------------------------------------

        const FAKE_BK: &str = r#"#!/bin/sh
# Synthetic `bk` for tests. Matches a subset of the real CLI:
#   bk job log --pipeline <slug> --build-number <n> <job-id>
#   bk build retry <build-id>
if [ "$1" = "job" ] && [ "$2" = "log" ]; then
    # Reject the bare form (no --pipeline/--build-number): this is the
    # exact shape that fails with "Error: failed to resolve a pipeline"
    # against the real CLI when cwd isn't a repo checkout, so the fake
    # enforces that callers always supply the coordinate flags.
    if [ "$3" != "--pipeline" ] || [ "$5" != "--build-number" ]; then
        echo "missing --pipeline/--build-number flags: $@" 1>&2
        exit 3
    fi
    printf '%s\n' \
        'preamble line 1' \
        'preamble line 2' \
        'TEST FAILED at frob_bar_test.rs:42' \
        'last meaningful line' \
        "coordinates: pipeline=$4 build=$6 job=$7"
    exit 0
fi
if [ "$1" = "api" ] && [ "$2" = "/pipelines/mypipeline/builds/123/rebuild" ] && [ "$3" = "--method" ] && [ "$4" = "PUT" ]; then
    echo '{"number":124,"web_url":"https://buildkite.com/myorg/mypipeline/builds/124"}'
    exit 0
fi
if [ "$1" = "fail-on-purpose" ]; then
    echo "synthetic stderr" 1>&2
    exit 7
fi
echo "unhandled args: $@" 1>&2
exit 2
"#;

        #[tokio::test]
        async fn buildkite_read_log_full_returns_stdout() {
            let dir = tempfile::tempdir().unwrap();
            let bk = write_script(dir.path(), "bk", FAKE_BK);
            let reader = BuildkiteLogReader::with_binary(bk.to_str().unwrap(), "mypipeline", "1329");
            let log = reader.read_log_full("any-job-uuid").await.unwrap();
            assert!(log.contains("TEST FAILED at frob_bar_test.rs:42"));
            assert!(log.contains("preamble line 1"));
        }

        #[tokio::test]
        async fn buildkite_read_log_full_passes_pipeline_and_build_number() {
            // Regression test for the "failed to resolve a pipeline" defect:
            // confirms the coordinates given at construction time actually
            // reach the `bk` invocation, not just that some command runs.
            let dir = tempfile::tempdir().unwrap();
            let bk = write_script(dir.path(), "bk", FAKE_BK);
            let reader = BuildkiteLogReader::with_binary(bk.to_str().unwrap(), "mypipeline", "1329");
            let log = reader.read_log_full("job-uuid-456").await.unwrap();
            assert!(
                log.contains("coordinates: pipeline=mypipeline build=1329 job=job-uuid-456"),
                "pipeline/build coordinates missing from invocation: {log}"
            );
        }

        #[tokio::test]
        async fn buildkite_read_log_tail_trims_to_n_lines() {
            let dir = tempfile::tempdir().unwrap();
            let bk = write_script(dir.path(), "bk", FAKE_BK);
            let reader = BuildkiteLogReader::with_binary(bk.to_str().unwrap(), "mypipeline", "1329");
            let tail = reader.read_log_tail("any-job-uuid", 2).await.unwrap();
            assert_eq!(
                tail,
                "last meaningful line\ncoordinates: pipeline=mypipeline build=1329 job=any-job-uuid"
            );
        }

        #[tokio::test]
        async fn buildkite_retrigger_returns_new_build_id() {
            let dir = tempfile::tempdir().unwrap();
            let bk = write_script(dir.path(), "bk", FAKE_BK);
            let reader = BuildkiteLogReader::with_binary(bk.to_str().unwrap(), "mypipeline", "1329");
            let id = reader.retrigger("123").await.unwrap();
            assert_eq!(id, "https://buildkite.com/myorg/mypipeline/builds/124");
        }

        #[tokio::test]
        async fn buildkite_propagates_nonzero_exit_with_stderr() {
            let dir = tempfile::tempdir().unwrap();
            // Use a script that always exits 7 with a stderr message,
            // regardless of args. Easier than threading a "fail" mode
            // through the multi-arg script.
            let body = "#!/bin/sh\necho 'unauthorized' 1>&2\nexit 7\n";
            let bk = write_script(dir.path(), "bk-fails", body);
            let reader = BuildkiteLogReader::with_binary(bk.to_str().unwrap(), "mypipeline", "1329");
            let err = reader.read_log_full("j").await.unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("exit"), "missing exit code in: {msg}");
            assert!(msg.contains("unauthorized"), "missing stderr in: {msg}");
        }

        #[tokio::test]
        async fn buildkite_missing_binary_errors() {
            let reader = BuildkiteLogReader::with_binary("/definitely/not/a/real/bk-xyz", "mypipeline", "1329");
            let err = reader.read_log_full("j").await.unwrap_err();
            assert!(format!("{err:#}").contains("failed to spawn"));
        }

        // ---- GitHub Actions ---------------------------------------------

        const FAKE_GH: &str = r#"#!/bin/sh
# Synthetic `gh` for tests. Matches:
#   gh run view --log-failed --job <job-id>
#   gh run rerun <run-id> --failed
if [ "$1" = "run" ] && [ "$2" = "view" ]; then
    printf '%s\n' \
        '2026-05-15T10:00:00Z my-job: starting' \
        '2026-05-15T10:00:01Z my-job: assertion failed' \
        '2026-05-15T10:00:02Z my-job: exiting with code 1'
    exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "rerun" ]; then
    # Real `gh` prints a short confirmation; we mimic that.
    echo "Created workflow_dispatch event for failing jobs of run $3"
    exit 0
fi
echo "unhandled args: $@" 1>&2
exit 2
"#;

        #[tokio::test]
        async fn gha_read_log_full_returns_stdout() {
            let dir = tempfile::tempdir().unwrap();
            let gh = write_script(dir.path(), "gh", FAKE_GH);
            let reader = GithubActionsLogReader::with_binary(gh.to_str().unwrap());
            let log = reader.read_log_full("99").await.unwrap();
            assert!(log.contains("assertion failed"));
        }

        #[tokio::test]
        async fn gha_read_log_tail_trims_to_n_lines() {
            let dir = tempfile::tempdir().unwrap();
            let gh = write_script(dir.path(), "gh", FAKE_GH);
            let reader = GithubActionsLogReader::with_binary(gh.to_str().unwrap());
            let tail = reader.read_log_tail("99", 1).await.unwrap();
            assert_eq!(tail, "2026-05-15T10:00:02Z my-job: exiting with code 1");
        }

        #[tokio::test]
        async fn gha_retrigger_returns_same_run_id() {
            let dir = tempfile::tempdir().unwrap();
            let gh = write_script(dir.path(), "gh", FAKE_GH);
            let reader = GithubActionsLogReader::with_binary(gh.to_str().unwrap());
            let id = reader.retrigger("99887766").await.unwrap();
            assert_eq!(id, "99887766");
        }

        #[tokio::test]
        async fn gha_propagates_nonzero_exit() {
            let dir = tempfile::tempdir().unwrap();
            let body = "#!/bin/sh\necho 'auth required' 1>&2\nexit 4\n";
            let gh = write_script(dir.path(), "gh-fails", body);
            let reader = GithubActionsLogReader::with_binary(gh.to_str().unwrap());
            let err = reader.read_log_full("99").await.unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("auth required"), "stderr missing: {msg}");
        }
    }

    // ---------- Buildkite build / job records --------------------------------

    const BUILD_JSON: &str = r#"{
        "number": 21619,
        "branch": "boss/exec_18ded62e4bfc9058_21c",
        "state": "running",
        "web_url": "https://buildkite.com/flunge/mono/builds/21619",
        "jobs": [
            {"type": "waiter", "id": "w1"},
            {"type": "trigger", "id": "trig", "name": "downstream", "step_key": "trigger-downstream",
             "state": "passed"},
            {"type": "script", "id": "01a15a8c-97ac-4218-a4c3-e2d4edcfa502", "name": ":white_check_mark: checks",
             "step_key": "checks", "state": "failed", "exit_status": 1, "signal_reason": null,
             "retried": true, "retries_count": 0, "retry_source": null},
            {"type": "script", "id": "new-job", "name": ":white_check_mark: checks", "step_key": "checks",
             "state": "running", "exit_status": null, "signal_reason": null, "retried": false,
             "retries_count": 1, "retry_source": {"job_id": "01a15a8c-97ac-4218-a4c3-e2d4edcfa502", "retry_type": "manual"}},
            {"type": "script", "id": "lost", "name": ":bazel: bazel-build-test", "state": "failed",
             "exit_status": -1, "signal_reason": "agent_stop", "retried": false, "retries_count": 0}
        ]
    }"#;

    #[test]
    fn api_path_is_org_relative_and_drops_the_job_fragment() {
        assert_eq!(
            buildkite_build_api_path("https://buildkite.com/flunge/mono/builds/21619#job-uuid").unwrap(),
            "/pipelines/mono/builds/21619"
        );
        assert!(buildkite_build_api_path("https://example.com/x").is_err());
        assert!(buildkite_build_api_path("https://buildkite.com/flunge/mono/jobs/1").is_err());
    }

    #[test]
    fn parse_build_keeps_every_job_with_structured_fields() {
        let build =
            parse_buildkite_build(BUILD_JSON, "https://buildkite.com/flunge/mono/builds/21619#new-job").unwrap();
        assert_eq!(build.number, 21619);
        assert_eq!(build.branch, "boss/exec_18ded62e4bfc9058_21c");
        assert_eq!(build.jobs.len(), 5, "trigger and waiter jobs are kept");
        assert_eq!(
            build.script_jobs().map(|j| j.id.as_str()).collect::<Vec<_>>(),
            vec!["01a15a8c-97ac-4218-a4c3-e2d4edcfa502", "new-job", "lost"]
        );
        assert_eq!(build.job("w1").unwrap().job_type, "waiter");
        assert_eq!(build.job("trig").unwrap().job_type, "trigger");
        let original = build.job("01a15a8c-97ac-4218-a4c3-e2d4edcfa502").unwrap();
        assert_eq!(original.job_type, "script");
        assert_eq!(original.outcome.state, "failed");
        assert_eq!(original.outcome.exit_status, Some(1));
        assert!(original.retry.superseded);
        assert_eq!(original.step_key.as_deref(), Some("checks"));
        let retry = build.job("new-job").unwrap();
        assert!(!retry.retry.superseded);
        assert_eq!(
            retry.retry.source_job_id.as_deref(),
            Some("01a15a8c-97ac-4218-a4c3-e2d4edcfa502")
        );
        let lost = build.job("lost").unwrap();
        assert_eq!(lost.outcome.exit_status, Some(-1));
        assert_eq!(lost.outcome.signal_reason.as_deref(), Some("agent_stop"));
    }

    #[test]
    fn parse_build_rejects_another_organizations_echo() {
        assert!(parse_buildkite_build(BUILD_JSON, "https://buildkite.com/other/mono/builds/21619").is_err());
    }

    #[test]
    fn untyped_job_counts_as_script() {
        let json = r#"{
            "number": 1,
            "branch": "main",
            "state": "failed",
            "web_url": "https://buildkite.com/flunge/mono/builds/1",
            "jobs": [{"id": "untyped", "name": "checks", "state": "failed"}]
        }"#;
        let build = parse_buildkite_build(json, "https://buildkite.com/flunge/mono/builds/1").unwrap();
        assert!(build.job("untyped").unwrap().is_script());
        assert_eq!(build.script_jobs().count(), 1);
    }

    #[test]
    fn step_keys_include_keyed_trigger_jobs() {
        let url = "https://buildkite.com/flunge/mono/builds/21619";
        let keys = parse_buildkite_step_keys(BUILD_JSON, url).unwrap();
        assert_eq!(
            keys.get("01a15a8c-97ac-4218-a4c3-e2d4edcfa502").map(String::as_str),
            Some("checks")
        );
        assert_eq!(keys.get("new-job").map(String::as_str), Some("checks"));
        assert_eq!(keys.get("trig").map(String::as_str), Some("trigger-downstream"));
        assert!(!keys.contains_key("lost"), "unkeyed script jobs are omitted");
        assert!(!keys.contains_key("w1"), "waiters without a step_key are omitted");
        assert_eq!(keys.len(), 3);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn fetch_build_and_retry_job_drive_the_cli_with_exact_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
if [ "$1" = "api" ] && [ "$2" = "/pipelines/mono/builds/7" ]; then
    printf '%s\n' '{"number":7,"branch":"feature","state":"failed","web_url":"https://buildkite.com/flunge/mono/builds/7","jobs":[{"type":"script","id":"j1","state":"failed","exit_status":3}]}'
    exit 0
fi
if [ "$1" = "api" ] && [ "$2" = "/pipelines/mono/builds/7/rebuild" ] && [ "$3" = "--method" ] && [ "$4" = "PUT" ]; then
    echo '{"number":8,"web_url":"https://buildkite.com/flunge/mono/builds/8"}'
    exit 0
fi
if [ "$1" = "job" ] && [ "$2" = "retry" ] && [ "$3" = "--yes" ] && [ "$4" = "--no-input" ] && [ "$5" = "j1" ]; then
    echo "Retried job j1 -> https://buildkite.com/flunge/mono/builds/7#j2"
    exit 0
fi
echo "unhandled args: $@" 1>&2
exit 2
"#;
        let path = write_script(dir.path(), "bk", script);
        let binary = path.to_str().unwrap();
        let build = fetch_buildkite_build(binary, "https://buildkite.com/flunge/mono/builds/7#j1")
            .await
            .unwrap();
        assert_eq!(build.branch, "feature");
        assert_eq!(build.job("j1").unwrap().outcome.exit_status, Some(3));

        let out = retry_buildkite_job(binary, "j1").await.unwrap();
        assert!(out.ends_with("#j2"), "{out}");
        assert!(retry_buildkite_job(binary, "other").await.is_err());
        assert!(retry_buildkite_job(binary, "  ").await.is_err());
        let reader = reader_for_with_binaries(
            CiProvider::Buildkite,
            "https://buildkite.com/flunge/mono/builds/7",
            binary,
            "unused-gh",
        );
        assert!(reader.retrigger("7").await.unwrap().contains("builds/8"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn github_actions_reader_is_blocked_while_paused_without_blocking_buildkite() {
        let dir = tempfile::tempdir().unwrap();
        let gh_marker = dir.path().join("gh-called");
        let gh_path = write_script(
            dir.path(),
            "gh",
            &format!("#!/bin/sh\ntouch '{}'\necho ok\n", gh_marker.display()),
        );
        let bk_path = write_script(dir.path(), "bk", "#!/bin/sh\necho 'buildkite log line'\n");

        let gha = GithubActionsLogReader::with_binary(gh_path.to_str().unwrap()).with_repository("spinyfin/mono");
        let bk = BuildkiteLogReader::with_binary(bk_path.to_str().unwrap(), "mono", "42");

        boss_github::with_github_traffic_enabled_for_test(false, async {
            for res in [
                gha.read_log_tail("123", 10).await.map(|_| ()),
                gha.list_recent_failed_jobs().await.map(|_| ()),
                gha.read_host("123").await.map(|_| ()),
                gha.retrigger("456").await.map(|_| ()),
            ] {
                let err = res.expect_err("GitHub Actions reader must fail fast when paused");
                assert!(boss_github::is_github_paused(&err), "expected paused error: {err:#}");
            }
            assert!(!gh_marker.exists(), "gh binary must not run while paused");

            let bk_log = bk
                .read_log_tail("job-1", 10)
                .await
                .expect("Buildkite reader must remain usable while GitHub is paused");
            assert!(bk_log.contains("buildkite log line"));
        })
        .await;
    }
}

#[cfg(test)]
mod verification_identity_tests {
    #[test]
    fn step_key_is_resolved_by_job_id_never_by_display_label() {
        let build = r#"{"web_url":"url","jobs":[{"type":"script","id":"other","step_key":"frontend"},{"type":"script","id":"failed","name":"Friendly label","step_key":"mac-app-build"},{"type":"script","id":"unkeyed","name":"label-only"},{"type":"waiter","id":"wait","step_key":""},{"type":"trigger","id":"trig","step_key":"trigger-downstream"}]}"#;
        let keys = super::parse_buildkite_step_keys(build, "url").unwrap();
        assert_eq!(keys["failed"], "mac-app-build");
        assert_eq!(keys["trig"], "trigger-downstream");
        assert!(!keys.contains_key("absent"));
        assert!(!keys.contains_key("unkeyed"));
        assert!(!keys.contains_key("wait"));
    }
}
