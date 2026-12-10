//! Pre-dispatch CI infrastructure failure classification, bounded Buildkite job
//! retry, same-host retry flagging, and CI-fix attempt refund.
//!
//! Runs inside `ci_watch::on_ci_failure_detected` before the budget-exhaustion
//! check and before spawning a CI-fix revision, gated behind the runtime
//! feature flag `ci_infra_failure_retry` (listed by `bossctl flags`). When the
//! flag is off, this module returns immediately with no side effects and
//! behaviour is identical to the pre-existing path.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use boss_execution_contracts::ExecutionPublisher;
use boss_feature_flags::{CI_BG_COORDINATOR_JUDGEMENT_FLAG, CI_INFRA_FAILURE_RETRY_FLAG};
use boss_protocol::{
    BG_COORDINATOR_CI_SIGNATURE, CiAmbiguousClassificationRequest, CiCoordinatorClassification,
    CiCurrentFailureSummary, CiExhaustedBudgetRequest, CiFairTestJudgementRequest, CiJobHistorySummary,
    CiPriorAttemptSummary, CiRecentJobRun, CiUnclearJobSummary, GatekeeperTriggerKind,
};

use crate::RequiredCheckFailure;
use crate::ci_log_reader::transient::{
    JobEvidence, LOG_TAIL_LINES, Verdict, classify_job, clean_buildkite_log, is_ambiguous_for_coordinator,
};
use crate::ci_log_reader::{BuildkiteJob, CiLogReader, CiLogReaderFactory, CiProvider, parse_buildkite_build_id};
use crate::work::{
    CiFailureClassificationInsertInput, CiFailureClassificationPatch, CiJudgementLookup, GatekeeperIngressOutcome,
    PendingMergeCheck, WorkDb, WorkItem,
};
#[cfg(test)]
use boss_ci_log_reader::BuildkiteBuild;
use boss_ci_log_reader::{
    follow_retry_chain, is_in_flight_or_passed_state, is_terminal_failure_state, parse_retry_job_id,
};

/// Bound on individual Buildkite CLI calls (`bk api`, `bk job log`, `bk job retry`)
/// so a slow provider never stalls a merge-poller sweep.
const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// Cap on provider time spent classifying one PR head in a single sweep.
const PROVIDER_SWEEP_BUDGET: Duration = Duration::from_secs(45);

/// Maximum age of an un-superseded auto-retry record before we stop waiting on
/// GitHub to flip the check state and fall back to normal CI-fix handling.
const RETRY_IN_FLIGHT_WAIT_SECS: i64 = 30 * 60;

/// Maximum characters stored in `ci_failure_classifications.log_excerpt`.
const MAX_EXCERPT_CHARS: usize = 1_000;

/// Outcome of pre-dispatch infrastructure triage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InfraTriageOutcome {
    /// Every failing check on this head was classified as an infrastructure
    /// failure and retried via Buildkite (or already has a fresh automatic
    /// retry in flight). Caller must NOT spend a CI-fix attempt or spawn a
    /// worker.
    HandledByInfraRetry,
    /// At least one failing check is non-infra, exhausted its 1-retry bound,
    /// could not be retried, or the feature flag is off. Caller falls back to
    /// the normal budget check and CI-fix path, skipping checks listed in
    /// `excluded_check_names` (those were auto-retried or are in flight).
    FallbackToFix { excluded_check_names: Vec<String> },
}

impl InfraTriageOutcome {
    fn fallback_empty() -> Self {
        Self::FallbackToFix {
            excluded_check_names: Vec::new(),
        }
    }

    pub(crate) fn excluded_check_names(&self) -> &[String] {
        match self {
            Self::HandledByInfraRetry => &[],
            Self::FallbackToFix { excluded_check_names } => excluded_check_names,
        }
    }
}

fn build_log_excerpt(verdict: &Verdict, cleaned_log: Option<&str>) -> Option<String> {
    let raw = match verdict {
        Verdict::Transient { evidence, .. } | Verdict::Deterministic { evidence, .. } => {
            if let Some(log) = cleaned_log
                && let Some(idx) = log.lines().position(|l| {
                    let t = l.trim();
                    !t.is_empty() && (t == evidence.as_str() || t.contains(evidence.as_str()))
                })
            {
                let start = idx.saturating_sub(2);
                let lines: Vec<&str> = log.lines().skip(start).take(6).collect();
                lines.join("\n")
            } else {
                evidence.clone()
            }
        }
        Verdict::Indeterminate { reason } => cleaned_log
            .map(|log| {
                let tail: Vec<&str> = log.lines().rev().take(8).collect();
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| reason.clone()),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MAX_EXCERPT_CHARS {
        Some(trimmed.to_owned())
    } else {
        let mut out: String = trimmed.chars().take(MAX_EXCERPT_CHARS).collect();
        out.push('…');
        Some(out)
    }
}

fn is_fresh_epoch_secs(created_at: &str) -> bool {
    let Ok(created) = created_at.parse::<i64>() else {
        return false;
    };
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    now.saturating_sub(created) < RETRY_IN_FLIGHT_WAIT_SECS
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ClassifiedJob {
    check_name: String,
    build_id: Option<String>,
    job_id: String,
    host: Option<String>,
    source_job_id: Option<String>,
    verdict: Verdict,
    log_excerpt: Option<String>,
    prior_retry: Option<boss_protocol::CiFailureClassification>,
    provider_url: String,
    coordinator_infra_reason: Option<String>,
}

#[derive(Default)]
struct CheckTally {
    handled: usize,
    pending: usize,
    needs_fix: usize,
    unclassifiable: usize,
}

fn remaining_timeout(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

async fn provider_call<T, F, Fut>(deadline: Instant, fut: F) -> Option<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let budget = remaining_timeout(deadline)?;
    let timeout = budget.min(PROVIDER_CALL_TIMEOUT);
    tokio::time::timeout(timeout, fut()).await.ok()
}

fn same_host(prior: Option<&str>, current: Option<&str>) -> bool {
    match (prior, current) {
        (Some(p), Some(c)) => !p.is_empty() && p == c,
        _ => false,
    }
}

fn record_tally<'a>(tallies: &'a mut HashMap<String, CheckTally>, check: &str) -> &'a mut CheckTally {
    tallies.entry(check.to_owned()).or_default()
}

fn excluded_checks(failures: &[RequiredCheckFailure], tallies: &HashMap<String, CheckTally>) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for failure in failures {
        if !seen.insert(failure.name.clone()) {
            continue;
        }
        if let Some(tally) = tallies.get(&failure.name)
            && tally.handled > 0
            && tally.pending == 0
            && tally.needs_fix == 0
            && tally.unclassifiable == 0
        {
            names.push(failure.name.clone());
        }
    }
    names
}

