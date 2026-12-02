//! Probe and verify merge readiness through one injectable GitHub boundary.
use super::*;

#[async_trait]
pub(super) trait MergeClient: Send + Sync {
    async fn probe(&self, pr_url: &str) -> Result<MergeProbe>;
    async fn checks(&self, pr_url: &str) -> Result<Vec<serde_json::Value>>;
    async fn merge(&self, pr_url: &str, head: &str, mode: MergeMode) -> Result<(), MergeFailure>;
}

pub(super) struct GithubMergeClient;
#[async_trait]
impl MergeClient for GithubMergeClient {
    async fn probe(&self, pr_url: &str) -> Result<MergeProbe> {
        probe_merge_state(pr_url).await
    }
    async fn checks(&self, pr_url: &str) -> Result<Vec<serde_json::Value>> {
        required_check_buckets(pr_url).await
    }
    async fn merge(&self, pr_url: &str, head: &str, mode: MergeMode) -> Result<(), MergeFailure> {
        run_merge_command(pr_url, head, mode).await
    }
}

fn ready(probe: &MergeProbe) -> bool {
    matches!(probe.merge_state_status.as_str(), "CLEAN" | "UNSTABLE" | "HAS_HOOKS")
}

pub(super) async fn orchestrate(
    client: &dyn MergeClient,
    pr_url: &str,
    expected_head_sha: Option<&str>,
) -> Result<DirectMergeSuccess> {
    let probe = client.probe(pr_url).await?;
    let head_sha = expected_head_sha
        .filter(|s| !s.is_empty())
        .unwrap_or(&probe.head_ref_oid)
        .to_owned();
    validate_probe(&probe, &head_sha)?;
    if !ready(&probe) {
        // Do not arm auto-merge over known failed required checks.
        if let Ok(checks) = client.checks(pr_url).await {
            reject_failed_checks(&checks)?;
        }
    }
    let accepted = command_error::attempt_merge(ready(&probe), |mode| client.merge(pr_url, &head_sha, mode)).await?;
    if !accepted {
        // A policy refusal alone does not prove checks are pending. Refresh
        // after both commands before promising an engine-owned continuation.
        if verify_waiting_for_checks(client, pr_url, &head_sha).await? {
            return Err(WaitingForChecks { head_sha }.into());
        }
        // CI finished during verification. Honour the now-ready merge.
        match client.merge(pr_url, &head_sha, MergeMode::Direct).await {
            Ok(()) => {}
            Err(MergeFailure::Pending) => {
                // Checks may have restarted during the final direct attempt.
                if verify_waiting_for_checks(client, pr_url, &head_sha).await? {
                    return Err(WaitingForChecks { head_sha }.into());
                }
                return Err(MergeFailure::BranchRules.into());
            }
            Err(err) => return Err(err.into()),
        }
    }

    Ok(DirectMergeSuccess { head_sha })
}

async fn verify_waiting_for_checks(client: &dyn MergeClient, pr_url: &str, head_sha: &str) -> Result<bool> {
    let probe = client.probe(pr_url).await?;
    validate_probe(&probe, head_sha)?;
    let checks = client.checks(pr_url).await?;
    reject_failed_checks(&checks)?;
    let pending = checks.iter().any(|check| check["bucket"] == "pending");
    if !pending && probe.review_decision.as_deref() == Some("REVIEW_REQUIRED") {
        return Err(MergeFailure::ReviewRequired.into());
    }
    // Checks may finish after the state probe. Retry the direct command even
    // when that earlier probe still said BLOCKED.
    Ok(pending)
}

fn validate_probe(probe: &MergeProbe, head_sha: &str) -> Result<()> {
    if probe.head_ref_oid != head_sha {
        return Err(MergeFailure::HeadChanged.into());
    }
    if probe.state != "OPEN" {
        return Err(MergeFailure::Closed.into());
    }
    if probe.mergeable == "CONFLICTING" {
        return Err(MergeFailure::Conflict.into());
    }
    if probe.is_draft {
        return Err(MergeFailure::Draft.into());
    }
    if probe.review_decision.as_deref() == Some("CHANGES_REQUESTED") {
        return Err(MergeFailure::ChangesRequested.into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "merge_orchestration_tests.rs"]
mod tests;
