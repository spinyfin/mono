//! Fresh CI observations for queue repair delivery. No worker JSON can mint
//! this proof; it travels separately into the proposal transaction.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use boss_github::gh_runner::GhRunner;
use boss_protocol::{QueueCiEvidence, RunDoneOutcome, RunDoneProposalPayload};
use serde_json::Value;

use crate::{CiRemediation, WorkDb, queue_ci_evidence};

/// Extra reads of the PR while GitHub has not computed `mergeable` yet.
const MERGEABILITY_RETRIES: u32 = 3;
const MERGEABILITY_RETRY_DELAY: Duration = Duration::from_secs(2);
const CONFLICTING: &str = "GitHub reports the PR as conflicting; rebase, resolve the conflicts and push again";

/// Resolve the GitHub result URL back to the provider's stable job identity.
#[async_trait::async_trait]
pub trait QueueCiJobVerifier: Send + Sync {
    async fn verify_job(&self, url: &str, job_key: &str, verified_head_sha: &str) -> Result<()>;
    /// Step key of `job_id` in the captured build, for captures whose
    /// identity lookup failed when the failure was recorded.
    async fn step_key(&self, build_url: &str, job_id: &str) -> Result<Option<String>>;
    /// The commit a captured build tested.
    async fn build_commit(&self, build_url: &str) -> Result<String>;
}

pub struct VerifiedQueueCi {
    attempt_id: String,
    failed_checks: String,
    evidence_json: String,
    observed_at: std::time::Instant,
}

impl VerifiedQueueCi {
    pub(crate) fn covers(&self, attempt: &CiRemediation, evidence: &QueueCiEvidence) -> bool {
        self.attempt_id == attempt.id
            && self.failed_checks == attempt.failed_checks
            && serde_json::to_string(evidence).is_ok_and(|json| json == self.evidence_json)
            && self.observed_at.elapsed() < std::time::Duration::from_secs(60)
    }
}

impl WorkDb {
    /// Network I/O is outside the database lock. Exact local evidence keeps
    /// its existing path; only a delivered queue repair needs this alternative.
    pub async fn prepare_queue_ci_success(
        &self,
        execution_id: &str,
        payload_json: &str,
        github: &dyn GhRunner,
        jobs: &dyn QueueCiJobVerifier,
        accept_advanced_main: bool,
    ) -> Result<Option<VerifiedQueueCi>> {
        let payload: RunDoneProposalPayload = serde_json::from_str(payload_json)?;
        if payload.outcome != RunDoneOutcome::Delivered {
            return Ok(None);
        }
        let attempt = {
            let conn = self.connect()?;
            queue_ci_evidence::attempt_for_execution(&conn, execution_id)?
        };
        let Some(attempt) = attempt.filter(queue_ci_evidence::queue_ci_verification_required) else {
            return Ok(None);
        };
        if queue_ci_evidence::validate(&attempt, payload.queue_ci_evidence.as_ref()).is_ok() {
            return Ok(None);
        }
        let evidence = payload
            .queue_ci_evidence
            .as_ref()
            .context(queue_ci_evidence::REQUIRED)?;
        tokio::time::timeout(
            Duration::from_secs(30),
            verify(github, jobs, &attempt, evidence, accept_advanced_main),
        )
        .await
        .context("timed out checking current head CI; retry after provider access recovers")?
        .map(Some)
    }
}

async fn get(github: &dyn GhRunner, path: &str) -> Result<Value> {
    github
        .rest_get(path, None)
        .await
        .map(|response| response.body)
        .map_err(|error| anyhow::anyhow!("GitHub {path}: {}", error.message))
}