/// Classify failing Buildkite jobs before dispatching a CI-fix worker.
///
/// - Feature flag off -> immediate `FallbackToFix` (no API/DB side effects).
/// - Infra match with no prior retry -> calls Buildkite per-job retry API,
///   refunds the prior CI-fix attempt if this build followed one and failed
///   purely due to infra, records the classification decision, and returns
///   `HandledByInfraRetry`.
/// - Retry of a previously auto-retried job -> enforces the 1-retry bound,
///   flags `same_host_retry` if it landed on the same host, records the
///   decision as `fallback_retry_limit`, and returns `FallbackToFix`.
/// - Non-infra failure -> records the classification decision as
///   `dispatch_fix` and returns `FallbackToFix`.
pub(crate) async fn triage_infra_failures_before_dispatch(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    make_reader: CiLogReaderFactory,
) -> InfraTriageOutcome {
    let infra_retry_enabled = publisher.feature_flag_enabled(CI_INFRA_FAILURE_RETRY_FLAG);
    let coordinator_enabled = publisher.feature_flag_enabled(CI_BG_COORDINATOR_JUDGEMENT_FLAG);
    if !infra_retry_enabled && !coordinator_enabled {
        return InfraTriageOutcome::fallback_empty();
    }
    if failures.is_empty() {
        return InfraTriageOutcome::fallback_empty();
    }

    let task_reader = crate::ci_watch::try_task_ci_log_reader_factory();
    let build_reader = |provider: CiProvider, url: &str| -> Box<dyn CiLogReader> {
        match &task_reader {
            Some(f) => f(provider, url),
            None => make_reader(provider, url),
        }
    };

    let sweep_deadline = Instant::now() + PROVIDER_SWEEP_BUDGET;
    let mut infra_retryable: Vec<(ClassifiedJob, Box<dyn CiLogReader>)> = Vec::new();
    let mut non_retryable: Vec<ClassifiedJob> = Vec::new();
    let mut in_flight_retry_count = 0usize;
    let mut pending_coordinator_count = 0usize;
    let mut unclassifiable_or_prior_fallback = 0usize;
    let mut saw_concrete_code_failure = false;
    let mut unclear_jobs: Vec<CiUnclearJobSummary> = Vec::new();
    let mut tallies: HashMap<String, CheckTally> = HashMap::new();
    let mut seen_job_ids: HashSet<String> = HashSet::new();

    for failure in failures {
        if failure.provider != CiProvider::Buildkite {
            unclassifiable_or_prior_fallback += 1;
            record_tally(&mut tallies, &failure.name).unclassifiable += 1;
            continue;
        }

        // Short-circuit terminal (non-auto-retry) or expired classifications
        // before calling the provider. For fresh auto-retry rows, fall through
        // to `read_build_record` + `follow_retry_chain` so a failed retry child
        // is detected immediately instead of waiting RETRY_IN_FLIGHT_WAIT_SECS.
        if let Some(job_id) = failure.provider_job_id.as_deref() {
            match work_db.find_ci_failure_classification_by_job(&candidate.work_item_id, head_sha, job_id) {
                Ok(Some(existing)) => {
                    if !existing.is_auto_retry() || !is_fresh_epoch_secs(&existing.created_at) {
                        record_settled_existing_verdict(&existing, &mut saw_concrete_code_failure, &mut unclear_jobs);
                        unclassifiable_or_prior_fallback += 1;
                        record_tally(&mut tallies, &failure.name).needs_fix += 1;
                        seen_job_ids.insert(job_id.to_owned());
                        continue;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %candidate.work_item_id,
                        job_id,
                        ?err,
                        "ci_infra_triage: classification lookup failed; skipping retry"
                    );
                    unclassifiable_or_prior_fallback += 1;
                    record_tally(&mut tallies, &failure.name).unclassifiable += 1;
                    continue;
                }
            }
        }

        if remaining_timeout(sweep_deadline).is_none() {
            unclassifiable_or_prior_fallback += 1;
            record_tally(&mut tallies, &failure.name).unclassifiable += 1;
            continue;
        }

        let reader = build_reader(failure.provider, &failure.target_url);
        let build = provider_call(sweep_deadline, || reader.read_build_record())
            .await
            .and_then(|res| res.ok())
            .flatten();
        let build_id = build
            .as_ref()
            .map(|b| b.number.to_string())
            .or_else(|| parse_buildkite_build_id(&failure.target_url));

        enum ResolvedJobs {
            InFlight {
                tip: Option<Box<BuildkiteJob>>,
                source_id: String,
            },
            Jobs(Vec<(String, Option<BuildkiteJob>)>),
            Unclassifiable,
        }

        let resolved = if let Some(raw_id) = failure.provider_job_id.as_deref() {
            if let Some(ref b) = build
                && let Some(tip) = follow_retry_chain(b, raw_id)
            {
                if is_in_flight_or_passed_state(&tip.outcome.state) {
                    ResolvedJobs::InFlight {
                        tip: Some(Box::new(tip.clone())),
                        source_id: raw_id.to_owned(),
                    }
                } else {
                    ResolvedJobs::Jobs(vec![(tip.id.clone(), Some(tip.clone()))])
                }
            } else {
                ResolvedJobs::Jobs(vec![(raw_id.to_owned(), None)])
            }
        } else if let Some(ref b) = build {
            let matching: Vec<&BuildkiteJob> = b
                .jobs
                .iter()
                .filter(|j| {
                    !j.retry.superseded
                        && failure
                            .job_key
                            .as_deref()
                            .is_none_or(|key| j.step_key.as_deref() == Some(key))
                })
                .collect();
            let failed: Vec<&BuildkiteJob> = matching
                .iter()
                .copied()
                .filter(|j| is_terminal_failure_state(&j.outcome.state))
                .collect();
            if !failed.is_empty() {
                ResolvedJobs::Jobs(failed.into_iter().map(|j| (j.id.clone(), Some(j.clone()))).collect())
            } else if let Some(tip) = matching.iter().copied().find(|j| {
                is_in_flight_or_passed_state(&j.outcome.state)
                    && j.retry.source_job_id.as_deref().is_some_and(|src| {
                        work_db
                            .find_ci_failure_classification_by_job(&candidate.work_item_id, head_sha, src)
                            .ok()
                            .flatten()
                            .is_some_and(|prior| prior.is_auto_retry() && is_fresh_epoch_secs(&prior.created_at))
                    })
            }) {
                ResolvedJobs::InFlight {
                    tip: Some(Box::new(tip.clone())),
                    source_id: tip.retry.source_job_id.clone().unwrap_or_else(|| tip.id.clone()),
                }
            } else {
                ResolvedJobs::Unclassifiable
            }
        } else {
            ResolvedJobs::Unclassifiable
        };

        match resolved {
            ResolvedJobs::Unclassifiable => {
                unclassifiable_or_prior_fallback += 1;
                record_tally(&mut tallies, &failure.name).unclassifiable += 1;
                continue;
            }
            ResolvedJobs::InFlight { tip, source_id } => {
                in_flight_retry_count += 1;
                record_tally(&mut tallies, &failure.name).handled += 1;
                if let Some(tip) = tip.as_ref() {
                    reconcile_same_host_from_tip(work_db, candidate, head_sha, &source_id, tip);
                }
                continue;
            }
            ResolvedJobs::Jobs(jobs) => {
                for (job_id, job_record) in jobs {
                    if !seen_job_ids.insert(job_id.clone()) {
                        continue;
                    }
                    match work_db.find_ci_failure_classification_by_job(&candidate.work_item_id, head_sha, &job_id) {
                        Ok(Some(existing)) => {
                            if existing.is_auto_retry() && is_fresh_epoch_secs(&existing.created_at) {
                                in_flight_retry_count += 1;
                                record_tally(&mut tallies, &failure.name).handled += 1;
                            } else {
                                record_settled_existing_verdict(
                                    &existing,
                                    &mut saw_concrete_code_failure,
                                    &mut unclear_jobs,
                                );
                                unclassifiable_or_prior_fallback += 1;
                                record_tally(&mut tallies, &failure.name).needs_fix += 1;
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(
                                work_item_id = %candidate.work_item_id,
                                job_id = %job_id,
                                ?err,
                                "ci_infra_triage: classification lookup failed; skipping retry"
                            );
                            unclassifiable_or_prior_fallback += 1;
                            record_tally(&mut tallies, &failure.name).unclassifiable += 1;
                            continue;
                        }
                    }

                    let host = match job_record.as_ref().and_then(|j| j.agent_name.clone()) {
                        Some(h) if !h.is_empty() => Some(h),
                        _ => provider_call(sweep_deadline, || reader.read_host(&job_id))
                            .await
                            .and_then(|r| r.ok())
                            .and_then(|(h, _)| h)
                            .filter(|h| !h.is_empty()),
                    };
                    let source_job_id = job_record.as_ref().and_then(|j| j.retry.source_job_id.clone());

                    let raw_log = provider_call(sweep_deadline, || reader.read_log_tail(&job_id, LOG_TAIL_LINES))
                        .await
                        .and_then(|r| r.ok());
                    let cleaned_log = raw_log.as_deref().map(clean_buildkite_log);

                    let evidence = JobEvidence {
                        state: job_record
                            .as_ref()
                            .map(|j| j.outcome.state.clone())
                            .unwrap_or_else(|| "failed".to_owned()),
                        exit_status: job_record.as_ref().and_then(|j| j.outcome.exit_status),
                        signal_reason: job_record.as_ref().and_then(|j| j.outcome.signal_reason.clone()),
                        log_tail: cleaned_log.clone(),
                    };
                    let verdict = classify_job(&evidence);
                    let log_excerpt = build_log_excerpt(&verdict, cleaned_log.as_deref());

                    let prior_retry = match work_db.find_prior_infra_retry(
                        &candidate.work_item_id,
                        &job_id,
                        source_job_id.as_deref(),
                    ) {
                        Ok(prior) => prior,
                        Err(err) => {
                            tracing::warn!(
                                work_item_id = %candidate.work_item_id,
                                job_id = %job_id,
                                ?err,
                                "ci_infra_triage: prior-retry lookup failed; skipping retry"
                            );
                            unclassifiable_or_prior_fallback += 1;
                            record_tally(&mut tallies, &failure.name).unclassifiable += 1;
                            continue;
                        }
                    };

                    let mut classified = ClassifiedJob {
                        check_name: failure.name.clone(),
                        build_id: build_id.clone(),
                        job_id: job_id.clone(),
                        host: host.clone(),
                        source_job_id,
                        verdict: verdict.clone(),
                        log_excerpt: log_excerpt.clone(),
                        prior_retry,
                        provider_url: failure.target_url.clone(),
                        coordinator_infra_reason: None,
                    };

                    if infra_retry_enabled
                        && classified.prior_retry.is_none()
                        && matches!(classified.verdict, Verdict::Transient { .. })
                    {
                        infra_retryable.push((classified, build_reader(failure.provider, &failure.target_url)));
                        continue;
                    }

                    let ambiguous = is_ambiguous_for_coordinator(&evidence, &verdict);
                    if coordinator_enabled && classified.prior_retry.is_none() && ambiguous {
                        match evaluate_ambiguous_with_coordinator(
                            work_db,
                            candidate,
                            head_sha,
                            AmbiguousJobContext {
                                failure,
                                job_id: &job_id,
                                job_record: job_record.as_ref(),
                                evidence: &evidence,
                                verdict: &verdict,
                                build_id: build_id.as_deref(),
                                host: host.as_deref(),
                                log_excerpt: log_excerpt.as_deref(),
                            },
                            reader.as_ref(),
                            sweep_deadline,
                        )
                        .await
                        {
                            AmbiguousCoordinatorStep::Pending => {
                                pending_coordinator_count += 1;
                                record_tally(&mut tallies, &failure.name).pending += 1;
                                continue;
                            }
                            AmbiguousCoordinatorStep::RetryAsInfra { reason } => {
                                classified.coordinator_infra_reason = Some(reason);
                                infra_retryable.push((classified, build_reader(failure.provider, &failure.target_url)));
                                continue;
                            }
                            AmbiguousCoordinatorStep::ClassifiedCode => {
                                saw_concrete_code_failure = true;
                                unclassifiable_or_prior_fallback += 1;
                                record_tally(&mut tallies, &failure.name).needs_fix += 1;
                                continue;
                            }
                            AmbiguousCoordinatorStep::ClassifiedUnclear { reason } => {
                                unclear_jobs.push(
                                    CiUnclearJobSummary::builder()
                                        .job_id(job_id)
                                        .check_name(failure.name.clone())
                                        .verdict("unclear")
                                        .maybe_build_id(build_id.clone())
                                        .maybe_host(host)
                                        .maybe_log_excerpt(log_excerpt)
                                        .reason(reason)
                                        .build(),
                                );
                                unclassifiable_or_prior_fallback += 1;
                                record_tally(&mut tallies, &failure.name).needs_fix += 1;
                                continue;
                            }
                            AmbiguousCoordinatorStep::Fallback => {}
                        }
                    }

                    if !ambiguous && !matches!(classified.verdict, Verdict::Transient { .. }) {
                        saw_concrete_code_failure = true;
                    } else if coordinator_enabled {
                        unclear_jobs.push(
                            CiUnclearJobSummary::builder()
                                .job_id(classified.job_id.clone())
                                .check_name(classified.check_name.clone())
                                .verdict(classified.verdict.kind())
                                .maybe_build_id(classified.build_id.clone())
                                .maybe_host(classified.host.clone())
                                .maybe_log_excerpt(classified.log_excerpt.clone())
                                .reason(classified.verdict.summary())
                                .build(),
                        );
                    }
                    record_tally(&mut tallies, &failure.name).needs_fix += 1;
                    non_retryable.push(classified);
                }
            }
        }
    }

    let pure_infra_build = (!infra_retryable.is_empty() || in_flight_retry_count > 0)
        && pending_coordinator_count == 0
        && non_retryable.is_empty()
        && unclassifiable_or_prior_fallback == 0
        && !saw_concrete_code_failure
        && unclear_jobs.is_empty();

    let mut recorded_any = false;
    let mut any_retry_failed = false;
    let refunded_for_head: Option<String> = if pure_infra_build {
        let coordinator_refund = infra_retryable
            .iter()
            .find(|(job, _)| job.coordinator_infra_reason.is_some());
        let refund = if let Some((job, _)) = coordinator_refund {
            work_db.refund_ci_attempt_for_coordinator_infra_failure(
                CiFailureClassificationInsertInput::builder()
                    .product_id(&candidate.product_id)
                    .work_item_id(&candidate.work_item_id)
                    .pr_url(&candidate.pr_url)
                    .head_sha(head_sha)
                    .check_name(&job.check_name)
                    .job_id(format!("coordinator-refund:{head_sha}"))
                    .verdict("infra")
                    .decision("attempt_refunded")
                    .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
                    .maybe_signal_label(job.coordinator_infra_reason.clone())
                    .build(),
            )
        } else {
            work_db.refund_ci_attempt_for_infra_failure(&candidate.work_item_id, head_sha)
        };
        match refund {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    head_sha,
                    ?err,
                    "ci_infra_triage: failed to refund prior CI-fix attempt",
                );
                None
            }
        }
    } else {
        None
    };

    for (job, reader) in infra_retryable {
        let (matched_signature, signal_label) = if let Some(reason) = job.coordinator_infra_reason.as_ref() {
            (Some(BG_COORDINATOR_CI_SIGNATURE.to_owned()), Some(reason.clone()))
        } else {
            match &job.verdict {
                Verdict::Transient { signal, summary, .. } => (Some(signal.as_str().to_owned()), Some(summary.clone())),
                _ => (None, Some(job.verdict.summary().to_owned())),
            }
        };
        let pending = CiFailureClassificationInsertInput::builder()
            .product_id(candidate.product_id.clone())
            .work_item_id(candidate.work_item_id.clone())
            .pr_url(candidate.pr_url.clone())
            .head_sha(head_sha)
            .check_name(job.check_name.clone())
            .maybe_build_id(job.build_id.clone())
            .job_id(job.job_id.clone())
            .maybe_host(job.host.clone())
            .verdict("infra")
            .decision("pending_retry")
            .retry_requested(true)
            .maybe_matched_signature(matched_signature.clone())
            .maybe_signal_label(signal_label.clone())
            .maybe_log_excerpt(job.log_excerpt.clone())
            .maybe_retry_source_job_id(job.source_job_id.clone())
            .maybe_refunded_attempt_id(refunded_for_head.clone())
            .maybe_provider_url((!job.provider_url.is_empty()).then(|| job.provider_url.clone()))
            .build();
        let reserved = match work_db.record_ci_failure_classification(pending) {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    job_id = %job.job_id,
                    ?err,
                    "ci_infra_triage: failed to reserve retry; skipping API call"
                );
                any_retry_failed = true;
                record_tally(&mut tallies, &job.check_name).needs_fix += 1;
                continue;
            }
        };
        if reserved.decision != "pending_retry" {
            if reserved.is_auto_retry() {
                recorded_any = true;
                record_tally(&mut tallies, &job.check_name).handled += 1;
            } else {
                any_retry_failed = true;
                record_tally(&mut tallies, &job.check_name).needs_fix += 1;
            }
            continue;
        }
        recorded_any = true;
        let (final_decision, retry_job_id, retry_host, same_host_patch) =
            match provider_call(sweep_deadline, || reader.retry_job(&job.job_id)).await {
                Some(Ok(retry_stdout)) => {
                    let retry_job_id = parse_retry_job_id(&retry_stdout);
                    record_tally(&mut tallies, &job.check_name).handled += 1;
                    tracing::info!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        head_sha,
                        job_id = %job.job_id,
                        host = job.host.as_deref().unwrap_or(""),
                        retry_job_id = retry_job_id.as_deref().unwrap_or(""),
                        refunded_attempt_id = refunded_for_head.as_deref().unwrap_or(""),
                        "ci_infra_triage: retried Buildkite job after infrastructure failure",
                    );
                    let decision = if refunded_for_head.is_some() {
                        "retried_and_refunded"
                    } else {
                        "retried"
                    };
                    (decision, retry_job_id, None, None)
                }
                Some(Err(err)) => {
                    any_retry_failed = true;
                    record_tally(&mut tallies, &job.check_name).needs_fix += 1;
                    tracing::warn!(
                        work_item_id = %candidate.work_item_id,
                        job_id = %job.job_id,
                        ?err,
                        "ci_infra_triage: Buildkite job retry failed; falling back to CI-fix path",
                    );
                    ("fallback_retry_failed", None, None, None)
                }
                None => {
                    // Before releasing the reservation on a timeout, reconcile
                    // provider lineage in case Buildkite accepted the retry before
                    // the response timed out. Even if no child is visible yet, the
                    // row's immutable `retry_requested = 1` still counts against
                    // the one-retry bound if a child appears and fails later.
                    let reconciled_child = provider_call(sweep_deadline, || reader.read_build_record())
                        .await
                        .and_then(|res| res.ok())
                        .flatten()
                        .and_then(|b| follow_retry_chain(&b, &job.job_id).cloned())
                        .filter(|tip| tip.id != job.job_id);
                    if let Some(child) = reconciled_child {
                        let observed_host = child.agent_name.clone().filter(|h| !h.is_empty());
                        let same = observed_host
                            .as_deref()
                            .map(|rh| same_host(job.host.as_deref(), Some(rh)));
                        record_tally(&mut tallies, &job.check_name).handled += 1;
                        let decision = if refunded_for_head.is_some() {
                            "retried_and_refunded"
                        } else {
                            "retried"
                        };
                        (decision, Some(child.id), observed_host, same)
                    } else {
                        any_retry_failed = true;
                        record_tally(&mut tallies, &job.check_name).needs_fix += 1;
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            job_id = %job.job_id,
                            "ci_infra_triage: Buildkite job retry timed out; falling back to CI-fix path",
                        );
                        ("fallback_retry_failed", None, None, None)
                    }
                }
            };
        if work_db
            .update_ci_failure_classification(
                &candidate.work_item_id,
                head_sha,
                &job.job_id,
                CiFailureClassificationPatch {
                    decision: Some(final_decision.to_owned()),
                    retry_job_id,
                    retry_host,
                    same_host_retry: same_host_patch,
                    refunded_attempt_id: refunded_for_head.clone(),
                    ..CiFailureClassificationPatch::default()
                },
            )
            .is_err()
        {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                job_id = %job.job_id,
                "ci_infra_triage: failed to reconcile reserved retry row"
            );
        }
    }

    for job in non_retryable {
        let (verdict_str, matched_signature, signal_label) = match &job.verdict {
            Verdict::Transient { signal, summary, .. } => {
                ("infra", Some(signal.as_str().to_owned()), Some(summary.clone()))
            }
            Verdict::Deterministic { summary, .. } => ("deterministic", None, Some(summary.clone())),
            Verdict::Indeterminate { reason } => ("indeterminate", None, Some(reason.clone())),
        };
        let (decision, retry_source_job_id, prior_host, same_host_retry) = if let Some(prior) = job.prior_retry {
            (
                "fallback_retry_limit",
                job.source_job_id.or(Some(prior.job_id)),
                prior.host.clone(),
                same_host(prior.host.as_deref(), job.host.as_deref()),
            )
        } else {
            ("dispatch_fix", job.source_job_id, None, false)
        };
        let input = CiFailureClassificationInsertInput::builder()
            .product_id(candidate.product_id.clone())
            .work_item_id(candidate.work_item_id.clone())
            .pr_url(candidate.pr_url.clone())
            .head_sha(head_sha)
            .check_name(job.check_name)
            .maybe_build_id(job.build_id)
            .job_id(job.job_id.clone())
            .maybe_host(job.host.clone())
            .verdict(verdict_str)
            .decision(decision)
            .maybe_matched_signature(matched_signature)
            .maybe_signal_label(signal_label)
            .maybe_log_excerpt(job.log_excerpt)
            .maybe_retry_source_job_id(retry_source_job_id)
            .maybe_prior_host(prior_host.clone())
            .same_host_retry(same_host_retry)
            .maybe_provider_url((!job.provider_url.is_empty()).then(|| job.provider_url.clone()))
            .build();
        match work_db.record_ci_failure_classification(input) {
            Ok(row) => {
                recorded_any = true;
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    head_sha,
                    job_id = %row.job_id,
                    host = row.host.as_deref().unwrap_or(""),
                    prior_host = prior_host.as_deref().unwrap_or(""),
                    same_host_retry,
                    verdict = %row.verdict,
                    decision = %row.decision,
                    "ci_infra_triage: classified failure for CI-fix fallback",
                );
            }
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    job_id = %job.job_id,
                    ?err,
                    "ci_infra_triage: failed to persist fallback classification",
                );
            }
        }
    }

    if recorded_any {
        publisher
            .publish_work_item_runtime_changed(&candidate.product_id, &candidate.work_item_id, "ci_failure_classified")
            .await;
    }

    if pending_coordinator_count > 0 && !saw_concrete_code_failure {
        return InfraTriageOutcome::HandledByInfraRetry;
    }

    if pure_infra_build && !any_retry_failed {
        return InfraTriageOutcome::HandledByInfraRetry;
    }

    // `ci_fair_test_judgement`: when a budget-consuming CI-fix
    // attempt pushed `head_sha` and the follow-up build failed unclearly (with
    // no concrete code failure and no in-flight auto-retry), ask the background
    // coordinator whether to refund the preceding attempt before `ci_watch`
    // checks budget exhaustion or spawns the next worker.
    if coordinator_enabled
        && in_flight_retry_count == 0
        && !saw_concrete_code_failure
        && !unclear_jobs.is_empty()
        && maybe_defer_for_fair_test_judgement(
            work_db,
            candidate,
            head_sha,
            failures,
            &unclear_jobs,
            &build_reader,
            sweep_deadline,
        )
        .await
    {
        return InfraTriageOutcome::HandledByInfraRetry;
    }

    InfraTriageOutcome::FallbackToFix {
        excluded_check_names: excluded_checks(failures, &tallies),
    }
}

