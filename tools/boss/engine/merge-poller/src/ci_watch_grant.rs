//! Human-granted extra CI-fix attempt after automatic repair is exhausted.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::TaskStatus;
use serde::Serialize;

use super::{
    ci_revision_description, fetch_and_store_log_excerpt, maybe_spawn_ci_revision, resolve_ci_log_reader_factory,
};
use crate::blocking_signal::{self, SignalKind};
#[cfg(not(test))]
use crate::probe::MergeProbe;
use crate::work::{
    CiRemediation, CiRemediationInsertInput, PendingMergeCheck, PrOpenState, PrStateChecker, WorkDb, WorkItem,
};
#[cfg(not(test))]
use crate::{OpenPrCiStatus, PrLifecycleState};
use crate::{RequiredCheckFailure, stored_pr_number};

/// Matches the pre-spawn detailed-gather timeout in `maybe_spawn_ci_revision`.
const GRANT_GATHER_TIMEOUT: Duration = Duration::from_secs(45);

/// Outcome of a human-granted extra CI-fix attempt.
#[derive(Debug, Clone)]
pub struct GrantedCiFixAttempt {
    pub attempt: CiRemediation,
    pub revision_task_id: String,
}

/// Grant one extra CI-fix revision after automatic repair is exhausted.
///
/// Records the attempt as human-granted (the automatic budget is unchanged),
/// seeds the attempt from the PR's current head and failing checks, copies
/// previous-attempt outcomes into the revision brief, and reuses
/// [`maybe_spawn_ci_revision`]. Refuses when a CI-fix revision is already live,
/// the parent is not exhausted, or the PR is no longer revisable.
pub async fn grant_ci_fix_attempt(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    work_item_id: &str,
) -> Result<GrantedCiFixAttempt> {
    let item = work_db.get_work_item(work_item_id)?;
    let task = match &item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        WorkItem::Product(_) | WorkItem::Project(_) => {
            bail!("work item {work_item_id:?} is not a PR-owning task")
        }
    };
    let pr_url = task
        .pr_url
        .clone()
        .ok_or_else(|| anyhow::anyhow!("work item {work_item_id:?} has no pull request"))?;
    if task.status == TaskStatus::Done {
        bail!("this pull request has merged");
    }
    let inspect = pr_checker.inspect(&pr_url)?;
    match inspect.open_state {
        PrOpenState::Merged => bail!("this pull request has merged"),
        PrOpenState::ClosedUnmerged => bail!("this pull request is closed"),
        PrOpenState::Open => {}
    }
    if work_db.has_in_flight_ci_fix_revision(work_item_id)? {
        bail!("a CI-fix revision is already queued or running for this pull request");
    }
    let budget = work_db
        .ci_budget_snapshot(work_item_id)?
        .with_context(|| format!("work item {work_item_id:?} is unknown"))?;
    let exhausted = budget.used >= budget.effective || task.blocked_reason.as_deref() == Some("ci_failure_exhausted");
    if !exhausted {
        bail!("automatic CI repair is not exhausted for this pull request");
    }

    let previous = work_db.list_ci_remediations(None, &[], Some(work_item_id), None)?;
    let latest = previous.first();
    let stored_head: Option<String> = work_db.connect()?.query_row(
        "SELECT NULLIF(TRIM(pr_head_sha), '') FROM tasks WHERE id = ?1",
        [work_item_id],
        |row| row.get(0),
    )?;
    let current_head = stored_head
        .or(inspect.head_sha)
        .or_else(|| latest.map(|row| row.head_sha_at_trigger.clone()))
        .ok_or_else(|| anyhow::anyhow!("no CI failure is recorded for this pull request"))?;
    let same_head = latest.is_some_and(|row| row.head_sha_at_trigger == current_head);

    let failures = resolve_granted_failures(
        task.ci_required_detail.as_deref(),
        &pr_url,
        &current_head,
        same_head,
        latest,
    )
    .await;

    let head_branch = latest
        .map(|row| row.head_branch.clone())
        .or(inspect.head_ref_name)
        .unwrap_or_default();
    let input = CiRemediationInsertInput {
        product_id: task.product_id.clone(),
        work_item_id: work_item_id.to_owned(),
        pr_url: pr_url.clone(),
        pr_number: stored_pr_number(&pr_url)
            .or_else(|| latest.map(|row| row.pr_number))
            .unwrap_or(0),
        head_branch,
        head_sha_at_trigger: current_head,
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: encode_failed_checks(&failures),
        failure_kind: latest
            .and_then(|row| row.failure_kind.clone())
            .unwrap_or_else(|| "pr_branch_ci".into()),
        before_commit_sha: latest.and_then(|row| row.before_commit_sha.clone()),
    };
    let mut attempt = work_db.insert_granted_ci_remediation(input)?;
    let mut spawn_guard = AbandonUnstampedGrantOnDrop {
        work_db: work_db.clone(),
        attempt_id: attempt.id.clone(),
        disarmed: false,
    };
    if same_head && let Some(latest_row) = latest {
        if let Some(excerpt) = latest_row.log_excerpt.as_deref().filter(|s| !s.is_empty()) {
            match work_db.set_ci_remediation_log_excerpt(&attempt.id, excerpt) {
                // Keep the in-memory row in step so the excerpt is not fetched again.
                Ok(_) => attempt.log_excerpt = Some(excerpt.to_owned()),
                Err(err) => {
                    tracing::debug!(attempt_id = %attempt.id, ?err, "grant_ci_fix_attempt: could not copy log excerpt")
                }
            }
        }
        if let Some(detail) = latest_row.failure_detail.as_deref().filter(|s| !s.is_empty())
            && let Err(err) = work_db.set_ci_remediation_failure_detail(&attempt.id, detail)
        {
            tracing::debug!(attempt_id = %attempt.id, ?err, "grant_ci_fix_attempt: could not copy failure detail");
        }
    }
    if attempt.log_excerpt.as_deref().is_none_or(|s| s.is_empty()) {
        let failing_test_lines = publisher.feature_flag_enabled(boss_feature_flags::CI_FIX_FAILING_TEST_LINES_FLAG);
        let _ = tokio::time::timeout(
            GRANT_GATHER_TIMEOUT,
            fetch_and_store_log_excerpt(
                work_db,
                &attempt,
                &failures,
                resolve_ci_log_reader_factory(),
                failing_test_lines,
            ),
        )
        .await;
        if let Ok(Some(updated)) = work_db.get_ci_remediation(&attempt.id) {
            attempt = updated;
        }
    }

    let description = granted_ci_revision_description(&failures, &previous, attempt.log_excerpt.as_deref());
    let candidate = PendingMergeCheck {
        work_item_id: work_item_id.to_owned(),
        product_id: task.product_id.clone(),
        pr_url: pr_url.clone(),
    };
    let revision = maybe_spawn_ci_revision(
        work_db,
        publisher,
        pr_checker,
        &candidate,
        &failures,
        &attempt,
        Some(description),
    )
    .await?;
    spawn_guard.disarmed = true;
    work_db.resolve_ci_exhausted_after_job_retry(&pr_url, "owner")?;
    blocking_signal::unblock_for_revision(work_db, SignalKind::CiFailure, &candidate, &attempt.id);
    let attempt = work_db.get_ci_remediation(&attempt.id)?.unwrap_or(attempt);
    publisher
        .publish_frontend_event_on_product(
            &task.product_id,
            crate::remediation_push::ci_detected(work_db, &attempt),
        )
        .await;
    Ok(GrantedCiFixAttempt {
        attempt,
        revision_task_id: revision.id,
    })
}

