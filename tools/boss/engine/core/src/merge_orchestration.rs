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
    orchestrate_with_guard(
        client,
        pr_url,
        expected_head_sha,
        boss_engine_merge_poller::merge_mutation_rate_limit_guard_enabled(),
    )
    .await
}

async fn orchestrate_with_guard(
    client: &dyn MergeClient,
    pr_url: &str,
    expected_head_sha: Option<&str>,
    rate_limit_guard_enabled: bool,
) -> Result<DirectMergeSuccess> {
    let known_head = expected_head_sha.filter(|head| !head.is_empty()).unwrap_or("");
    let probe = match client.probe(pr_url).await {
        Ok(probe) => probe,
        Err(err) => return Err(fill_unanswered_head(err, known_head)),
    };
    let head_sha = expected_head_sha
        .filter(|s| !s.is_empty())
        .unwrap_or(&probe.head_ref_oid)
        .to_owned();
    orchestrate_probed(client, pr_url, &probe, &head_sha, rate_limit_guard_enabled)
        .await
        .map_err(|err| fill_unanswered_head(err, &head_sha))
}

fn fill_unanswered_head(err: anyhow::Error, head: &str) -> anyhow::Error {
    if let Some(unanswered) = err.downcast_ref::<MergeNotAnswered>()
        && unanswered.head_sha.is_none()
        && !head.is_empty()
    {
        return MergeNotAnswered {
            message: unanswered.to_string(),
            head_sha: Some(head.to_owned()),
        }
        .into();
    }
    if let Some(MergeFailure::NotAnswered(message)) = err.downcast_ref::<MergeFailure>() {
        return MergeNotAnswered {
            message: message.clone(),
            head_sha: (!head.is_empty()).then(|| head.to_owned()),
        }
        .into();
    }
    err
}

async fn orchestrate_probed(
    client: &dyn MergeClient,
    pr_url: &str,
    probe: &MergeProbe,
    head_sha: &str,
    rate_limit_guard_enabled: bool,
) -> Result<DirectMergeSuccess> {
    validate_probe(probe, head_sha)?;
    if !ready(probe) {
        // Do not arm auto-merge over known failed required checks.
        match client.checks(pr_url).await {
            Ok(checks) => reject_failed_checks(&checks)?,
            Err(err)
                if rate_limit_guard_enabled
                    && matches!(err.downcast_ref::<MergeFailure>(), Some(MergeFailure::NotAnswered(_))) =>
            {
                return Err(err);
            }
            Err(_) => {}
        }
    }
    let accepted = match command_error::attempt_merge(ready(probe), |mode| client.merge(pr_url, head_sha, mode)).await {
        Ok(accepted) => accepted,
        Err(failure) => return Err(settle_refusal(client, pr_url, head_sha, failure).await),
    };
    if !accepted {
        // A policy refusal alone does not prove checks are pending. Refresh
        // after both commands before promising an engine-owned continuation.
        if verify_waiting_for_checks(client, pr_url, head_sha).await? {
            return Err(WaitingForChecks {
                head_sha: head_sha.to_owned(),
            }
            .into());
        }
        // CI finished during verification. Honour the now-ready merge.
        match client.merge(pr_url, head_sha, MergeMode::Direct).await {
            Ok(()) => {}
            Err(MergeFailure::Pending) => {
                // Checks may have restarted during the final direct attempt.
                if verify_waiting_for_checks(client, pr_url, head_sha).await? {
                    return Err(WaitingForChecks {
                        head_sha: head_sha.to_owned(),
                    }
                    .into());
                }
                return Err(MergeFailure::BranchRules.into());
            }
            Err(err) => return Err(err.into()),
        }
    }

    Ok(DirectMergeSuccess {
        head_sha: head_sha.to_owned(),
    })
}

/// GitHub computes mergeability lazily, so a probe taken just before the
/// request can be stale (`UNKNOWN`, or even `MERGEABLE` before a base-branch
/// move) for a PR that does conflict, and the refusal that follows may not
/// name the conflict. Ask again once the request has made GitHub settle, so a
/// conflict is reported as one rather than as a generic refusal the person
/// cannot act on.
///
/// When the fresh state still has not settled the outcome cannot depend on
/// timing or on a second press: the request is held as a durable pending
/// request ([`MergeabilityUnsettled`]), which the merge poller reconciles
/// against the PR's state on every pass, starting conflict resolution if it
/// turns out to conflict without pausing with a misleading pending-checks
/// banner.
async fn settle_refusal(
    client: &dyn MergeClient,
    pr_url: &str,
    head_sha: &str,
    failure: MergeFailure,
) -> anyhow::Error {
    let refusal_may_hide_conflict = matches!(failure, MergeFailure::Other | MergeFailure::BranchRules);
    if refusal_may_hide_conflict && let Ok(settled) = client.probe(pr_url).await {
        if is_conflicting(&settled) {
            return conflict_with_probe(&settled, head_sha);
        }
        if settled.mergeable == "UNKNOWN" && settled.head_ref_oid == head_sha && settled.state == "OPEN" {
            return MergeabilityUnsettled {
                head_sha: head_sha.to_owned(),
            }
            .into();
        }
    }
    failure.into()
}

fn conflict_with_probe(probe: &MergeProbe, head_sha: &str) -> anyhow::Error {
    anyhow::Error::new(MergeFailure::Conflict).context(MergeConflictObserved {
        head_sha: head_sha.to_owned(),
        base_ref_name: probe.base_ref_name.clone().filter(|b| !b.is_empty()),
    })
}

fn is_conflicting(probe: &MergeProbe) -> bool {
    probe.mergeable == "CONFLICTING" || probe.merge_state_status == "DIRTY"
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
    if probe.is_draft {
        return Err(MergeFailure::Draft.into());
    }
    if probe.review_decision.as_deref() == Some("CHANGES_REQUESTED") {
        return Err(MergeFailure::ChangesRequested.into());
    }
    if is_conflicting(probe) {
        return Err(conflict_with_probe(probe, head_sha));
    }
    Ok(())
}

#[cfg(test)]
#[path = "merge_orchestration_tests.rs"]
mod tests;