fn reconcile_same_host_from_tip(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    source_job_id: &str,
    tip: &BuildkiteJob,
) {
    let retry_host = tip.agent_name.as_deref().filter(|h| !h.is_empty());
    let Some(retry_host) = retry_host else {
        return;
    };
    let Ok(Some(prior)) =
        work_db.find_ci_failure_classification_by_job(&candidate.work_item_id, head_sha, source_job_id)
    else {
        return;
    };
    let same = same_host(prior.host.as_deref(), Some(retry_host));
    if prior.retry_host.as_deref() == Some(retry_host)
        && same == prior.same_host_retry
        && prior.retry_job_id.as_deref() == Some(tip.id.as_str())
    {
        return;
    }
    let _ = work_db.update_ci_failure_classification(
        &candidate.work_item_id,
        head_sha,
        source_job_id,
        CiFailureClassificationPatch {
            retry_job_id: Some(tip.id.clone()),
            retry_host: Some(retry_host.to_owned()),
            same_host_retry: Some(same),
            ..CiFailureClassificationPatch::default()
        },
    );
}

/// Reconcile host / same-host flags on outstanding automatic retries during
/// in-progress and green CI polls (when `on_ci_failure_detected` does not run).
pub(crate) async fn reconcile_outstanding_infra_retries(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    make_reader: CiLogReaderFactory,
) {
    if !publisher.feature_flag_enabled(CI_INFRA_FAILURE_RETRY_FLAG)
        && !publisher.feature_flag_enabled(CI_BG_COORDINATOR_JUDGEMENT_FLAG)
    {
        return;
    }
    let Ok(rows) = work_db.list_outstanding_infra_retries(&candidate.work_item_id, head_sha) else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    let task_reader = crate::ci_watch::try_task_ci_log_reader_factory();
    let sweep_deadline = Instant::now() + PROVIDER_SWEEP_BUDGET;
    let mut changed = false;
    for (row, stored_url) in rows {
        let Some(url) = stored_url.filter(|u| !u.is_empty()) else {
            continue;
        };
        if remaining_timeout(sweep_deadline).is_none() {
            break;
        }
        let reader = match &task_reader {
            Some(f) => f(CiProvider::Buildkite, &url),
            None => make_reader(CiProvider::Buildkite, &url),
        };
        let Some(build) = provider_call(sweep_deadline, || reader.read_build_record())
            .await
            .and_then(|res| res.ok())
            .flatten()
        else {
            continue;
        };
        let job = row
            .retry_job_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|id| build.job(id))
            .or_else(|| follow_retry_chain(&build, &row.job_id).filter(|tip| tip.id != row.job_id));
        let Some(job) = job else {
            continue;
        };
        let retry_host = job.agent_name.as_deref().filter(|h| !h.is_empty());
        let Some(retry_host) = retry_host else {
            continue;
        };
        let same = same_host(row.host.as_deref(), Some(retry_host));
        if work_db
            .update_ci_failure_classification(
                &candidate.work_item_id,
                head_sha,
                &row.job_id,
                CiFailureClassificationPatch {
                    retry_job_id: Some(job.id.clone()),
                    retry_host: Some(retry_host.to_owned()),
                    same_host_retry: Some(same),
                    ..CiFailureClassificationPatch::default()
                },
            )
            .ok()
            .flatten()
            .is_some()
        {
            changed = true;
        }
    }
    if changed {
        publisher
            .publish_work_item_runtime_changed(&candidate.product_id, &candidate.work_item_id, "ci_failure_classified")
            .await;
    }
}