struct AbandonUnstampedGrantOnDrop {
    work_db: WorkDb,
    attempt_id: String,
    disarmed: bool,
}

impl Drop for AbandonUnstampedGrantOnDrop {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if let Err(err) = self
            .work_db
            .abandon_unstamped_granted_ci_remediation(&self.attempt_id, "grant_interrupted")
        {
            tracing::warn!(
                attempt_id = %self.attempt_id,
                ?err,
                "grant_ci_fix_attempt: failed to abandon interrupted grant",
            );
        }
    }
}

async fn resolve_granted_failures(
    ci_required_detail: Option<&str>,
    pr_url: &str,
    current_head: &str,
    same_head: bool,
    latest: Option<&CiRemediation>,
) -> Vec<RequiredCheckFailure> {
    let mut failures = current_failing_checks(ci_required_detail);
    if failures.is_empty() {
        failures = required_failing_checks_from_pr_probe(pr_url).await;
    }
    if failures.is_empty()
        && same_head
        && let Some(row) = latest
    {
        failures = decode_failed_checks(&row.failed_checks);
    }
    if failures_need_log_identity(&failures)
        && let Some(owner_repo) = boss_github::pr_url::repo_from_pr_url(pr_url)
    {
        let fetched = fetch_commit_failures(owner_repo, current_head).await;
        if !fetched.is_empty() && !failures.is_empty() {
            failures = enrich_required_failures(failures, &fetched);
        }
    }
    if failures_need_log_identity(&failures)
        && same_head
        && let Some(row) = latest
    {
        let ledger = decode_failed_checks(&row.failed_checks);
        if failures.is_empty() {
            failures = ledger;
        } else {
            failures = enrich_required_failures(failures, &ledger);
        }
    }
    failures
}

