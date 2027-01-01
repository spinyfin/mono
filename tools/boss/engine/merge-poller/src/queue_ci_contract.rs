//! Snapshot product-declared verification requirements before minting an attempt.
//! BOSS_CI_VERIFICATION.json on main maps pipeline/step keys to required runs.
//! Each run has a kind (lint/build/test), tool (bazel/project), and exact command.
//! Every declared run is required; command strings are data, never executed here.

use anyhow::{Context, Result};
use std::collections::BTreeMap;

pub(crate) use boss_engine_storage_values::ci_contract::{Kind, RequiredRun, Tool, validate_contract};

// Check the legacy field types while storage consumes the policy crate directly.
const _: fn(&RequiredRun) -> (&Kind, &Tool) = |run| (&run.kind, &run.tool);

#[async_trait::async_trait]
pub trait ContractFetcher: Send + Sync {
    async fn config(&self, pr_url: &str) -> Result<Option<String>>;
    async fn step_keys(&self, url: &str) -> Result<BTreeMap<String, String>>;
}

pub struct ProviderFetcher;

#[async_trait::async_trait]
impl ContractFetcher for ProviderFetcher {
    async fn config(&self, pr_url: &str) -> Result<Option<String>> {
        let (owner, repo, _) = boss_github::pr_url::parse_pr_url_parts(pr_url).context("invalid PR URL")?;
        Ok(tokio::time::timeout(
            std::time::Duration::from_secs(10),
            boss_github::contents::fetch_repo_file(owner, repo, "BOSS_CI_VERIFICATION.json", "main"),
        )
        .await
        .context("contract fetch timed out")??)
    }

    async fn step_keys(&self, url: &str) -> Result<BTreeMap<String, String>> {
        boss_ci_log_reader::fetch_buildkite_step_keys("bk", url).await
    }
}

#[async_trait::async_trait]
impl boss_work_db::queue_ci_success::QueueCiJobVerifier for ProviderFetcher {
    async fn verify_job(&self, url: &str, job_key: &str, verified_head_sha: &str) -> Result<()> {
        let build = boss_ci_log_reader::fetch_buildkite_build("bk", url).await?;
        verify_passed_step(&build, url, job_key, verified_head_sha)
    }

    async fn step_key(&self, build_url: &str, job_id: &str) -> Result<Option<String>> {
        let keys = tokio::time::timeout(std::time::Duration::from_secs(10), self.step_keys(build_url))
            .await
            .context("Buildkite step lookup timed out")??;
        Ok(keys.get(job_id).cloned())
    }
}

fn verify_passed_step(
    build: &boss_ci_log_reader::BuildkiteBuild,
    url: &str,
    job_key: &str,
    verified_head_sha: &str,
) -> Result<()> {
    anyhow::ensure!(
        build.commit == verified_head_sha,
        "Buildkite build commit differs from verified head"
    );
    let (pipeline, _step) = job_key.split_once('/').context("invalid captured job key")?;
    anyhow::ensure!(
        boss_ci_log_reader::parse_buildkite_pipeline_slug(url).as_deref() == Some(pipeline),
        "CI pipeline differs from captured job"
    );
    // Buildkite retains an `if: false` native job as `broken` on PR builds.
    // Select the branch equivalent before checking every shard of that step.
    let branch_step_present = build
        .script_jobs()
        .any(|job| job.step_key.as_deref() == Some("mac-app-build-branch") && !job.retry.superseded);
    let step = boss_engine_storage_values::ci_contract::head_step_key(job_key, branch_step_present)
        .context("invalid captured job key")?;
    if let Some((_, id)) = url.split_once('#') {
        anyhow::ensure!(
            build.job(id).is_some_and(|job| job.step_key.as_deref() == Some(step)),
            "CI result links to a different Buildkite step"
        );
    }
    let jobs: Vec<_> = build
        .script_jobs()
        .filter(|job| job.step_key.as_deref() == Some(step) && !job.retry.superseded)
        .collect();
    anyhow::ensure!(
        !jobs.is_empty()
            && jobs.iter().all(|job| job.outcome.state == "passed"
                && job.outcome.exit_status == Some(0)
                && (boss_engine_storage_values::ci_contract::head_status_key(job_key) != "mono/mac-app-build"
                    || job.command.as_deref() == Some(".buildkite/steps/mac-app-build.sh"))),
        "Captured Buildkite step {job_key} has not passed in full on the pushed head"
    );
    Ok(())
}