fn record_settled_existing_verdict(
    existing: &boss_protocol::CiFailureClassification,
    saw_concrete_code_failure: &mut bool,
    unclear_jobs: &mut Vec<CiUnclearJobSummary>,
) {
    match existing.verdict.as_str() {
        "code" | "deterministic" => {
            *saw_concrete_code_failure = true;
        }
        "unclear" | "indeterminate" => {
            unclear_jobs.push(
                CiUnclearJobSummary::builder()
                    .job_id(existing.job_id.clone())
                    .check_name(existing.check_name.clone())
                    .verdict(existing.verdict.clone())
                    .maybe_build_id(existing.build_id.clone())
                    .maybe_host(existing.host.clone())
                    .maybe_log_excerpt(existing.log_excerpt.clone())
                    .maybe_reason(existing.signal_label.clone())
                    .build(),
            );
        }
        _ => {}
    }
}

#[derive(bon::Builder)]
struct AmbiguousJobContext<'a> {
    failure: &'a RequiredCheckFailure,
    job_id: &'a str,
    job_record: Option<&'a BuildkiteJob>,
    evidence: &'a JobEvidence,
    verdict: &'a Verdict,
    build_id: Option<&'a str>,
    host: Option<&'a str>,
    log_excerpt: Option<&'a str>,
}

enum AmbiguousCoordinatorStep {
    Pending,
    RetryAsInfra { reason: String },
    ClassifiedCode,
    ClassifiedUnclear { reason: String },
    Fallback,
}

async fn evaluate_ambiguous_with_coordinator(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    ctx: AmbiguousJobContext<'_>,
    reader: &dyn CiLogReader,
    sweep_deadline: Instant,
) -> AmbiguousCoordinatorStep {
    match work_db.find_ci_ambiguous_judgement(&candidate.work_item_id, head_sha, ctx.job_id) {
        Ok(Some(CiJudgementLookup::Pending { .. })) => return AmbiguousCoordinatorStep::Pending,
        Ok(Some(ref lookup @ CiJudgementLookup::Resolved { .. })) => {
            if let Some(resolved) = WorkDb::parse_resolved_ambiguous_judgement(lookup) {
                return match resolved.classification {
                    CiCoordinatorClassification::Infrastructure => AmbiguousCoordinatorStep::RetryAsInfra {
                        reason: resolved.reason,
                    },
                    CiCoordinatorClassification::Code => AmbiguousCoordinatorStep::ClassifiedCode,
                    CiCoordinatorClassification::Unclear => AmbiguousCoordinatorStep::ClassifiedUnclear {
                        reason: resolved.reason,
                    },
                };
            }
            return AmbiguousCoordinatorStep::Fallback;
        }
        Ok(Some(CiJudgementLookup::Fallback { .. })) => return AmbiguousCoordinatorStep::Fallback,
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                job_id = %ctx.job_id,
                ?err,
                "ci_infra_triage: coordinator ambiguous-judgement lookup failed; falling back"
            );
            return AmbiguousCoordinatorStep::Fallback;
        }
    }

    // Another job's active judgement already owns the item's coordinator slot.
    // Defer before spending provider time collecting an event we cannot enqueue.
    if work_db
        .get_active_gatekeeper_event_for_item(&candidate.work_item_id)
        .ok()
        .flatten()
        .is_some()
    {
        return AmbiguousCoordinatorStep::Pending;
    }

    let pr_diff_summary = crate::ci_watch::fetch_pr_diff_summary(&candidate.pr_url, sweep_deadline).await;
    let recent_job_history = gather_job_history(
        work_db,
        candidate,
        &ctx.failure.name,
        ctx.job_record,
        Some(reader),
        pr_diff_summary.head_ref_name.as_deref(),
        sweep_deadline,
    )
    .await;
    let req = CiAmbiguousClassificationRequest::builder()
        .job_id(ctx.job_id)
        .check_name(ctx.failure.name.clone())
        .deterministic_summary(ctx.verdict.summary())
        .deterministic_verdict(ctx.verdict.kind())
        .head_sha(head_sha)
        .job_state(ctx.evidence.state.clone())
        .pr_diff_summary(pr_diff_summary)
        .pr_url(candidate.pr_url.clone())
        .provider_url(ctx.failure.target_url.clone())
        .recent_job_history(recent_job_history)
        .maybe_build_id(ctx.build_id.map(str::to_owned))
        .maybe_exit_status(ctx.evidence.exit_status)
        .maybe_host(ctx.host.map(str::to_owned))
        .maybe_log_excerpt(ctx.log_excerpt.map(str::to_owned))
        .maybe_signal_reason(ctx.evidence.signal_reason.clone())
        .build();
    let Ok(payload_json) = serde_json::to_string(&req) else {
        return AmbiguousCoordinatorStep::Fallback;
    };
    match work_db.enqueue_ci_judgement_event(
        &candidate.work_item_id,
        GatekeeperTriggerKind::CiAmbiguousClassification,
        head_sha,
        ctx.job_id,
        &payload_json,
    ) {
        Ok(GatekeeperIngressOutcome::Queued { .. } | GatekeeperIngressOutcome::AlreadyActive) => {
            AmbiguousCoordinatorStep::Pending
        }
        Ok(
            GatekeeperIngressOutcome::Passthrough { .. }
            | GatekeeperIngressOutcome::Withdrawn { .. }
            | GatekeeperIngressOutcome::TaskMissing
            | GatekeeperIngressOutcome::LiveSignalCapped,
        ) => AmbiguousCoordinatorStep::Fallback,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                job_id = %ctx.job_id,
                ?err,
                "ci_infra_triage: failed to enqueue ci_ambiguous_classification; falling back"
            );
            AmbiguousCoordinatorStep::Fallback
        }
    }
}

async fn maybe_defer_for_fair_test_judgement(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    unclear_jobs: &[CiUnclearJobSummary],
    build_reader: &(dyn Fn(CiProvider, &str) -> Box<dyn CiLogReader> + Send + Sync),
    sweep_deadline: Instant,
) -> bool {
    let Ok(Some(prior_attempt)) = work_db.find_refundable_ci_attempt_for_head(&candidate.work_item_id, head_sha) else {
        return false;
    };
    match work_db.find_ci_fair_test_judgement(&candidate.work_item_id, head_sha, &prior_attempt.id) {
        Ok(Some(CiJudgementLookup::Pending { .. })) => return true,
        Ok(Some(CiJudgementLookup::Resolved { .. } | CiJudgementLookup::Fallback { .. })) => return false,
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %prior_attempt.id,
                ?err,
                "ci_infra_triage: fair-test judgement lookup failed; skipping refund prompt"
            );
            return false;
        }
    }
    let primary_failure = failures.first();
    let reader = primary_failure.map(|f| build_reader(f.provider, &f.target_url));
    let check_name = unclear_jobs
        .first()
        .map(|j| j.check_name.as_str())
        .or_else(|| primary_failure.map(|f| f.name.as_str()))
        .unwrap_or("CI");
    let pr_diff_summary = crate::ci_watch::fetch_pr_diff_summary(&candidate.pr_url, sweep_deadline).await;
    let recent_job_history = gather_job_history(
        work_db,
        candidate,
        check_name,
        None,
        reader.as_deref(),
        pr_diff_summary.head_ref_name.as_deref(),
        sweep_deadline,
    )
    .await;
    let prior_failed_checks = parse_failed_check_names(&prior_attempt.failed_checks);
    let revision_summary = prior_attempt
        .revision_task_id
        .as_deref()
        .and_then(|rev_id| work_db.get_work_item(rev_id).ok())
        .and_then(|item| match item {
            WorkItem::Task(t) | WorkItem::Chore(t) => t.completion_summary,
            _ => None,
        });
    let req = CiFairTestJudgementRequest::builder()
        .attempt_id(prior_attempt.id.clone())
        .attempt_trigger_head_sha(prior_attempt.head_sha_at_trigger)
        .head_sha(head_sha)
        .pr_diff_summary(pr_diff_summary)
        .pr_url(candidate.pr_url.clone())
        .prior_failed_checks(prior_failed_checks)
        .recent_job_history(recent_job_history)
        .unclear_jobs(unclear_jobs.to_vec())
        .maybe_revision_summary(revision_summary)
        .maybe_revision_task_id(prior_attempt.revision_task_id)
        .build();
    let Ok(payload_json) = serde_json::to_string(&req) else {
        return false;
    };
    matches!(
        work_db.enqueue_ci_judgement_event(
            &candidate.work_item_id,
            GatekeeperTriggerKind::CiFairTestJudgement,
            head_sha,
            &prior_attempt.id,
            &payload_json,
        ),
        Ok(GatekeeperIngressOutcome::Queued { .. } | GatekeeperIngressOutcome::AlreadyActive)
    )
}

pub(crate) async fn gather_job_history(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    check_name: &str,
    job_record: Option<&BuildkiteJob>,
    reader: Option<&dyn CiLogReader>,
    head_ref_name: Option<&str>,
    sweep_deadline: Instant,
) -> CiJobHistorySummary {
    let mut on_main = Vec::new();
    let mut on_other_prs = Vec::new();
    let mut provider_ok = false;

    if let Some(reader) = reader {
        let current_branch = match provider_call(sweep_deadline, || reader.read_build_record()).await {
            Some(Ok(Some(build))) => Some(build.branch),
            _ => None,
        };
        let step_key = job_record.and_then(|j| j.step_key.as_deref());
        let job_name = job_record.and_then(|j| j.name.as_deref()).or(Some(check_name));
        if let Some(Ok(runs)) =
            provider_call(sweep_deadline, || reader.read_recent_job_history(step_key, job_name)).await
        {
            provider_ok = true;
            for run in runs {
                if current_branch.as_deref() == Some(run.branch.as_str()) || head_ref_name == Some(run.branch.as_str())
                {
                    continue;
                }
                let entry = CiRecentJobRun::builder()
                    .job_id(run.job_id)
                    .branch(run.branch.clone())
                    .state(run.state)
                    .url(run.web_url.unwrap_or_default())
                    .maybe_build_id((!run.build_number.is_empty()).then_some(run.build_number))
                    .maybe_host(run.host)
                    .build();
                if run.branch == "main" || run.branch == "master" {
                    if on_main.len() < 8 {
                        on_main.push(entry);
                    }
                } else if on_other_prs.len() < 8 {
                    on_other_prs.push(entry);
                }
            }
        }
    }

    if let Ok(other_rows) =
        work_db.list_recent_product_ci_classifications(&candidate.product_id, check_name, &candidate.work_item_id, 8)
    {
        for row in other_rows {
            if on_other_prs.len() >= 8 {
                break;
            }
            if !on_other_prs.iter().any(|r| r.job_id == row.job_id) {
                on_other_prs.push(
                    CiRecentJobRun::builder()
                        .job_id(row.job_id)
                        .branch(row.pr_url.clone())
                        .state(format!("failed ({})", row.verdict))
                        .url(row.pr_url)
                        .maybe_build_id(row.build_id)
                        .maybe_host(row.host)
                        .build(),
                );
            }
        }
    }

    let status = if provider_ok || !on_main.is_empty() || !on_other_prs.is_empty() {
        "ok"
    } else {
        "unavailable"
    };
    CiJobHistorySummary::builder()
        .on_main(on_main)
        .on_other_prs(on_other_prs)
        .status(status)
        .maybe_reason((status == "unavailable").then(|| "provider job history unavailable".to_owned()))
        .build()
}