fn current_failing_checks(ci_required_detail: Option<&str>) -> Vec<RequiredCheckFailure> {
    decode_failed_checks(ci_required_detail.unwrap_or("[]"))
        .into_iter()
        .filter(|f| boss_github::is_failure_conclusion(&f.conclusion))
        .collect()
}

fn failures_need_log_identity(failures: &[RequiredCheckFailure]) -> bool {
    failures.is_empty()
        || failures
            .iter()
            .all(|f| f.target_url.is_empty() || f.provider_job_id.as_deref().is_none_or(str::is_empty))
}

fn enrich_required_failures(
    required: Vec<RequiredCheckFailure>,
    extras: &[RequiredCheckFailure],
) -> Vec<RequiredCheckFailure> {
    required
        .into_iter()
        .map(|mut req| {
            if let Some(hit) = extras.iter().find(|f| f.name == req.name) {
                if req.target_url.is_empty() {
                    req.target_url = hit.target_url.clone();
                }
                if req.provider_job_id.as_deref().is_none_or(str::is_empty) {
                    req.provider_job_id = hit.provider_job_id.clone();
                }
                if req.job_key.is_none() {
                    req.job_key = hit.job_key.clone();
                }
                if req.conclusion.is_empty() {
                    req.conclusion = hit.conclusion.clone();
                }
                req.provider = hit.provider;
            }
            req
        })
        .collect()
}

async fn fetch_commit_failures(owner_repo: &str, commit_sha: &str) -> Vec<RequiredCheckFailure> {
    #[cfg(test)]
    if let Some(hooked) = failing_checks_hooks::commit_failures() {
        return hooked;
    }
    tokio::time::timeout(
        GRANT_GATHER_TIMEOUT,
        boss_github::fetch_failing_checks_for_commit(owner_repo, commit_sha),
    )
    .await
    .unwrap_or_default()
}

async fn required_failing_checks_from_pr_probe(pr_url: &str) -> Vec<RequiredCheckFailure> {
    #[cfg(test)]
    {
        let _ = pr_url;
        failing_checks_hooks::required_pr_failures().unwrap_or_default()
    }
    #[cfg(not(test))]
    match crate::probe::CommandMergeProbe::new().probe(pr_url).await {
        Ok(probe) => match probe.state {
            PrLifecycleState::Open(open) => match open.ci {
                OpenPrCiStatus::Failing { failures } => failures,
                _ => Vec::new(),
            },
            _ => Vec::new(),
        },
        Err(err) => {
            tracing::debug!(?err, "grant_ci_fix_attempt: required-check probe failed");
            Vec::new()
        }
    }
}

fn granted_ci_revision_description(
    failures: &[RequiredCheckFailure],
    previous: &[CiRemediation],
    log_excerpt: Option<&str>,
) -> String {
    let mut out = ci_revision_description(failures, None);
    out.push_str("\n\nThis is a human-granted extra CI-fix attempt after automatic repair was exhausted.\n");
    if !previous.is_empty() {
        out.push_str("\nPrevious attempts:\n");
        for (idx, attempt) in previous.iter().rev().enumerate() {
            let outcome = match attempt.failure_reason.as_deref().filter(|s| !s.is_empty()) {
                Some(reason) => format!("{} — {reason}", attempt.status),
                None => attempt.status.clone(),
            };
            out.push_str(&format!(
                "{}. {} ({}): {outcome}\n",
                idx + 1,
                attempt.id,
                attempt.attempt_kind
            ));
        }
    }
    if let Some(excerpt) = log_excerpt.filter(|s| !s.trim().is_empty()) {
        out.push_str("\nLatest failure excerpt:\n");
        out.push_str(excerpt);
        out.push('\n');
    }
    out
}