async fn verify(
    github: &dyn GhRunner,
    jobs: &dyn QueueCiJobVerifier,
    attempt: &CiRemediation,
    evidence: &QueueCiEvidence,
    accept_advanced_main: bool,
) -> Result<VerifiedQueueCi> {
    let (owner, repo, _) = boss_github::pr_url::parse_pr_url_parts(&attempt.pr_url).context("invalid PR URL")?;
    let repo_slug = format!("{owner}/{repo}");
    let prefix = format!("repos/{repo_slug}");
    let pr_path = format!("{prefix}/pulls/{}", attempt.pr_number);
    let main_path = format!("{prefix}/git/ref/heads/main");
    let captured: Vec<Value> = serde_json::from_str(&attempt.failed_checks)?;
    ensure!(
        !captured.is_empty(),
        "Resolve the failing queue jobs before using head CI evidence"
    );
    let pr = get(github, &pr_path).await?;
    verify_pr(&pr, evidence)?;
    let main = get(github, &main_path).await?;
    if accept_advanced_main {
        verify_mergeable(github, &pr_path, pr).await?;
        let tip = main["object"]["sha"].as_str().context("missing origin/main SHA")?;
        verify_main_sha(github, jobs, &repo_slug, attempt, &captured, evidence, tip).await?;
    } else {
        verify_main_is_current(&main, evidence)?;
    }
    ensure!(
        is_ancestor(github, &repo_slug, &evidence.main_sha, &evidence.verified_head_sha).await?,
        "`main_sha` is not an ancestor of the verified head; rebase and push again"
    );
    let commit_path = format!("{prefix}/commits/{}", evidence.verified_head_sha);
    let statuses = pages(github, &format!("{commit_path}/status"), "statuses").await?;
    let checks = pages(github, &format!("{commit_path}/check-runs?filter=latest"), "check_runs").await?;
    for check in captured {
        let key = captured_job_key(jobs, &check).await?;
        for url in passing_job_urls(&check, &key, &statuses, &checks)? {
            jobs.verify_job(url, &key, &evidence.verified_head_sha).await?;
        }
    }
    // A push during the lookup invalidates the observation, as does a
    // conflict; without `accept_advanced_main`, so does any `main` advance.
    let pr = get(github, &pr_path).await?;
    verify_pr(&pr, evidence)?;
    if accept_advanced_main {
        ensure!(pr["mergeable"] != false, CONFLICTING);
    } else {
        verify_main_is_current(&get(github, &main_path).await?, evidence)?;
    }
    Ok(VerifiedQueueCi {
        attempt_id: attempt.id.clone(),
        failed_checks: attempt.failed_checks.clone(),
        evidence_json: serde_json::to_string(evidence)?,
        observed_at: std::time::Instant::now(),
    })
}

/// GitHub computes `mergeable` after the fact, so a push or a `main` advance
/// leaves it null for a moment.
async fn verify_mergeable(github: &dyn GhRunner, pr_path: &str, mut pr: Value) -> Result<()> {
    for _ in 0..MERGEABILITY_RETRIES {
        if !pr["mergeable"].is_null() {
            break;
        }
        tokio::time::sleep(MERGEABILITY_RETRY_DELAY).await;
        pr = get(github, pr_path).await?;
    }
    match pr["mergeable"].as_bool() {
        Some(true) => Ok(()),
        Some(false) => bail!(CONFLICTING),
        None => bail!("GitHub has not finished computing whether the PR is mergeable; declare delivery again shortly"),
    }
}

/// `main_sha` must be a `main` commit holding the failed queue build's base.
/// The current tip always is one; an older commit is checked with GitHub.
async fn verify_main_sha(
    github: &dyn GhRunner,
    jobs: &dyn QueueCiJobVerifier,
    repo_slug: &str,
    attempt: &CiRemediation,
    captured: &[Value],
    evidence: &QueueCiEvidence,
    tip: &str,
) -> Result<()> {
    if evidence.main_sha == tip {
        return Ok(());
    }
    ensure!(
        is_ancestor(github, repo_slug, &evidence.main_sha, tip).await?,
        "`main_sha` is not a commit on origin/main; set it to the main commit the head is based on"
    );
    // The queue commit itself stands in where no base was recorded: it shares
    // the same history with main.
    let base = match attempt
        .queue_base_sha
        .as_deref()
        .or(attempt.before_commit_sha.as_deref())
    {
        Some(sha) => sha.to_owned(),
        None => failed_build_commit(jobs, captured).await?,
    };
    // A queue build stacked on other queued changes starts from a commit that
    // may never reach main; a repair can only hold the part of it that has.
    let comparison = compare(github, repo_slug, &base, tip).await?;
    let landed = comparison["merge_base_commit"]["sha"]
        .as_str()
        .context("GitHub compare returned no merge base")?;
    ensure!(
        is_ancestor(github, repo_slug, landed, &evidence.main_sha).await?,
        "The head does not include the failed queue build's base (`{landed}` on main); rebase onto current origin/main and push again"
    );
    Ok(())
}

async fn failed_build_commit(jobs: &dyn QueueCiJobVerifier, captured: &[Value]) -> Result<String> {
    const UNKNOWN: &str =
        "cannot identify the failed queue build's commit; rebase onto current origin/main and push again";
    let url = captured
        .iter()
        .find_map(|check| check["target_url"].as_str())
        .context(UNKNOWN)?;
    jobs.build_commit(url.split('#').next().unwrap_or(url))
        .await
        .context(UNKNOWN)
}

async fn compare(github: &dyn GhRunner, repo_slug: &str, base: &str, head: &str) -> Result<Value> {
    get(
        github,
        &boss_github::compare::gh_compare_endpoint(repo_slug, base, head),
    )
    .await
}

async fn is_ancestor(github: &dyn GhRunner, repo_slug: &str, ancestor: &str, head: &str) -> Result<bool> {
    let comparison = compare(github, repo_slug, ancestor, head).await?;
    Ok(matches!(comparison["status"].as_str(), Some("ahead" | "identical")))
}