fn parse_failed_check_names(failed_checks_json: &str) -> Vec<String> {
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(failed_checks_json) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter_map(|v| v.get("name").and_then(serde_json::Value::as_str).map(str::to_owned))
        .collect()
}

pub(crate) async fn build_exhausted_budget_request(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    used: i64,
    budget: i64,
    make_reader: CiLogReaderFactory,
) -> CiExhaustedBudgetRequest {
    let sweep_deadline = Instant::now() + PROVIDER_SWEEP_BUDGET;
    let task_reader = crate::ci_watch::try_task_ci_log_reader_factory();
    let build_reader = |provider: CiProvider, url: &str| -> Box<dyn CiLogReader> {
        match &task_reader {
            Some(f) => f(provider, url),
            None => make_reader(provider, url),
        }
    };
    let stored_classifications = work_db
        .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
        .unwrap_or_default();
    let mut current_failures = Vec::with_capacity(failures.len());
    for failure in failures {
        let matching = stored_classifications.iter().find(|c| {
            c.head_sha == head_sha
                && (failure.provider_job_id.as_deref().is_some_and(|id| c.job_id == id) || c.check_name == failure.name)
        });
        let mut host = matching.and_then(|c| c.host.clone());
        let mut log_excerpt = matching.and_then(|c| c.log_excerpt.clone());
        if log_excerpt.is_none()
            && let Some(job_id) = failure.provider_job_id.as_deref()
            && remaining_timeout(sweep_deadline).is_some()
        {
            let reader = build_reader(failure.provider, &failure.target_url);
            if host.is_none() {
                host = provider_call(sweep_deadline, || reader.read_host(job_id))
                    .await
                    .and_then(|r| r.ok())
                    .and_then(|(h, _)| h)
                    .filter(|h| !h.is_empty());
            }
            if let Some(Ok(raw_tail)) = provider_call(sweep_deadline, || reader.read_log_tail(job_id, 80)).await {
                let cleaned = clean_buildkite_log(&raw_tail);
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    log_excerpt = Some(if trimmed.chars().count() <= MAX_EXCERPT_CHARS {
                        trimmed.to_owned()
                    } else {
                        let mut s: String = trimmed.chars().take(MAX_EXCERPT_CHARS).collect();
                        s.push('…');
                        s
                    });
                }
            }
        }
        current_failures.push(
            CiCurrentFailureSummary::builder()
                .check_name(failure.name.clone())
                .conclusion(failure.conclusion.clone())
                .target_url(failure.target_url.clone())
                .maybe_host(host)
                .maybe_job_id(failure.provider_job_id.clone())
                .maybe_log_excerpt(log_excerpt)
                .build(),
        );
    }

    let prior_rows = work_db
        .list_ci_remediations(
            Some(&candidate.product_id),
            &[],
            Some(&candidate.work_item_id),
            Some(10),
        )
        .unwrap_or_default();
    let prior_attempts: Vec<CiPriorAttemptSummary> = prior_rows
        .into_iter()
        .map(|a| {
            let revision_summary = a
                .revision_task_id
                .as_deref()
                .and_then(|rev_id| work_db.get_work_item(rev_id).ok())
                .and_then(|item| match item {
                    WorkItem::Task(t) | WorkItem::Chore(t) => t.completion_summary,
                    _ => None,
                });
            CiPriorAttemptSummary::builder()
                .attempt_id(a.id)
                .head_sha_at_trigger(a.head_sha_at_trigger)
                .status(a.status)
                .maybe_failure_reason(a.failure_reason)
                .maybe_head_sha_after(a.head_sha_after)
                .maybe_revision_summary(revision_summary)
                .maybe_triage_class(a.triage_class)
                .build()
        })
        .collect();

    let primary = failures.first();
    let reader = primary.map(|f| build_reader(f.provider, &f.target_url));
    let pr_diff_summary = crate::ci_watch::fetch_pr_diff_summary(&candidate.pr_url, sweep_deadline).await;
    let recent_job_history = gather_job_history(
        work_db,
        candidate,
        primary.map(|f| f.name.as_str()).unwrap_or("CI"),
        None,
        reader.as_deref(),
        pr_diff_summary.head_ref_name.as_deref(),
        sweep_deadline,
    )
    .await;

    CiExhaustedBudgetRequest::builder()
        .attempts_used(used)
        .current_failures(current_failures)
        .effective_budget(budget)
        .head_sha(head_sha)
        .pr_diff_summary(pr_diff_summary)
        .pr_url(candidate.pr_url.clone())
        .prior_attempts(prior_attempts)
        .recent_job_history(recent_job_history)
        .build()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use boss_execution_contracts::ExecutionPublisher;
    use boss_protocol::FrontendEvent;
    use tempfile::tempdir;

    use super::*;
    use crate::ci_log_reader::{JobOutcome, JobRetry};
    use crate::ci_watch::on_ci_failure_detected;
    use crate::test_support::{create_test_chore_manual, create_test_product_with_repo};
    use crate::work::{
        CiRemediationInsertInput, CreateRevisionInput, PrOpenState, StaticPrStateChecker, WorkDb, WorkItem,
        WorkItemPatch,
    };
    use crate::{OpenPrCiStatus, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState};

    struct FlagPublisher {
        infra_flag_enabled: bool,
    }

    #[async_trait]
    impl ExecutionPublisher for FlagPublisher {
        async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
        async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
        async fn publish_frontend_event_on_product(&self, _: &str, _: FrontendEvent) {}
        fn feature_flag_enabled(&self, flag_name: &str) -> bool {
            flag_name == CI_INFRA_FAILURE_RETRY_FLAG && self.infra_flag_enabled
        }
    }

    #[derive(Default)]
    struct MockBuildkiteState {
        build: Option<BuildkiteBuild>,
        logs: HashMap<String, String>,
        retried_jobs: Vec<String>,
        retry_response: Option<Result<String, String>>,
        build_reads: usize,
        log_reads: usize,
        retry_hangs: bool,
    }

    thread_local! {
        static MOCK_BK: std::cell::RefCell<Arc<Mutex<MockBuildkiteState>>> =
            std::cell::RefCell::new(Arc::new(Mutex::new(MockBuildkiteState::default())));
    }

    struct MockBuildkiteReader {
        state: Arc<Mutex<MockBuildkiteState>>,
    }

    #[async_trait]
    impl CiLogReader for MockBuildkiteReader {
        async fn read_log_tail(&self, job_id: &str, _n_lines: usize) -> anyhow::Result<String> {
            let mut guard = self.state.lock().unwrap();
            guard.log_reads += 1;
            guard
                .logs
                .get(job_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing mock log for {job_id}"))
        }
        async fn read_log_full(&self, job_id: &str) -> anyhow::Result<String> {
            self.read_log_tail(job_id, LOG_TAIL_LINES).await
        }
        async fn read_build_record(&self) -> anyhow::Result<Option<BuildkiteBuild>> {
            let mut guard = self.state.lock().unwrap();
            guard.build_reads += 1;
            Ok(guard.build.clone())
        }
        async fn retry_job(&self, job_id: &str) -> anyhow::Result<String> {
            let (hangs, response) = {
                let mut guard = self.state.lock().unwrap();
                if guard.retry_hangs {
                    (true, None)
                } else {
                    guard.retried_jobs.push(job_id.to_owned());
                    let result = match &guard.retry_response {
                        Some(Ok(resp)) => Ok(resp.clone()),
                        Some(Err(err)) => Err(anyhow::anyhow!("{err}")),
                        None => Ok(format!(
                            "Retried job {job_id} -> https://buildkite.com/spinyfin/mono/builds/32156#retry-of-{job_id}"
                        )),
                    };
                    (false, Some(result))
                }
            };
            if hangs {
                std::future::pending::<()>().await;
            }
            response.expect("retry_hangs returns via pending")
        }
        async fn retrigger(&self, id: &str) -> anyhow::Result<String> {
            Ok(id.to_owned())
        }
        fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
            format!("bk job log {job_id}")
        }
    }

    fn mock_factory(_provider: CiProvider, _url: &str) -> Box<dyn CiLogReader> {
        let state = MOCK_BK.with(|cell| cell.borrow().clone());
        Box::new(MockBuildkiteReader { state })
    }

    fn install_mock(state: MockBuildkiteState) -> Arc<Mutex<MockBuildkiteState>> {
        let arc = Arc::new(Mutex::new(state));
        MOCK_BK.with(|cell| *cell.borrow_mut() = arc.clone());
        crate::ci_watch::ci_log_reader_hooks::set_factory(Some(mock_factory));
        arc
    }

    fn open_temp_db() -> (tempfile::TempDir, WorkDb) {
        let dir = tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        (dir, db)
    }

    fn setup_in_review_chore(db: &WorkDb, pr_url: &str, head_sha: &str) -> PendingMergeCheck {
        let prod = create_test_product_with_repo(db, "mono", Some("git@github.com:spinyfin/mono.git"));
        let chore = create_test_chore_manual(db, prod.id.clone(), "PR chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            rusqlite::params![chore.id, head_sha],
        )
        .unwrap();
        PendingMergeCheck {
            work_item_id: chore.id,
            product_id: prod.id,
            pr_url: pr_url.to_owned(),
        }
    }

    fn failing_probe(
        pr_url: &str,
        head_sha: &str,
        failure: RequiredCheckFailure,
    ) -> (PrLifecycleProbe, Vec<RequiredCheckFailure>) {
        failing_probe_many(pr_url, head_sha, vec![failure])
    }

    fn failing_probe_many(
        pr_url: &str,
        head_sha: &str,
        failures: Vec<RequiredCheckFailure>,
    ) -> (PrLifecycleProbe, Vec<RequiredCheckFailure>) {
        let probe = PrLifecycleProbe::builder()
            .url(pr_url.to_owned())
            .state(PrLifecycleState::Open(OpenPrStatus {
                ci: OpenPrCiStatus::Failing {
                    failures: failures.clone(),
                },
                ..OpenPrStatus::clean()
            }))
            .base_ref_oid("base-1")
            .head_ref_oid(head_sha.to_owned())
            .head_ref_name("feature/test")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build();
        (probe, failures)
    }

    fn bk_failure(build_num: u64, job_id: &str) -> RequiredCheckFailure {
        RequiredCheckFailure {
            name: "buildkite/mono/bazel-build-test".into(),
            conclusion: "FAILURE".into(),
            target_url: format!("https://buildkite.com/spinyfin/mono/builds/{build_num}#{job_id}"),
            provider: CiProvider::Buildkite,
            provider_job_id: Some(job_id.into()),
            job_key: Some("bazel-build-test".into()),
        }
    }

    fn bk_failure_named(name: &str, build_num: u64, job_id: &str) -> RequiredCheckFailure {
        RequiredCheckFailure {
            name: name.into(),
            conclusion: "FAILURE".into(),
            target_url: format!("https://buildkite.com/spinyfin/mono/builds/{build_num}#{job_id}"),
            provider: CiProvider::Buildkite,
            provider_job_id: Some(job_id.into()),
            job_key: Some(name.rsplit('/').next().unwrap_or(name).into()),
        }
    }

    fn bk_check_without_job(build_num: u64, job_key: &str) -> RequiredCheckFailure {
        RequiredCheckFailure {
            name: format!("buildkite/mono/{job_key}"),
            conclusion: "FAILURE".into(),
            target_url: format!("https://buildkite.com/spinyfin/mono/builds/{build_num}"),
            provider: CiProvider::Buildkite,
            provider_job_id: None,
            job_key: Some(job_key.into()),
        }
    }

    fn failed_job(id: &str, step_key: &str, host: &str) -> BuildkiteJob {
        BuildkiteJob {
            id: id.into(),
            name: Some(step_key.into()),
            step_key: Some(step_key.into()),
            agent_name: Some(host.into()),
            outcome: JobOutcome {
                state: "failed".into(),
                exit_status: Some(1),
                signal_reason: None,
            },
            retry: JobRetry::default(),
            ..Default::default()
        }
    }

    const DISK_FULL_LOG: &str = "\
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/BUILD.bazel:6:13: Compiling Rust rlib failed: java.io.IOException: /Volumes/ssd/bazel/disk_cache/cas/aa/bb (No space left on device)
FAILED: Build did NOT complete successfully
";

    const EXIT_34_LOG: &str = "\
ERROR: /Volumes/ssd/buildkite/builds/rascal-1/spinyfin/mono/tools/boss/BUILD.bazel:14:13: Clippy boss_engine failed: (Exit 34): process_wrapper failed
FAILED: Build did NOT complete successfully
";

    const ARG_TOO_LONG_LOG: &str = "\
thread 'tests::launch' panicked: Os { code: 7, kind: ArgumentListTooLong }
FAIL: //tools/boss/engine/core:engine_lib_test (shard 2 of 11) (Exit 101)
FAILED: Build did NOT complete successfully
";

    #[tokio::test]
    async fn infra_match_retries_job_without_consuming_attempt_and_records_decision() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-1");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 32156,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
                jobs: vec![BuildkiteJob {
                    id: "job-1".into(),
                    name: Some("bazel-build-test".into()),
                    step_key: Some("bazel-build-test".into()),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    retry: JobRetry::default(),
                    ..Default::default()
                }],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-1", bk_failure(32156, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);

        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(!flagged, "infra retry must not block or spawn a CI-fix revision");
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 0);
        assert!(
            db.list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
                .unwrap()
                .is_empty()
        );

        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].decision, "retried");
        assert_eq!(records[0].matched_signature.as_deref(), Some("disk_full"));
        assert_eq!(records[0].host.as_deref(), Some("rascal"));
        assert_eq!(records[0].build_id.as_deref(), Some("32156"));
        assert_eq!(records[0].job_id, "job-1");
        assert_eq!(
            records[0].summary_line(),
            "Infrastructure failure on rascal (disk full): retried, no attempt used"
        );

        // Attached onto Task/Chore for the CI popover and CLI, and onto CiBudgetSnapshot.
        let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&candidate.work_item_id).unwrap() else {
            panic!("expected task or chore");
        };
        assert_eq!(task.ci_failure_classifications.len(), 1);
        assert_eq!(task.ci_failure_classifications[0].id, records[0].id);

        let budget = db.ci_budget_snapshot(&candidate.work_item_id).unwrap().unwrap();
        assert_eq!(budget.used, 0);
        assert_eq!(budget.recent_classifications.len(), 1);
        assert_eq!(budget.recent_classifications[0].id, records[0].id);
    }

    #[tokio::test]
    async fn one_retry_bound_falls_back_and_flags_same_host_retry() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-1");
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);

        // First failure on rascal -> auto-retried.
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 32156,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
                jobs: vec![BuildkiteJob {
                    id: "job-1".into(),
                    name: Some("bazel-build-test".into()),
                    step_key: Some("bazel-build-test".into()),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    retry: JobRetry::default(),
                    ..Default::default()
                }],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            retry_response: Some(Ok(
                "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/32156#job-2".into(),
            )),
            ..Default::default()
        });
        let (probe1, failures1) = failing_probe(pr_url, "sha-1", bk_failure(32156, "job-1"));
        assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe1, &failures1).await);
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);

        // Second failure: retry job-2 ALSO lands on rascal and fails with disk full.
        {
            let mut guard = mock.lock().unwrap();
            guard.build = Some(BuildkiteBuild {
                commit: String::new(),
                number: 32156,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
                jobs: vec![
                    BuildkiteJob {
                        id: "job-1".into(),
                        step_key: Some("bazel-build-test".into()),
                        agent_name: Some("rascal".into()),
                        outcome: JobOutcome {
                            state: "failed".into(),
                            exit_status: Some(1),
                            signal_reason: None,
                        },
                        retry: JobRetry {
                            superseded: true,
                            source_job_id: None,
                        },
                        ..Default::default()
                    },
                    BuildkiteJob {
                        id: "job-2".into(),
                        step_key: Some("bazel-build-test".into()),
                        agent_name: Some("rascal".into()),
                        outcome: JobOutcome {
                            state: "failed".into(),
                            exit_status: Some(1),
                            signal_reason: None,
                        },
                        retry: JobRetry {
                            superseded: false,
                            source_job_id: Some("job-1".into()),
                        },
                        ..Default::default()
                    },
                ],
            });
            guard.logs.insert("job-2".into(), DISK_FULL_LOG.into());
        }

        let (probe2, failures2) = failing_probe(pr_url, "sha-1", bk_failure(32156, "job-2"));
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe2, &failures2).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(
            flagged,
            "second failure after 1 auto-retry must fall back to CI-fix path"
        );
        assert_eq!(
            mock.lock().unwrap().retried_jobs,
            vec!["job-1"],
            "must never retry a job more than once"
        );
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);

        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        let fallback = records.iter().find(|r| r.job_id == "job-2").expect("job-2 record");
        assert_eq!(fallback.decision, "fallback_retry_limit");
        assert_eq!(fallback.prior_host.as_deref(), Some("rascal"));
        assert_eq!(fallback.host.as_deref(), Some("rascal"));
        assert!(fallback.same_host_retry, "same-host retry must be flagged");
        assert_eq!(fallback.retry_source_job_id.as_deref(), Some("job-1"));
    }

    #[tokio::test]
    async fn infra_failure_following_ci_fix_attempt_refunds_attempt_even_at_budget_limit() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-after-fix");
        let checker = StaticPrStateChecker(PrOpenState::Open);

        // Simulate 3 prior attempts used (budget = 3), where attempt 3 pushed `sha-after-fix`.
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: candidate.product_id.clone(),
                work_item_id: candidate.work_item_id.clone(),
                pr_url: candidate.pr_url.clone(),
                pr_number: 4299,
                head_branch: "feature/test".into(),
                head_sha_at_trigger: "sha-before-fix".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(candidate.work_item_id.clone())
                    .description("Fix CI")
                    .created_via(format!("ci-fix:{}", attempt.id))
                    .ci_fix(true)
                    .build(),
                &checker,
            )
            .unwrap();
        db.set_ci_remediation_revision_task_id(&attempt.id, &rev.id).unwrap();
        // Close the revision and mark the attempt superseded by `sha-after-fix`,
        // and bump ci_attempts_used to 3 (at full budget!).
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&rev.id])
                .unwrap();
            conn.execute(
                "UPDATE tasks SET ci_attempts_used = 3 WHERE id = ?1",
                [&candidate.work_item_id],
            )
            .unwrap();
        }
        db.mark_ci_remediation_abandoned_with_head(&attempt.id, "new_head_sha_inflight", Some("sha-after-fix"))
            .unwrap();
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 3);

        // Follow-up build 32196 on rascal hits Exit 34.
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 32196,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/32196".into(),
                jobs: vec![BuildkiteJob {
                    id: "job-32196".into(),
                    step_key: Some("bazel-build-test".into()),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    ..Default::default()
                }],
            }),
            logs: HashMap::from([("job-32196".into(), EXIT_34_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-after-fix", bk_failure(32196, "job-32196"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(!flagged, "must retry and refund rather than exhausting");
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-32196"]);
        assert_eq!(
            db.get_ci_attempts_used(&candidate.work_item_id).unwrap(),
            2,
            "preceding CI-fix attempt must be refunded from 3 to 2"
        );
        let refreshed_attempt = db.get_ci_remediation(&attempt.id).unwrap().unwrap();
        assert_eq!(refreshed_attempt.consumes_budget, 0);

        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert_eq!(records[0].decision, "retried_and_refunded");
        assert_eq!(records[0].refunded_attempt_id.as_deref(), Some(attempt.id.as_str()));
    }

    #[tokio::test]
    async fn flag_off_preserves_exact_existing_behavior_without_retries_or_classifications() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-flag-off");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 32156,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/32156".into(),
                jobs: vec![BuildkiteJob {
                    id: "job-1".into(),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(1),
                        signal_reason: None,
                    },
                    ..Default::default()
                }],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-flag-off", bk_failure(32156, "job-1"));
        let pub_off = FlagPublisher {
            infra_flag_enabled: false,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);

        let flagged = on_ci_failure_detected(&db, &pub_off, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "flag-off must dispatch normal CI-fix revision");
        assert!(mock.lock().unwrap().retried_jobs.is_empty());
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
        assert!(
            db.list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
                .unwrap()
                .is_empty(),
            "flag-off must write no classification records"
        );
    }

    #[tokio::test]
    async fn non_infra_argument_list_too_long_dispatches_fix_and_records_classification() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-real-bug");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 32182,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/32182".into(),
                jobs: vec![BuildkiteJob {
                    id: "job-32182".into(),
                    agent_name: Some("empiricist".into()),
                    outcome: JobOutcome {
                        state: "failed".into(),
                        exit_status: Some(3),
                        signal_reason: None,
                    },
                    ..Default::default()
                }],
            }),
            logs: HashMap::from([("job-32182".into(), ARG_TOO_LONG_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-real-bug", bk_failure(32182, "job-32182"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);

        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "real test failure must dispatch a CI-fix revision");
        assert!(mock.lock().unwrap().retried_jobs.is_empty());
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);

        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].verdict, "deterministic");
        assert_eq!(records[0].decision, "dispatch_fix");
        assert_eq!(records[0].host.as_deref(), Some("empiricist"));
        assert!(records[0].matched_signature.is_none());
    }

    #[tokio::test]
    async fn mixed_infra_then_real_failure_assigns_only_the_real_check() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-mixed");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40001,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40001".into(),
                jobs: vec![
                    failed_job("job-infra", "bazel-build-test", "rascal"),
                    failed_job("job-real", "checks", "rascal"),
                ],
            }),
            logs: HashMap::from([
                ("job-infra".into(), DISK_FULL_LOG.into()),
                ("job-real".into(), ARG_TOO_LONG_LOG.into()),
            ]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe_many(
            pr_url,
            "sha-mixed",
            vec![
                bk_failure_named("buildkite/mono/bazel-build-test", 40001, "job-infra"),
                bk_failure_named("buildkite/mono/checks", 40001, "job-real"),
            ],
        );
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "real failure must still dispatch a CI-fix revision");
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-infra"]);
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
        let remediations = db
            .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
            .unwrap();
        assert_eq!(remediations.len(), 1);
        assert_eq!(remediations[0].consumes_budget, 1);
        assert!(
            remediations[0].failed_checks.contains("job-real"),
            "failed_checks must name the real failure: {}",
            remediations[0].failed_checks
        );
        assert!(
            !remediations[0].failed_checks.contains("job-infra"),
            "retried infra job must not be encoded as the CI-fix target: {}",
            remediations[0].failed_checks
        );
    }

    #[tokio::test]
    async fn sibling_jobs_under_one_check_classify_mixed_real_and_infra() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-siblings");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40002,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40002".into(),
                jobs: vec![
                    failed_job("job-infra", "bazel-build-test", "rascal"),
                    failed_job("job-real", "bazel-build-test", "rascal"),
                ],
            }),
            logs: HashMap::from([
                ("job-infra".into(), DISK_FULL_LOG.into()),
                ("job-real".into(), ARG_TOO_LONG_LOG.into()),
            ]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-siblings", bk_check_without_job(40002, "bazel-build-test"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "sibling real failure must dispatch a CI-fix revision");
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-infra"]);
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert!(records.iter().any(|r| r.job_id == "job-infra" && r.is_auto_retry()));
        assert!(
            records
                .iter()
                .any(|r| r.job_id == "job-real" && r.decision == "dispatch_fix")
        );
        assert!(records.iter().all(|r| r.refunded_attempt_id.is_none()));
    }

    #[tokio::test]
    async fn two_independent_infra_jobs_each_get_a_retry() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-two-infra");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40003,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40003".into(),
                jobs: vec![
                    failed_job("job-a", "bazel-build-test", "rascal"),
                    failed_job("job-b", "bazel-build-test", "empiricist"),
                ],
            }),
            logs: HashMap::from([
                ("job-a".into(), DISK_FULL_LOG.into()),
                ("job-b".into(), EXIT_34_LOG.into()),
            ]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-two-infra", bk_check_without_job(40003, "bazel-build-test"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(!flagged, "pure infra siblings must not dispatch a CI-fix");
        let mut retried = mock.lock().unwrap().retried_jobs.clone();
        retried.sort();
        assert_eq!(retried, vec!["job-a", "job-b"]);
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 0);
    }

    async fn seed_follow_up_at_budget_limit(
        db: &WorkDb,
        candidate: &PendingMergeCheck,
        checker: &StaticPrStateChecker,
        follow_up_sha: &str,
    ) -> String {
        let attempt = db
            .insert_ci_remediation(CiRemediationInsertInput {
                product_id: candidate.product_id.clone(),
                work_item_id: candidate.work_item_id.clone(),
                pr_url: candidate.pr_url.clone(),
                pr_number: 4299,
                head_branch: "feature/test".into(),
                head_sha_at_trigger: "sha-before-fix".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        let rev = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(candidate.work_item_id.clone())
                    .description("Fix CI")
                    .created_via(format!("ci-fix:{}", attempt.id))
                    .ci_fix(true)
                    .build(),
                checker,
            )
            .unwrap();
        db.set_ci_remediation_revision_task_id(&attempt.id, &rev.id).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&rev.id])
                .unwrap();
            conn.execute(
                "UPDATE tasks SET ci_attempts_used = 3 WHERE id = ?1",
                [&candidate.work_item_id],
            )
            .unwrap();
        }
        db.mark_ci_remediation_abandoned_with_head(&attempt.id, "new_head_sha_inflight", Some(follow_up_sha))
            .unwrap();
        attempt.id
    }

    #[tokio::test]
    async fn infra_retry_api_error_still_refunds_at_budget_limit() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-after-fix-err");
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let attempt_id = seed_follow_up_at_budget_limit(&db, &candidate, &checker, "sha-after-fix-err").await;
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40004,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40004".into(),
                jobs: vec![failed_job("job-err", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-err".into(), EXIT_34_LOG.into())]),
            retry_response: Some(Err("buildkite 503".into())),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-after-fix-err", bk_failure(40004, "job-err"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-err"]);
        assert!(
            flagged,
            "retry API error must fall back and dispatch CI-fix immediately after refunding"
        );
        let prior = db.get_ci_remediation(&attempt_id).unwrap().unwrap();
        assert_eq!(prior.consumes_budget, 0, "prior attempt must be refunded");
        let remediations = db
            .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
            .unwrap();
        let new_fix = remediations
            .iter()
            .find(|r| r.id != attempt_id)
            .expect("CI-fix remediation must be minted on retry API error");
        assert!(
            new_fix.failed_checks.contains("job-err"),
            "failed_checks must name the job whose retry failed: {}",
            new_fix.failed_checks
        );
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert_eq!(records[0].decision, "fallback_retry_failed");
        assert_eq!(records[0].refunded_attempt_id.as_deref(), Some(attempt_id.as_str()));
    }

    #[tokio::test]
    async fn infra_retry_timeout_still_refunds_at_budget_limit() {
        tokio::time::pause();
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-after-fix-to");
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let attempt_id = seed_follow_up_at_budget_limit(&db, &candidate, &checker, "sha-after-fix-to").await;
        let _mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40005,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40005".into(),
                jobs: vec![failed_job("job-to", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-to".into(), EXIT_34_LOG.into())]),
            retry_hangs: true,
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-after-fix-to", bk_failure(40005, "job-to"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let detect = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures);
        tokio::pin!(detect);
        tokio::select! {
            biased;
            _ = &mut detect => panic!("retry timeout path completed before the clock advanced"),
            _ = tokio::task::yield_now() => {}
        }
        tokio::time::advance(std::time::Duration::from_secs(21)).await;
        let flagged = detect.await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(
            flagged,
            "retry timeout must fall back and dispatch CI-fix immediately after refunding"
        );
        let prior = db.get_ci_remediation(&attempt_id).unwrap().unwrap();
        assert_eq!(prior.consumes_budget, 0, "prior attempt must be refunded");
        let remediations = db
            .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
            .unwrap();
        let new_fix = remediations
            .iter()
            .find(|r| r.id != attempt_id)
            .expect("CI-fix remediation must be minted on retry timeout");
        assert!(
            new_fix.failed_checks.contains("job-to"),
            "failed_checks must name the job whose retry timed out: {}",
            new_fix.failed_checks
        );
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert_eq!(records[0].decision, "fallback_retry_failed");
        assert_eq!(records[0].refunded_attempt_id.as_deref(), Some(attempt_id.as_str()));
    }

    #[tokio::test]
    async fn ledger_lookup_error_fails_closed_without_retrying() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-ledger");
        {
            let conn = db.connect().unwrap();
            conn.execute_batch("DROP TABLE ci_failure_classifications;").unwrap();
        }
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40006,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40006".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-ledger", bk_failure(40006, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "ledger errors must fall back to the CI-fix path");
        assert!(
            mock.lock().unwrap().retried_jobs.is_empty(),
            "must not call Buildkite retry when the ledger cannot be read"
        );
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
    }

    #[tokio::test]
    async fn reserved_retry_is_not_issued_twice() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-pending");
        db.record_ci_failure_classification(
            CiFailureClassificationInsertInput::builder()
                .product_id(candidate.product_id.clone())
                .work_item_id(candidate.work_item_id.clone())
                .pr_url(pr_url)
                .head_sha("sha-pending")
                .check_name("buildkite/mono/bazel-build-test")
                .job_id("job-1")
                .verdict("infra")
                .decision("pending_retry")
                .build(),
        )
        .unwrap();
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40007,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40007".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-pending", bk_failure(40007, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let _ = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(
            mock.lock().unwrap().retried_jobs.is_empty(),
            "a reserved pending_retry occupies the one-retry bound"
        );
    }

    #[tokio::test]
    async fn same_host_flag_is_recorded_for_running_and_successful_retries() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-host");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40008,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40008".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            retry_response: Some(Ok(
                "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/40008#job-2".into(),
            )),
            ..Default::default()
        });
        let (probe, failures) = failing_probe(pr_url, "sha-host", bk_failure(40008, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);

        {
            let mut guard = mock.lock().unwrap();
            guard.build = Some(BuildkiteBuild {
                commit: String::new(),
                number: 40008,
                branch: "feature/test".into(),
                state: "running".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40008".into(),
                jobs: vec![
                    BuildkiteJob {
                        id: "job-1".into(),
                        agent_name: Some("rascal".into()),
                        retry: JobRetry {
                            superseded: true,
                            source_job_id: None,
                        },
                        ..failed_job("job-1", "bazel-build-test", "rascal")
                    },
                    BuildkiteJob {
                        id: "job-2".into(),
                        agent_name: Some("rascal".into()),
                        outcome: JobOutcome {
                            state: "running".into(),
                            exit_status: None,
                            signal_reason: None,
                        },
                        retry: JobRetry {
                            superseded: false,
                            source_job_id: Some("job-1".into()),
                        },
                        ..Default::default()
                    },
                ],
            });
        }

        reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-host", mock_factory).await;
        let running = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap()
            .into_iter()
            .find(|r| r.job_id == "job-1")
            .unwrap();
        assert!(
            running.same_host_retry,
            "running retry on the same host must be flagged"
        );
        assert_eq!(running.retry_host.as_deref(), Some("rascal"));
        assert_eq!(
            running.summary_line(),
            "Infrastructure failure on rascal (disk full): retried on same host (rascal), no attempt used"
        );

        // Once retry_host is persisted, subsequent sweeps must not re-read the build.
        mock.lock().unwrap().build_reads = 0;
        {
            let mut guard = mock.lock().unwrap();
            if let Some(build) = guard.build.as_mut() {
                build.jobs[1].outcome.state = "passed".into();
            }
        }
        reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-host", mock_factory).await;
        crate::ci_watch::ci_log_reader_hooks::reset();
        assert_eq!(
            mock.lock().unwrap().build_reads,
            0,
            "reconcile must stop reading the build once retry_host is recorded"
        );
        let passed = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap()
            .into_iter()
            .find(|r| r.job_id == "job-1")
            .unwrap();
        assert!(
            passed.same_host_retry,
            "successful retry on the same host must stay flagged"
        );
        assert_eq!(passed.retry_host.as_deref(), Some("rascal"));
    }

    #[tokio::test]
    async fn different_host_retry_persists_retry_host_and_stops_reconcile_reads() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-diff-host");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40010,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40010".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            retry_response: Some(Ok(
                "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/40010#job-2".into(),
            )),
            ..Default::default()
        });
        let (probe, failures) = failing_probe(pr_url, "sha-diff-host", bk_failure(40010, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);

        {
            let mut guard = mock.lock().unwrap();
            guard.build = Some(BuildkiteBuild {
                commit: String::new(),
                number: 40010,
                branch: "feature/test".into(),
                state: "running".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40010".into(),
                jobs: vec![
                    BuildkiteJob {
                        retry: JobRetry {
                            superseded: true,
                            source_job_id: None,
                        },
                        ..failed_job("job-1", "bazel-build-test", "rascal")
                    },
                    BuildkiteJob {
                        id: "job-2".into(),
                        agent_name: Some("empiricist".into()),
                        outcome: JobOutcome {
                            state: "running".into(),
                            exit_status: None,
                            signal_reason: None,
                        },
                        retry: JobRetry {
                            superseded: false,
                            source_job_id: Some("job-1".into()),
                        },
                        ..Default::default()
                    },
                ],
            });
            guard.build_reads = 0;
        }

        reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-diff-host", mock_factory).await;
        assert_eq!(mock.lock().unwrap().build_reads, 1);
        let rec = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap()
            .into_iter()
            .find(|r| r.job_id == "job-1")
            .unwrap();
        assert!(!rec.same_host_retry);
        assert_eq!(rec.retry_host.as_deref(), Some("empiricist"));

        // Subsequent non-failing sweep makes zero build reads because retry_host is persisted.
        mock.lock().unwrap().build_reads = 0;
        reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-diff-host", mock_factory).await;
        crate::ci_watch::ci_log_reader_hooks::reset();
        assert_eq!(mock.lock().unwrap().build_reads, 0);
    }

    #[tokio::test]
    async fn already_classified_job_skips_provider_calls() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-dedup");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40009,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40009".into(),
                jobs: vec![failed_job("job-real", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-real".into(), ARG_TOO_LONG_LOG.into())]),
            ..Default::default()
        });
        let (probe, failures) = failing_probe(pr_url, "sha-dedup", bk_failure(40009, "job-real"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        assert!(on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);
        assert!(mock.lock().unwrap().build_reads > 0);
        mock.lock().unwrap().build_reads = 0;
        mock.lock().unwrap().log_reads = 0;

        // Second sweep on a terminal classification (dispatch_fix) skips provider calls entirely.
        let outcome =
            triage_infra_failures_before_dispatch(&db, &pub_on, &candidate, "sha-dedup", &failures, mock_factory).await;
        crate::ci_watch::ci_log_reader_hooks::reset();
        assert!(matches!(outcome, InfraTriageOutcome::FallbackToFix { .. }));
        assert_eq!(
            mock.lock().unwrap().build_reads,
            0,
            "second sweep must not re-read the build for a terminal classification"
        );
        assert_eq!(mock.lock().unwrap().log_reads, 0);
    }

    #[tokio::test]
    async fn early_dedup_follows_retry_chain_and_dispatches_on_failed_child() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-chain");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40011,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40011".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            retry_response: Some(Ok(
                "Retried job job-1 -> https://buildkite.com/spinyfin/mono/builds/40011#job-2".into(),
            )),
            ..Default::default()
        });
        let (probe, failures) = failing_probe(pr_url, "sha-chain", bk_failure(40011, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);

        // Second probe STILL carries the original #job-1 fragment, while job-2 has already failed on rascal.
        {
            let mut guard = mock.lock().unwrap();
            guard.build = Some(BuildkiteBuild {
                commit: String::new(),
                number: 40011,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40011".into(),
                jobs: vec![
                    BuildkiteJob {
                        retry: JobRetry {
                            superseded: true,
                            source_job_id: None,
                        },
                        ..failed_job("job-1", "bazel-build-test", "rascal")
                    },
                    BuildkiteJob {
                        retry: JobRetry {
                            superseded: false,
                            source_job_id: Some("job-1".into()),
                        },
                        ..failed_job("job-2", "bazel-build-test", "rascal")
                    },
                ],
            });
            guard.logs.insert("job-2".into(), DISK_FULL_LOG.into());
        }

        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(
            flagged,
            "failed retry child must dispatch CI-fix immediately even when check URL still has original job fragment"
        );
        assert_eq!(mock.lock().unwrap().retried_jobs, vec!["job-1"]);
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        let child = records.iter().find(|r| r.job_id == "job-2").expect("job-2 record");
        assert_eq!(child.decision, "fallback_retry_limit");
        assert!(child.same_host_retry);
        assert_eq!(child.prior_host.as_deref(), Some("rascal"));
    }

    #[tokio::test]
    async fn timed_out_retry_accepted_by_provider_never_triggers_second_retry() {
        tokio::time::pause();
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-to-accept");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40012,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40012".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            retry_hangs: true,
            ..Default::default()
        });
        let (probe1, failures1) = failing_probe(pr_url, "sha-to-accept", bk_failure(40012, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);

        let triage1 =
            triage_infra_failures_before_dispatch(&db, &pub_on, &candidate, "sha-to-accept", &failures1, mock_factory);
        tokio::pin!(triage1);
        tokio::select! {
            biased;
            _ = &mut triage1 => panic!("timeout path completed before clock advanced"),
            _ = tokio::task::yield_now() => {}
        }
        tokio::time::advance(std::time::Duration::from_secs(21)).await;
        let outcome1 = triage1.await;
        assert!(matches!(outcome1, InfraTriageOutcome::FallbackToFix { .. }));

        // Buildkite actually accepted the retry before our response timed out, and job-2 later fails with infra.
        {
            let mut guard = mock.lock().unwrap();
            guard.retry_hangs = false;
            guard.build = Some(BuildkiteBuild {
                commit: String::new(),
                number: 40012,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40012".into(),
                jobs: vec![
                    BuildkiteJob {
                        retry: JobRetry {
                            superseded: true,
                            source_job_id: None,
                        },
                        ..failed_job("job-1", "bazel-build-test", "rascal")
                    },
                    BuildkiteJob {
                        retry: JobRetry {
                            superseded: false,
                            source_job_id: Some("job-1".into()),
                        },
                        ..failed_job("job-2", "bazel-build-test", "empiricist")
                    },
                ],
            });
            guard.logs.insert("job-2".into(), DISK_FULL_LOG.into());
        }

        let (probe2, failures2) = failing_probe(pr_url, "sha-to-accept", bk_failure(40012, "job-2"));
        let _ = probe1;
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe2, &failures2).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "child of timed-out retry must fall back to CI-fix");
        assert!(
            mock.lock().unwrap().retried_jobs.is_empty(),
            "must never send a second automatic retry after a timed-out retry"
        );
        let records = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        let child = records.iter().find(|r| r.job_id == "job-2").expect("job-2 record");
        assert_eq!(child.decision, "fallback_retry_limit");
        assert_eq!(child.retry_source_job_id.as_deref(), Some("job-1"));
    }

    #[tokio::test]
    async fn reservation_insert_failure_dispatches_ci_fix_instead_of_stranding_check() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-ins-err");
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_cfc_insert BEFORE INSERT ON ci_failure_classifications
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated insert failure');
                 END;",
            )
            .unwrap();
        }
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40013,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40013".into(),
                jobs: vec![failed_job("job-ins-err", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-ins-err".into(), DISK_FULL_LOG.into())]),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(pr_url, "sha-ins-err", bk_failure(40013, "job-ins-err"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(flagged, "reservation insert failure must not strand the check");
        assert!(mock.lock().unwrap().retried_jobs.is_empty());
        let remediations = db
            .list_ci_remediations(None, &[], Some(&candidate.work_item_id), None)
            .unwrap();
        assert_eq!(remediations.len(), 1);
        assert!(remediations[0].failed_checks.contains("job-ins-err"));
    }

    #[tokio::test]
    async fn reconcile_resolves_retry_via_chain_when_retry_stdout_has_no_url() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-no-url");
        let mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40014,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40014".into(),
                jobs: vec![failed_job("job-1", "bazel-build-test", "rascal")],
            }),
            logs: HashMap::from([("job-1".into(), DISK_FULL_LOG.into())]),
            retry_response: Some(Ok(String::new())),
            ..Default::default()
        });
        let (probe, failures) = failing_probe(pr_url, "sha-no-url", bk_failure(40014, "job-1"));
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        assert!(!on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await);

        let before = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert!(before[0].retry_job_id.is_none());

        {
            let mut guard = mock.lock().unwrap();
            guard.build = Some(BuildkiteBuild {
                commit: String::new(),
                number: 40014,
                branch: "feature/test".into(),
                state: "running".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40014".into(),
                jobs: vec![
                    BuildkiteJob {
                        retry: JobRetry {
                            superseded: true,
                            source_job_id: None,
                        },
                        ..failed_job("job-1", "bazel-build-test", "rascal")
                    },
                    BuildkiteJob {
                        id: "job-2".into(),
                        agent_name: Some("rascal".into()),
                        outcome: JobOutcome {
                            state: "running".into(),
                            exit_status: None,
                            signal_reason: None,
                        },
                        retry: JobRetry {
                            superseded: false,
                            source_job_id: Some("job-1".into()),
                        },
                        ..Default::default()
                    },
                ],
            });
        }

        reconcile_outstanding_infra_retries(&db, &pub_on, &candidate, "sha-no-url", mock_factory).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        let after = db
            .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 10)
            .unwrap();
        assert_eq!(after[0].retry_job_id.as_deref(), Some("job-2"));
        assert_eq!(after[0].retry_host.as_deref(), Some("rascal"));
        assert!(after[0].same_host_retry);
    }

    #[tokio::test]
    async fn build_level_check_with_only_passed_steps_falls_back_to_ci_fix() {
        let (_dir, db) = open_temp_db();
        let pr_url = "https://github.com/spinyfin/mono/pull/4299";
        let candidate = setup_in_review_chore(&db, pr_url, "sha-build-level");
        let _mock = install_mock(MockBuildkiteState {
            build: Some(BuildkiteBuild {
                commit: String::new(),
                number: 40015,
                branch: "feature/test".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/40015".into(),
                jobs: vec![BuildkiteJob {
                    id: "job-passed".into(),
                    step_key: Some("bazel-build-test".into()),
                    agent_name: Some("rascal".into()),
                    outcome: JobOutcome {
                        state: "passed".into(),
                        exit_status: Some(0),
                        signal_reason: None,
                    },
                    retry: JobRetry::default(),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        });

        let (probe, failures) = failing_probe(
            pr_url,
            "sha-build-level",
            bk_check_without_job(40015, "bazel-build-test"),
        );
        let pub_on = FlagPublisher {
            infra_flag_enabled: true,
        };
        let checker = StaticPrStateChecker(PrOpenState::Open);
        let flagged = on_ci_failure_detected(&db, &pub_on, &checker, &candidate, &probe, &failures).await;
        crate::ci_watch::ci_log_reader_hooks::reset();

        assert!(
            flagged,
            "build-level check with no failed jobs and no active auto-retry must not stall as in-flight"
        );
    }

    #[test]
    fn infra_retry_flag_name_matches_the_registered_constant() {
        assert_eq!(CI_INFRA_FAILURE_RETRY_FLAG, "ci_infra_failure_retry");
        assert!(
            boss_feature_flags::REGISTRY
                .iter()
                .any(|spec| spec.name == CI_INFRA_FAILURE_RETRY_FLAG),
            "ci_infra_failure_retry must be a registered feature-flag name"
        );
    }
}
