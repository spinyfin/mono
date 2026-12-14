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
    let known_head = expected_head_sha.filter(|head| !head.is_empty()).unwrap_or("");
    let probe = match client.probe(pr_url).await {
        Ok(probe) => probe,
        Err(err) => return Err(fill_unanswered_head(err, known_head)),
    };
    let head_sha = expected_head_sha
        .filter(|s| !s.is_empty())
        .unwrap_or(&probe.head_ref_oid)
        .to_owned();
    orchestrate_probed(client, pr_url, &probe, &head_sha)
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
            not_before: unanswered.not_before,
        }
        .into();
    }
    if let Some(MergeFailure::NotAnswered(message)) = err.downcast_ref::<MergeFailure>() {
        return MergeNotAnswered {
            message: message.clone(),
            head_sha: (!head.is_empty()).then(|| head.to_owned()),
            not_before: None,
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
) -> Result<DirectMergeSuccess> {
    validate_probe(probe, head_sha)?;
    if !ready(probe) {
        // Do not arm auto-merge over known failed required checks.
        if let Ok(checks) = client.checks(pr_url).await {
            reject_failed_checks(&checks)?;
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

/// Live GitHub probe used by head-bound automatic-origin submission.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct AutomaticGithubProbe {
    pub node_id: String,
    pub head_ref_oid: String,
    pub merge_state_status: String,
    pub mergeable: String,
    pub state: String,
    pub is_draft: bool,
    pub review_decision: Option<String>,
    pub has_merge_queue: bool,
    pub existing_queue_entry_id: Option<String>,
}

/// Injectable GitHub transport for head-bound automatic-origin submission.
/// Deliberately exposes ONLY `enqueuePullRequest(expectedHeadOid)` and direct
/// squash merge (`MergeMode::Direct`) — never `enablePullRequestAutoMerge` or
/// `gh pr merge --auto`.
#[async_trait]
pub(super) trait AutomaticGithubClient: Send + Sync {
    async fn probe_automatic(&self, pr_url: &str) -> Result<AutomaticGithubProbe>;
    async fn checks(&self, pr_url: &str) -> Result<Vec<serde_json::Value>>;
    async fn enqueue_pull_request(&self, pull_request_id: &str, expected_head_oid: &str) -> Result<String>;
    async fn merge_direct(&self, pr_url: &str, head_sha: &str) -> Result<(), MergeFailure>;
}

pub(super) struct GithubAutomaticClient<'a> {
    pub runner: &'a dyn boss_github::gh_runner::GhRunner,
}

impl GithubAutomaticClient<'_> {
    async fn graphql(&self, query: &str, vars: &[(&str, &str)]) -> Result<serde_json::Value> {
        let value = gh_scope(callers::MERGE_WHEN_READY, self.runner.graphql(query, vars, None))
            .await
            .map_err(|err| {
                let message = err.message;
                if is_transient_gh_failure(&message) {
                    anyhow::Error::new(MergeNotAnswered::new(message))
                } else {
                    MergeFailure::classify(&message).into()
                }
            })?;
        if let Some(errors) = value.get("errors") {
            let text = errors.to_string();
            if is_transient_gh_failure(&text) {
                return Err(MergeNotAnswered::new(text).into());
            }
            return Err(MergeFailure::classify(&text).into());
        }
        Ok(value)
    }
}

#[async_trait]
impl AutomaticGithubClient for GithubAutomaticClient<'_> {
    async fn probe_automatic(&self, pr_url: &str) -> Result<AutomaticGithubProbe> {
        let (owner, repo, number) =
            boss_github::pr_url::parse_pr_url_parts(pr_url).ok_or_else(|| anyhow!("invalid PR URL: {pr_url}"))?;
        let rate_limit = boss_gh_telemetry::RATE_LIMIT_SELECTION;
        let query = format!(
            "query($owner:String!,$repo:String!,$number:Int!){{ {rate_limit} repository(owner:$owner,name:$repo){{ pullRequest(number:$number){{ id state isDraft headRefOid baseRefName mergeable mergeStateStatus reviewDecision mergeQueue {{ id }} mergeQueueEntry {{ id }} }} }} }}"
        );
        let number = number.to_string();
        let value = self
            .graphql(&query, &[("owner", owner), ("repo", repo), ("number", &number)])
            .await?;
        parse_automatic_github_probe(&value)
    }

    async fn checks(&self, pr_url: &str) -> Result<Vec<serde_json::Value>> {
        required_check_buckets(pr_url).await
    }

    async fn enqueue_pull_request(&self, pull_request_id: &str, expected_head_oid: &str) -> Result<String> {
        let query = "mutation($pullRequestId:ID!,$expectedHeadOid:GitObjectID!){ enqueuePullRequest(input:{pullRequestId:$pullRequestId,expectedHeadOid:$expectedHeadOid}){ mergeQueueEntry { id } } }";
        let value = self
            .graphql(
                query,
                &[
                    ("pullRequestId", pull_request_id),
                    ("expectedHeadOid", expected_head_oid),
                ],
            )
            .await?;
        value
            .pointer("/data/enqueuePullRequest/mergeQueueEntry/id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("GitHub enqueuePullRequest omitted mergeQueueEntry.id"))
    }

    async fn merge_direct(&self, pr_url: &str, head_sha: &str) -> Result<(), MergeFailure> {
        run_merge_command(pr_url, head_sha, MergeMode::Direct).await
    }
}

pub(super) fn parse_automatic_github_probe(value: &serde_json::Value) -> Result<AutomaticGithubProbe> {
    let pr = value
        .pointer("/data/repository/pullRequest")
        .filter(|v| v.is_object())
        .ok_or(MergeFailure::IncompletePr)?;
    let required_str = |field: &str| {
        pr.get(field)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(MergeFailure::IncompletePr)
    };
    let head_ref_oid = pr
        .get("headRefOid")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or(MergeFailure::MissingHead)?;
    let has_merge_queue = pr
        .get("mergeQueue")
        .is_some_and(|queue| !queue.is_null() && queue.get("id").and_then(serde_json::Value::as_str).is_some());
    let existing_queue_entry_id = pr
        .pointer("/mergeQueueEntry/id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(AutomaticGithubProbe::builder()
        .node_id(required_str("id")?)
        .head_ref_oid(head_ref_oid)
        .merge_state_status(required_str("mergeStateStatus")?)
        .mergeable(required_str("mergeable")?)
        .state(required_str("state")?)
        .is_draft(pr.get("isDraft").and_then(serde_json::Value::as_bool).unwrap_or(true))
        .maybe_review_decision(
            pr.get("reviewDecision")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        )
        .has_merge_queue(has_merge_queue)
        .maybe_existing_queue_entry_id(existing_queue_entry_id)
        .build())
}

/// Submit an automatic-origin GitHub merge strictly bound to `expected_head_sha`,
/// after verifying all required checks have passed on that head.
///
/// Never arms GitHub auto-merge (`enablePullRequestAutoMerge` / `--auto`):
/// - Queue-backed branches use `enqueuePullRequest(expectedHeadOid)`.
/// - Non-queue branches use `gh pr merge --squash --match-head-commit <sha>` without `--auto`.
pub(super) async fn orchestrate_automatic_head_bound(
    client: &dyn AutomaticGithubClient,
    pr_url: &str,
    expected_head_sha: &str,
) -> Result<AutomaticGithubSubmitReceipt> {
    if expected_head_sha.trim().is_empty() {
        return Err(MergeFailure::MissingHead.into());
    }
    let probe = client
        .probe_automatic(pr_url)
        .await
        .map_err(|err| fill_unanswered_head(err, expected_head_sha))?;
    if probe.head_ref_oid != expected_head_sha {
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
    if probe.review_decision.as_deref() == Some("REVIEW_REQUIRED") {
        return Err(MergeFailure::ReviewRequired.into());
    }
    if probe.mergeable == "CONFLICTING" || probe.merge_state_status == "DIRTY" {
        return Err(MergeFailure::Conflict.into());
    }
    if probe.merge_state_status == "BEHIND" {
        return Err(MergeFailure::BehindBase.into());
    }
    if probe.mergeable != "MERGEABLE" {
        return Err(MergeFailure::BranchRules.into());
    }
    if !matches!(probe.merge_state_status.as_str(), "CLEAN" | "UNSTABLE" | "HAS_HOOKS") {
        return Err(MergeFailure::BranchRules.into());
    }
    let checks = client
        .checks(pr_url)
        .await
        .map_err(|err| fill_unanswered_head(err, expected_head_sha))?;
    reject_failed_checks(&checks)?;
    if checks.iter().any(|check| check["bucket"] == "pending") {
        return Err(MergeFailure::Pending.into());
    }
    if checks
        .iter()
        .any(|check| !matches!(check["bucket"].as_str(), Some("pass" | "skipping")))
    {
        return Err(MergeFailure::RequiredChecksUnconfirmed.into());
    }

    if probe.has_merge_queue {
        if let Some(entry_id) = probe.existing_queue_entry_id {
            return Ok(AutomaticGithubSubmitReceipt {
                head_sha: expected_head_sha.to_owned(),
                queue_entry_id: Some(entry_id),
                merged_immediately: false,
            });
        }
        let entry_id = client
            .enqueue_pull_request(&probe.node_id, expected_head_sha)
            .await
            .map_err(|err| fill_unanswered_head(err, expected_head_sha))?;
        return Ok(AutomaticGithubSubmitReceipt {
            head_sha: expected_head_sha.to_owned(),
            queue_entry_id: Some(entry_id),
            merged_immediately: false,
        });
    }

    client
        .merge_direct(pr_url, expected_head_sha)
        .await
        .map_err(|err| fill_unanswered_head(err.into(), expected_head_sha))?;
    Ok(AutomaticGithubSubmitReceipt {
        head_sha: expected_head_sha.to_owned(),
        queue_entry_id: None,
        merged_immediately: true,
    })
}

#[cfg(test)]
#[path = "merge_orchestration_tests.rs"]
mod tests;

#[cfg(test)]
mod automatic_tests {
    use super::*;
    use std::sync::Mutex;

    struct StubAutomaticClient {
        probe: AutomaticGithubProbe,
        checks: Vec<serde_json::Value>,
        enqueued: Mutex<Vec<(String, String)>>,
        merged_direct: Mutex<Vec<(String, String)>>,
    }

    impl StubAutomaticClient {
        fn new(probe: AutomaticGithubProbe, checks: Vec<serde_json::Value>) -> Self {
            Self {
                probe,
                checks,
                enqueued: Mutex::new(Vec::new()),
                merged_direct: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl AutomaticGithubClient for StubAutomaticClient {
        async fn probe_automatic(&self, _pr_url: &str) -> Result<AutomaticGithubProbe> {
            Ok(self.probe.clone())
        }

        async fn checks(&self, _pr_url: &str) -> Result<Vec<serde_json::Value>> {
            Ok(self.checks.clone())
        }

        async fn enqueue_pull_request(&self, pull_request_id: &str, expected_head_oid: &str) -> Result<String> {
            self.enqueued
                .lock()
                .unwrap()
                .push((pull_request_id.to_owned(), expected_head_oid.to_owned()));
            Ok("MQE_AUTO_1".to_owned())
        }

        async fn merge_direct(&self, pr_url: &str, head_sha: &str) -> Result<(), MergeFailure> {
            self.merged_direct
                .lock()
                .unwrap()
                .push((pr_url.to_owned(), head_sha.to_owned()));
            Ok(())
        }
    }

    fn green_probe(has_merge_queue: bool) -> AutomaticGithubProbe {
        AutomaticGithubProbe::builder()
            .node_id("PR_NODE_1")
            .head_ref_oid("1111111111111111111111111111111111111111")
            .merge_state_status("CLEAN")
            .mergeable("MERGEABLE")
            .state("OPEN")
            .is_draft(false)
            .review_decision("APPROVED")
            .has_merge_queue(has_merge_queue)
            .build()
    }

    fn green_checks() -> Vec<serde_json::Value> {
        vec![serde_json::json!({
            "name": "ci/build",
            "bucket": "pass",
            "state": "SUCCESS"
        })]
    }

    #[tokio::test]
    async fn auto_merge_orchestration_enqueues_with_expected_head_when_queue_exists() {
        let client = StubAutomaticClient::new(green_probe(true), green_checks());
        let receipt = orchestrate_automatic_head_bound(
            &client,
            "https://github.com/spinyfin/mono/pull/42",
            "1111111111111111111111111111111111111111",
        )
        .await
        .unwrap();
        assert_eq!(receipt.queue_entry_id.as_deref(), Some("MQE_AUTO_1"));
        assert!(!receipt.merged_immediately);
        assert_eq!(
            *client.enqueued.lock().unwrap(),
            vec![(
                "PR_NODE_1".to_owned(),
                "1111111111111111111111111111111111111111".to_owned()
            )]
        );
        assert!(client.merged_direct.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn auto_merge_orchestration_merges_directly_when_no_merge_queue() {
        let client = StubAutomaticClient::new(green_probe(false), green_checks());
        let receipt = orchestrate_automatic_head_bound(
            &client,
            "https://github.com/spinyfin/mono/pull/42",
            "1111111111111111111111111111111111111111",
        )
        .await
        .unwrap();
        assert!(receipt.queue_entry_id.is_none());
        assert!(receipt.merged_immediately);
        assert!(client.enqueued.lock().unwrap().is_empty());
        assert_eq!(client.merged_direct.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn auto_merge_orchestration_refuses_pending_checks_or_head_drift() {
        let pending_checks = vec![serde_json::json!({
            "name": "ci/build",
            "bucket": "pending",
            "state": "PENDING"
        })];
        let client = StubAutomaticClient::new(green_probe(true), pending_checks);
        let err = orchestrate_automatic_head_bound(
            &client,
            "https://github.com/spinyfin/mono/pull/42",
            "1111111111111111111111111111111111111111",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("checks"), "{err:#}");
        assert!(client.enqueued.lock().unwrap().is_empty());
        assert!(client.merged_direct.lock().unwrap().is_empty());

        let drifted = StubAutomaticClient::new(green_probe(true), green_checks());
        let err = orchestrate_automatic_head_bound(
            &drifted,
            "https://github.com/spinyfin/mono/pull/42",
            "2222222222222222222222222222222222222222",
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<MergeFailure>(),
            Some(&MergeFailure::HeadChanged),
            "{err:#}"
        );
        assert!(drifted.enqueued.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn auto_merge_orchestration_rejects_unknown_mergeability_and_blocked_state_on_queue_path() {
        for (mergeable, merge_state) in [("UNKNOWN", "CLEAN"), ("MERGEABLE", "BLOCKED")] {
            let mut probe = green_probe(true);
            probe.mergeable = mergeable.to_owned();
            probe.merge_state_status = merge_state.to_owned();
            let client = StubAutomaticClient::new(probe, green_checks());
            let err = orchestrate_automatic_head_bound(
                &client,
                "https://github.com/spinyfin/mono/pull/42",
                "1111111111111111111111111111111111111111",
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<MergeFailure>(),
                Some(&MergeFailure::BranchRules),
                "mergeable={mergeable}, merge_state={merge_state}: {err:#}"
            );
            assert!(client.enqueued.lock().unwrap().is_empty());
        }
    }
}