async fn pages(github: &dyn GhRunner, path: &str, field: &str) -> Result<Vec<Value>> {
    let mut results = Vec::new();
    for page in 1.. {
        let separator = if path.contains('?') { '&' } else { '?' };
        let value = get(github, &format!("{path}{separator}per_page=100&page={page}")).await?;
        let entries = value[field].as_array().context("missing CI results")?;
        results.extend(entries.iter().cloned());
        if entries.len() < 100 {
            return Ok(results);
        }
    }
    unreachable!()
}

fn verify_pr(pr: &Value, evidence: &QueueCiEvidence) -> Result<()> {
    ensure!(
        pr["state"] == "open" && pr["base"]["ref"] == "main",
        "CI proof requires an open PR against main"
    );
    ensure!(
        pr["head"]["sha"] == evidence.verified_head_sha,
        "Verified head is not the pushed PR head"
    );
    Ok(())
}

fn verify_main_is_current(main: &Value, evidence: &QueueCiEvidence) -> Result<()> {
    ensure!(
        main["object"]["sha"] == evidence.main_sha,
        "main_sha is not current origin/main; rebase and push again"
    );
    Ok(())
}

/// The captured job's stable `pipeline/step` key. Capture leaves it unset
/// when the build's identity lookup failed; resolve it again from the
/// captured build, else from the engine-captured status context, which
/// Buildkite publishes as `buildkite/<pipeline>/<step>`. Either way
/// `verify_job` still requires that step to pass in full on the head build.
async fn captured_job_key(jobs: &dyn QueueCiJobVerifier, captured: &Value) -> Result<String> {
    if let Some(key) = captured["job_key"].as_str().filter(|key| !key.is_empty()) {
        return Ok(key.to_owned());
    }
    let url = captured["target_url"].as_str().unwrap_or_default();
    let pipeline = boss_github::buildkite_url::pipeline(url)
        .and_then(|source| source.rsplit('/').next())
        .context("missing captured Buildkite pipeline")?;
    let job_id = captured["provider_job_id"]
        .as_str()
        .or_else(|| url.split_once('#').map(|(_, id)| id))
        .filter(|id| !id.is_empty());
    if let Some(id) = job_id {
        let build_url = url.split('#').next().unwrap_or(url);
        match jobs.step_key(build_url, id).await {
            Ok(Some(step)) => return Ok(format!("{pipeline}/{step}")),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                ?error,
                "captured Buildkite job identity unresolved; using its status context"
            ),
        }
    }
    let key = captured["name"]
        .as_str()
        .and_then(|name| name.strip_prefix("buildkite/"))
        .filter(|key| {
            key.split_once('/')
                .is_some_and(|(p, step)| p == pipeline && !step.is_empty() && !step.contains('/'))
        })
        .context("CI proof requires a stable Buildkite job key for the captured job")?;
    Ok(key.to_owned())
}

fn passing_job_urls<'a>(
    captured: &Value,
    key: &str,
    statuses: &'a [Value],
    checks: &'a [Value],
) -> Result<Vec<&'a str>> {
    // Map queue steps to the status context published by their head equivalent. A
    // display label or a worker-supplied URL alone cannot identify the job.
    let source = captured["target_url"]
        .as_str()
        .and_then(boss_github::buildkite_url::pipeline)
        .context("missing captured Buildkite pipeline")?;
    let (pipeline, _) = key.split_once('/').context("invalid captured job key")?;
    ensure!(
        source.rsplit('/').next() == Some(pipeline),
        "captured job key and pipeline differ"
    );
    let name = format!(
        "buildkite/{}",
        boss_engine_storage_values::ci_contract::head_status_key(key)
    );
    let matching_statuses: Vec<_> = statuses.iter().filter(|status| status["context"] == name).collect();
    let matching_checks: Vec<_> = checks.iter().filter(|check| check["name"] == name).collect();
    ensure!(
        !matching_statuses.is_empty() || !matching_checks.is_empty(),
        "No head CI result for {name}"
    );
    ensure!(
        matching_statuses.iter().all(|status| {
            status["state"] == "success"
                && status["target_url"]
                    .as_str()
                    .and_then(boss_github::buildkite_url::pipeline)
                    == Some(source)
        }) && matching_checks.iter().all(|check| {
            check["status"] == "completed"
                && check["conclusion"] == "success"
                && check["app"]["slug"] == "buildkite"
                && check["details_url"]
                    .as_str()
                    .and_then(boss_github::buildkite_url::pipeline)
                    == Some(source)
        }),
        "The same CI job {name} has not passed on the rebased head"
    );
    Ok(matching_statuses
        .iter()
        .filter_map(|status| status["target_url"].as_str())
        .chain(matching_checks.iter().filter_map(|check| check["details_url"].as_str()))
        .collect())
}

#[cfg(test)]
#[path = "queue_ci_success_tests.rs"]
mod tests;
