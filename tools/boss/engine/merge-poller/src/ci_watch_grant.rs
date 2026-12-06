//! Human-granted extra CI-fix attempt after automatic repair is exhausted.

use anyhow::{Context, Result, bail};
use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::TaskStatus;

use super::{
    ci_revision_description, decode_failed_checks, encode_failed_checks, fetch_and_store_log_excerpt,
    maybe_spawn_ci_revision, resolve_ci_log_reader_factory,
};
use crate::blocking_signal::{self, SignalKind};
use crate::work::{
    CiRemediation, CiRemediationInsertInput, PendingMergeCheck, PrOpenState, PrStateChecker, WorkDb, WorkItem,
};
use crate::{RequiredCheckFailure, stored_pr_number};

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
/// previous-attempt outcomes and the owner's note into the revision brief,
/// and reuses [`maybe_spawn_ci_revision`]. Refuses when a CI-fix revision is
/// already live, the parent is not exhausted, or the PR is no longer revisable.
pub async fn grant_ci_fix_attempt(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    work_item_id: &str,
    note: Option<&str>,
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
    match pr_checker.check(&pr_url)? {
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
        .or_else(|| latest.map(|row| row.head_sha_at_trigger.clone()))
        .ok_or_else(|| anyhow::anyhow!("no CI failure is recorded for this pull request"))?;
    let same_head = latest.is_some_and(|row| row.head_sha_at_trigger == current_head);

    let mut failures = current_failing_checks(task.ci_required_detail.as_deref());
    if failures.is_empty() && same_head {
        if let Some(row) = latest {
            failures = decode_failed_checks(&row.failed_checks);
        }
    }
    if failures_need_log_identity(&failures)
        && let Some(owner_repo) = boss_github::pr_url::repo_from_pr_url(&pr_url)
    {
        let fetched = boss_github::fetch_failing_checks_for_commit(&owner_repo, &current_head).await;
        if !fetched.is_empty() {
            failures = fetched;
        }
    }
    if failures.is_empty() && same_head {
        if let Some(row) = latest {
            failures = decode_failed_checks(&row.failed_checks);
        }
    }
    if failures.is_empty() && latest.is_none() {
        bail!("no CI failure is recorded for this pull request");
    }

    let latest_row = latest
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no CI failure is recorded for this pull request"))?;
    let input = CiRemediationInsertInput {
        product_id: task.product_id.clone(),
        work_item_id: work_item_id.to_owned(),
        pr_url: pr_url.clone(),
        pr_number: stored_pr_number(&pr_url).unwrap_or(latest_row.pr_number),
        head_branch: latest_row.head_branch.clone(),
        head_sha_at_trigger: current_head,
        attempt_kind: "fix".into(),
        consumes_budget: 1,
        failed_checks: encode_failed_checks(&failures),
        failure_kind: latest_row.failure_kind.clone().unwrap_or_else(|| "pr_branch_ci".into()),
        before_commit_sha: latest_row.before_commit_sha.clone(),
    };
    let mut attempt = work_db.insert_granted_ci_remediation(input, note)?;
    if same_head {
        if let Some(excerpt) = latest_row.log_excerpt.as_deref().filter(|s| !s.is_empty())
            && let Err(err) = work_db.set_ci_remediation_log_excerpt(&attempt.id, excerpt)
        {
            tracing::debug!(attempt_id = %attempt.id, ?err, "grant_ci_fix_attempt: could not copy log excerpt");
        }
        if let Some(detail) = latest_row.failure_detail.as_deref().filter(|s| !s.is_empty())
            && let Err(err) = work_db.set_ci_remediation_failure_detail(&attempt.id, detail)
        {
            tracing::debug!(attempt_id = %attempt.id, ?err, "grant_ci_fix_attempt: could not copy failure detail");
        }
    }
    if attempt.log_excerpt.as_deref().is_none_or(|s| s.is_empty()) {
        fetch_and_store_log_excerpt(work_db, &attempt, &failures, resolve_ci_log_reader_factory()).await;
        if let Ok(Some(updated)) = work_db.get_ci_remediation(&attempt.id) {
            attempt = updated;
        }
    }

    let description = granted_ci_revision_description(&failures, &previous, attempt.log_excerpt.as_deref(), note);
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

fn granted_ci_revision_description(
    failures: &[RequiredCheckFailure],
    previous: &[CiRemediation],
    log_excerpt: Option<&str>,
    note: Option<&str>,
) -> String {
    let mut out = ci_revision_description(failures, None);
    out.push_str("\n\nThis is a human-granted extra CI-fix attempt after automatic repair was exhausted.\n");
    if let Some(note) = note.filter(|s| !s.trim().is_empty()) {
        out.push_str("\nOwner note:\n");
        out.push_str(note);
        out.push('\n');
    }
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