pub(crate) async fn snapshot_with(fetcher: &dyn ContractFetcher, pr_url: &str, encoded_checks: &str) -> Result<String> {
    if encoded_checks == "[]" {
        return Ok(encoded_checks.to_owned());
    }
    let Some(config) = fetcher.config(pr_url).await? else {
        return Ok(encoded_checks.to_owned());
    };
    let contracts: BTreeMap<String, Vec<RequiredRun>> = serde_json::from_str(&config)?;
    if contracts.is_empty() {
        return Ok(encoded_checks.to_owned());
    }
    for runs in contracts.values() {
        validate_contract(runs)?;
    }
    let mut checks: Vec<serde_json::Value> = serde_json::from_str(encoded_checks)?;
    let mut builds = BTreeMap::new();
    for check in &mut checks {
        check
            .as_object_mut()
            .context("invalid failed check")?
            .remove("verification");

        // Only Buildkite has a stable declaration identity. Actions job IDs
        // identify one run, not a job a product can declare ahead of time.
        if check["provider"] != "buildkite" {
            continue;
        }
        if let Some(key) = check["job_key"].as_str().map(str::to_owned) {
            attach(check, &key, &contracts)?;
            continue;
        }
        let (Some(url), Some(id)) = (check["target_url"].as_str(), check["provider_job_id"].as_str()) else {
            continue;
        };
        let Some(pipeline) = boss_ci_log_reader::parse_buildkite_pipeline_slug(url) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let build_url = url.split('#').next().unwrap_or(url);
        if !builds.contains_key(build_url) {
            // Cache errors too: a degraded build is fetched only once and
            // leaves its jobs unresolved without dropping resolved siblings.
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), fetcher.step_keys(build_url)).await;
            let keys = match result {
                Ok(Ok(keys)) => keys,
                result => {
                    tracing::warn!(?result, "queue CI identity unresolved; using heuristic verification");
                    BTreeMap::new()
                }
            };
            builds.insert(build_url.to_owned(), keys);
        }
        let Some(step) = builds[build_url].get(id) else {
            continue;
        };
        attach(check, &format!("{pipeline}/{step}"), &contracts)?;
    }
    Ok(serde_json::to_string(&checks)?)
}

fn attach(check: &mut serde_json::Value, key: &str, contracts: &BTreeMap<String, Vec<RequiredRun>>) -> Result<()> {
    check["job_key"] = key.into();
    if let Some(runs) = contracts.get(key) {
        check["verification"] = serde_json::to_value(runs)?;
    }
    Ok(())
}

pub(crate) use boss_engine_storage_values::attention_kinds::QUEUE_CI_CONTRACT_ERROR_ATTENTION_KIND as SNAPSHOT_ERROR_ATTENTION_KIND;