/// Test-only hooks for commit-check fetch and the PR required-check probe.
/// JSON-encodable snapshot of one failing check; the wire shape of
/// each entry in `ci_remediations.failed_checks`. Kept here rather
/// than on the protocol crate because it's an engine-internal
/// detection-time record — the protocol `CiRemediation` exposes the
/// list as a raw `failed_checks: String` so the schema can roll
/// forward without bumping the wire type.
#[derive(Debug, Clone, Serialize, bon::Builder)]
struct FailedCheckRecord<'a> {
    name: &'a str,
    conclusion: &'a str,
    target_url: &'a str,
    provider: &'a str,
    provider_job_id: Option<&'a str>,
    job_key: Option<&'a str>,
}

pub(crate) fn encode_failed_checks(failures: &[RequiredCheckFailure]) -> String {
    let records: Vec<FailedCheckRecord<'_>> = failures
        .iter()
        .map(|f| FailedCheckRecord {
            name: &f.name,
            conclusion: &f.conclusion,
            target_url: &f.target_url,
            provider: provider_str(f.provider),
            provider_job_id: f.provider_job_id.as_deref(),
            job_key: f.job_key.as_deref(),
        })
        .collect();
    serde_json::to_string(&records).unwrap_or_else(|_| "[]".to_owned())
}

pub(crate) fn decode_failed_checks(json: &str) -> Vec<RequiredCheckFailure> {
    let Ok(records) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return Vec::new();
    };
    records
        .into_iter()
        .map(|r| {
            let str_field = |key: &str| r.get(key).and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let nonempty = |key: &str| {
                r.get(key)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            let target_url = str_field("target_url");
            let provider = match r.get("provider").and_then(|v| v.as_str()) {
                Some("github_actions") => crate::CiProvider::GithubActions,
                Some("other") => crate::CiProvider::Other,
                Some("buildkite") => crate::CiProvider::Buildkite,
                _ => boss_github::provider_for_url(&target_url),
            };
            RequiredCheckFailure {
                job_key: nonempty("job_key"),
                name: str_field("name"),
                conclusion: str_field("conclusion"),
                target_url,
                provider,
                provider_job_id: nonempty("provider_job_id"),
            }
        })
        .collect()
}

fn provider_str(p: crate::CiProvider) -> &'static str {
    use crate::CiProvider::*;
    match p {
        Buildkite => "buildkite",
        GithubActions => "github_actions",
        Other => "other",
    }
}

#[cfg(test)]
pub(crate) mod failing_checks_hooks {
    use std::cell::RefCell;

    use crate::RequiredCheckFailure;

    thread_local! {
        static COMMIT: RefCell<Option<Vec<RequiredCheckFailure>>> = const { RefCell::new(None) };
        static REQUIRED_PR: RefCell<Option<Vec<RequiredCheckFailure>>> = const { RefCell::new(None) };
    }

    pub fn set_commit_failures(failures: Option<Vec<RequiredCheckFailure>>) {
        COMMIT.with(|c| *c.borrow_mut() = failures);
    }

    pub fn set_required_pr_failures(failures: Option<Vec<RequiredCheckFailure>>) {
        REQUIRED_PR.with(|c| *c.borrow_mut() = failures);
    }

    pub fn reset() {
        set_commit_failures(None);
        set_required_pr_failures(None);
    }

    pub(super) fn commit_failures() -> Option<Vec<RequiredCheckFailure>> {
        COMMIT.with(|c| c.borrow().clone())
    }

    pub(super) fn required_pr_failures() -> Option<Vec<RequiredCheckFailure>> {
        REQUIRED_PR.with(|c| c.borrow().clone())
    }
}
