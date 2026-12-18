//! Fresh CI observations for queue repair delivery. No worker JSON can mint
//! this proof; it travels separately into the proposal transaction.

use anyhow::{Context, Result, ensure};
use boss_github::gh_runner::GhRunner;
use boss_protocol::{QueueCiEvidence, RunDoneOutcome, RunDoneProposalPayload};
use serde_json::Value;

use crate::{CiRemediation, WorkDb, queue_ci_evidence};

/// Resolve the GitHub result URL back to the provider's stable job identity.
#[async_trait::async_trait]
pub trait QueueCiJobVerifier: Send + Sync {
    async fn verify_job(&self, url: &str, job_key: &str, verified_head_sha: &str) -> Result<()>;
    /// Step key of `job_id` in the captured build, for captures whose
    /// identity lookup failed when the failure was recorded.
    async fn step_key(&self, build_url: &str, job_id: &str) -> Result<Option<String>>;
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
        resolve_unkeyed_jobs: bool,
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
            std::time::Duration::from_secs(30),
            verify(github, jobs, &attempt, evidence, resolve_unkeyed_jobs),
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
    resolve_unkeyed_jobs: bool,
) -> Result<VerifiedQueueCi> {
    let (owner, repo, _) = boss_github::pr_url::parse_pr_url_parts(&attempt.pr_url).context("invalid PR URL")?;
    let prefix = format!("repos/{owner}/{repo}");
    let pr_path = format!("{prefix}/pulls/{}", attempt.pr_number);
    let main_path = format!("{prefix}/git/ref/heads/main");
    let pr = get(github, &pr_path).await?;
    let main = get(github, &main_path).await?;
    verify_refs(&pr, &main, evidence)?;
    let comparison = get(
        github,
        &boss_github::compare::gh_compare_endpoint(
            &format!("{owner}/{repo}"),
            &evidence.main_sha,
            &evidence.verified_head_sha,
        ),
    )
    .await?;
    ensure!(
        matches!(comparison["status"].as_str(), Some("ahead" | "identical")),
        "Current main is not an ancestor of the verified head; rebase and push again"
    );
    let commit_path = format!("{prefix}/commits/{}", evidence.verified_head_sha);
    let statuses = pages(github, &format!("{commit_path}/status"), "statuses").await?;
    let checks = pages(github, &format!("{commit_path}/check-runs?filter=latest"), "check_runs").await?;
    let captured: Vec<Value> = serde_json::from_str(&attempt.failed_checks)?;
    ensure!(
        !captured.is_empty(),
        "Resolve the failing queue jobs before using head CI evidence"
    );
    for check in captured {
        let key = captured_job_key(jobs, &check, resolve_unkeyed_jobs).await?;
        for url in passing_job_urls(&check, &key, &statuses, &checks)? {
            jobs.verify_job(url, &key, &evidence.verified_head_sha).await?;
        }
    }
    // A push or main advancement during the lookup invalidates the observation.
    verify_refs(&get(github, &pr_path).await?, &get(github, &main_path).await?, evidence)?;
    Ok(VerifiedQueueCi {
        attempt_id: attempt.id.clone(),
        failed_checks: attempt.failed_checks.clone(),
        evidence_json: serde_json::to_string(evidence)?,
        observed_at: std::time::Instant::now(),
    })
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

fn verify_refs(pr: &Value, main: &Value, evidence: &QueueCiEvidence) -> Result<()> {
    ensure!(
        pr["state"] == "open" && pr["base"]["ref"] == "main",
        "CI proof requires an open PR against main"
    );
    ensure!(
        pr["head"]["sha"] == evidence.verified_head_sha,
        "Verified head is not the pushed PR head"
    );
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
async fn captured_job_key(jobs: &dyn QueueCiJobVerifier, captured: &Value, resolve_unkeyed: bool) -> Result<String> {
    if let Some(key) = captured["job_key"].as_str().filter(|key| !key.is_empty()) {
        return Ok(key.to_owned());
    }
    ensure!(resolve_unkeyed, "CI proof requires a captured stable Buildkite job key");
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