pub(crate) async fn surface_error(
    db: &crate::work::WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    candidate: &crate::work::PendingMergeCheck,
    error: &anyhow::Error,
) {
    // Polling may retry after configuration or credentials are repaired; one
    // open attention is enough to keep the failed capture visible meanwhile.
    // Re-raising it ties it to the rejection that just failed; the card reads
    // an attention raised before a rejection as belonging to an earlier one.
    let result = (|| -> Result<Option<boss_protocol::WorkAttentionItem>> {
        if db
            .reraise_open_work_item_attention(&candidate.work_item_id, SNAPSHOT_ERROR_ATTENTION_KIND)?
            .is_some()
        {
            return Ok(None);
        }
        Ok(Some(db.create_attention_item(boss_protocol::CreateAttentionItemInput {
            execution_id: None,
            work_item_id: Some(candidate.work_item_id.clone()),
            kind: SNAPSHOT_ERROR_ATTENTION_KIND.to_owned(),
            status: None,
            title: "Queue CI verification contract could not be captured".to_owned(),
            body_markdown: format!("Capture for {} failed: {error:#}. Check BOSS_CI_VERIFICATION.json on main and provider access, then re-check the dequeued PR. No remediation attempt was spent.", candidate.pr_url),
            resolved_at: None,
        })?))
    })();
    match result {
        Ok(Some(item)) => {
            publisher
                .publish_frontend_event_on_product(
                    &candidate.product_id,
                    boss_protocol::FrontendEvent::AttentionItemCreated { item },
                )
                .await
        }
        Ok(None) => {}
        Err(err) => tracing::error!(?err, "could not surface queue CI contract failure"),
    }
    publisher
        .publish_work_item_changed(
            &candidate.product_id,
            &candidate.work_item_id,
            "queue_ci_contract_error",
        )
        .await;
}

#[cfg(test)]
#[path = "queue_ci_contract_tests.rs"]
pub(crate) mod tests;

/// External dependencies for queue failure detection, separate from events.
#[derive(Clone, Copy)]
pub struct DetectionContext<'a> {
    pub publisher: &'a dyn boss_execution_contracts::ExecutionPublisher,
    pub fetcher: &'a dyn ContractFetcher,
}

/// What became of an attempt to put a failed queue construction's unchanged
/// head back into GitHub's merge queue under its standing merge request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueRequeueSubmission {
    /// GitHub accepted the submission and the merge-intent bookkeeping now
    /// tracks it.
    Submitted,
    /// The request is still active but its base is being updated first. The
    /// standing request will submit after the update; nothing was queued now.
    HeldForBaseUpdate,
    /// No active request asked by a person stands for this head.
    NoActiveRequest,
    /// GitHub accepted the submission, but the request ended while the call
    /// was in flight. The merge was disarmed and must not be recorded as a
    /// live queue entry.
    RequestEnded,
}

/// The engine's existing standing-merge-request submission path, used to put
/// the same PR head back into GitHub's queue after a first failed queue
/// construction. Implementations must reuse the merge-intent resubmit path
/// rather than inventing a second enqueue mechanism.
#[async_trait::async_trait]
pub trait QueueRequeuer: Send + Sync {
    /// Submit `pr_head_sha` for `candidate` under its active merge request.
    /// An error means GitHub was called and did not accept (or the accepted
    /// merge could not be recorded), so the caller must fall back to the
    /// ordinary repair path.
    async fn requeue_same_head(
        &self,
        work_db: &boss_work_db::WorkDb,
        candidate: &boss_work_db::PendingMergeCheck,
        pr_head_sha: &str,
    ) -> Result<QueueRequeueSubmission>;
}

/// Per-observation inputs that can enable a single requeue. Absent inputs
/// mean the legacy repair path is the only safe choice.
#[derive(Clone, Copy, Default)]
pub struct QueueRequeueContext<'a> {
    pub requeuer: Option<&'a dyn QueueRequeuer>,
    pub current_probe: Option<&'a boss_observation_contracts::PrLifecycleProbe>,
    /// GitHub's timeline-event timestamp. Distinct dequeue observations of
    /// the same queue commit remain distinct failures.
    pub event_created_at: Option<&'a str>,
}

/// Fetcher for a product that declares no queue CI contract, so detection
/// proceeds with the checks as the provider reported them.
#[cfg(any(test, feature = "test-support"))]
pub struct NoContractFetcher;

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl ContractFetcher for NoContractFetcher {
    async fn config(&self, _: &str) -> Result<Option<String>> {
        Ok(None)
    }

    async fn step_keys(&self, _: &str) -> Result<BTreeMap<String, String>> {
        Ok(BTreeMap::new())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_context(publisher: &dyn boss_execution_contracts::ExecutionPublisher) -> DetectionContext<'_> {
    DetectionContext {
        publisher,
        fetcher: &NoContractFetcher,
    }
}
