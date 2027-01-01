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
use boss_feature_flags::{
    CI_BG_COORDINATOR_JUDGEMENT_FLAG, CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG, CI_INFRA_FAILURE_RETRY_FLAG,
    CI_REMOTE_EXECUTOR_CONNECT_FAILURE_FLAG,
};
use boss_protocol::{
    BG_COORDINATOR_CI_SIGNATURE, CiAmbiguousClassificationRequest, CiCoordinatorClassification,
    CiCurrentFailureSummary, CiExhaustedBudgetRequest, CiFairTestJudgementRequest, CiJobHistorySummary,
    CiPriorAttemptSummary, CiRecentJobRun, CiUnclearJobSummary, GatekeeperTriggerKind,
};

use crate::RequiredCheckFailure;
use crate::ci_log_reader::classifier_window::classifier_log;
use crate::ci_log_reader::transient::{
    ClassifyOptions, JobEvidence, LOG_TAIL_LINES, Verdict, classify_job_with_options, clean_buildkite_log,
    is_ambiguous_for_coordinator,
};
use crate::ci_log_reader::{
    BuildkiteJob, CiLogReader, CiLogReaderFactory, CiProvider, PROVIDER_CALL_TIMEOUT, parse_buildkite_build_id,
};
use crate::work::{
    CiFailureClassificationInsertInput, CiFailureClassificationPatch, CiJudgementLookup, GatekeeperIngressOutcome,
    PendingMergeCheck, WorkDb, WorkItem,
};
use boss_ci_log_reader::{
    BuildkiteBuild, follow_retry_chain, incomplete_build, is_in_flight_or_passed_state, is_terminal_failure_state,
    parse_retry_job_id,
};

/// Cap on provider time spent classifying one PR head in a single sweep.
const PROVIDER_SWEEP_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);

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

/// Include durable commit statuses even when GitHub marks them optional.
pub(crate) fn capture_durable_failures(
    work_db: &WorkDb,
    probe: &crate::PrLifecycleProbe,
    failures: &[RequiredCheckFailure],
) -> Vec<RequiredCheckFailure> {
    // The flaky-test record is a commit status, often marked optional by
    // GitHub. It still makes the required Buildkite check fail permanently.
    let mut captured_failures = failures.to_vec();
    if work_db.ci_retry_requires_repair_enabled().unwrap_or(true) {
        for check in &probe.pr_checks {
            let conclusion = check.conclusion.as_deref().unwrap_or("");
            if boss_github::check_runs::is_failed_flaky_changed_test(&check.name, conclusion)
                && !captured_failures.iter().any(|f| f.name == check.name)
            {
                let target_url = check.target_url.clone().unwrap_or_default();
                let provider = boss_github::check_runs::provider_for_url(&target_url);
                let provider_job_id = boss_github::check_runs::parse_provider_job_id(provider, &target_url);
                captured_failures.push(RequiredCheckFailure {
                    job_key: None,
                    name: check.name.clone(),
                    conclusion: conclusion.to_owned(),
                    target_url,
                    provider,
                    provider_job_id,
                });
            }
        }
    }
    captured_failures
}

fn build_log_excerpt(verdict: &Verdict, cleaned_log: Option<&str>) -> Option<String> {
    let raw = match verdict {
        Verdict::Transient { evidence, .. }
        | Verdict::Deterministic { evidence, .. }
        | Verdict::Flaky { evidence, .. } => {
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

/// Build the persisted classification row for a terminal red Buildkite build
/// that has no failing command. Shared by the merge poller and the CI verb
/// handlers so both record the exact same build key, signature, label, and
/// decision.
pub fn incomplete_build_classification_input(
    product_id: &str,
    work_item_id: &str,
    pr_url: &str,
    head_sha: &str,
    check_name: &str,
    build: &BuildkiteBuild,
    evidence: &str,
) -> CiFailureClassificationInsertInput {
    CiFailureClassificationInsertInput::builder()
        .product_id(product_id)
        .work_item_id(work_item_id)
        .pr_url(pr_url)
        .head_sha(head_sha)
        .check_name(check_name)
        .build_id(build.number.to_string())
        .job_id(incomplete_build::key(build))
        .verdict("infra")
        .decision(incomplete_build::DECISION)
        .matched_signature(incomplete_build::SIGNATURE)
        .signal_label(incomplete_build::SIGNAL_LABEL)
        .log_excerpt(evidence)
        .provider_url(&build.web_url)
        .build()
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
    if work_db.ci_retry_requires_repair_enabled().unwrap_or(true) {
        let durable: Vec<_> = failures
            .iter()
            .filter(|f| boss_github::check_runs::is_failed_flaky_changed_test(&f.name, &f.conclusion))
            .collect();
        if !durable.is_empty() {
            for failure in durable {
                let result = work_db.record_ci_failure_classification(
                    CiFailureClassificationInsertInput::builder()
                        .product_id(&candidate.product_id)
                        .work_item_id(&candidate.work_item_id)
                        .pr_url(&candidate.pr_url)
                        .head_sha(head_sha)
                        .check_name(&failure.name)
                        .job_id(format!("commit-status:{}", failure.name))
                        .verdict("code")
                        .decision("dispatch_fix")
                        .signal_label("Changed test was flaky; this commit cannot pass on retry")
                        .provider_url(&failure.target_url)
                        .build(),
                );
                if let Err(err) = result {
                    tracing::warn!(?err, "could not record durable flaky-test classification");
                }
            }
            // No provider retry on a head that the durable gate already rejects.
            return InfraTriageOutcome::fallback_empty();
        }
    }
    let repair_after_retry = work_db.ci_retry_requires_repair_enabled().unwrap_or(true);
    let infra_retry_flag = publisher.feature_flag_enabled(CI_INFRA_FAILURE_RETRY_FLAG);
    let coordinator_enabled = publisher.feature_flag_enabled(CI_BG_COORDINATOR_JUDGEMENT_FLAG);
    if !infra_retry_flag && !coordinator_enabled && !repair_after_retry {
        return InfraTriageOutcome::fallback_empty();
    }
    if failures.is_empty() {
        return InfraTriageOutcome::fallback_empty();
    }
    let early_failure_lines = publisher.feature_flag_enabled(CI_CLASSIFIER_EARLY_FAILURE_LINES_FLAG);
    let remote_executor_connect_failure = publisher.feature_flag_enabled(CI_REMOTE_EXECUTOR_CONNECT_FAILURE_FLAG);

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
        let worker_already_retried = repair_after_retry
            && work_db
                .ci_check_was_retried(&candidate.work_item_id, head_sha, &failure.name)
                .unwrap_or(false);
        let infra_retry_enabled = infra_retry_flag && !worker_already_retried;
        if !infra_retry_enabled && !coordinator_enabled && !worker_already_retried {
            unclassifiable_or_prior_fallback += 1;
            record_tally(&mut tallies, &failure.name).unclassifiable += 1;
            continue;
        }
        if failure.provider != CiProvider::Buildkite {
            unclassifiable_or_prior_fallback += 1;
            record_tally(&mut tallies, &failure.name).unclassifiable += 1;
            continue;
        }

        // Short-circuit terminal (non-auto-retry) or expired classifications
        // before calling the provider. For fresh auto-retry rows, fall through
        // to `read_build_record` + `follow_retry_chain` so a failed retry child
        // is detected immediately instead of waiting RETRY_IN_FLIGHT_WAIT_SECS.
        // Also fall through for `indeterminate` rows so a build that ended
        // without a failing command is not permanently hidden behind a prior
        // per-job indeterminate classification.
        if let Some(job_id) = failure.provider_job_id.as_deref() {
            match work_db.find_ci_failure_classification_by_job(&candidate.work_item_id, head_sha, job_id) {
                Ok(Some(existing)) => {
                    let retry_settled = worker_already_retried
                        && work_db
                            .ci_check_has_post_retry_classification(&candidate.work_item_id, head_sha, &failure.name)
                            .unwrap_or(false);
                    if retry_settled
                        || (!worker_already_retried
                            && (!existing.is_auto_retry() || !is_fresh_epoch_secs(&existing.created_at))
                            && existing.verdict != "indeterminate")
                    {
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
        if let Some(build) = build.as_ref()
            && let Some(evidence) = incomplete_build::evidence(build)
        {
            // Build recovery is reserved and audited by the gatekeeper retry
            // verb. Preserve the CI-fix blocker until that result is known.
            let result = work_db.record_ci_failure_classification(incomplete_build_classification_input(
                &candidate.product_id,
                &candidate.work_item_id,
                &candidate.pr_url,
                head_sha,
                &failure.name,
                build,
                &evidence,
            ));
            if let Err(err) = result {
                tracing::warn!(?err, "could not record incomplete CI build classification");
            }
            unclassifiable_or_prior_fallback += 1;
            record_tally(&mut tallies, &failure.name).needs_fix += 1;
            continue;
        }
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
                if !tip.is_script() {
                    ResolvedJobs::Unclassifiable
                } else if is_in_flight_or_passed_state(&tip.outcome.state) {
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
                .script_jobs()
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
                    if job_record.as_ref().is_some_and(|job| !job.is_script()) {
                        continue;
                    }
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

                    // Behind `ci_classifier_early_failure_lines`, classify the
                    // trailing window plus the Bazel failure blocks printed
                    // before it, so per-target `(Exit 34)` lines far above the
                    // build summary still count.
                    let cleaned_log = if early_failure_lines {
                        provider_call(sweep_deadline, || reader.read_log_full(&job_id))
                            .await
                            .and_then(|r| r.ok())
                            .map(|raw| classifier_log(&clean_buildkite_log(&raw)))
                    } else {
                        provider_call(sweep_deadline, || reader.read_log_tail(&job_id, LOG_TAIL_LINES))
                            .await
                            .and_then(|r| r.ok())
                            .map(|raw| clean_buildkite_log(&raw))
                    };

                    let evidence = JobEvidence {
                        state: job_record
                            .as_ref()
                            .map(|j| j.outcome.state.clone())
                            .unwrap_or_else(|| "failed".to_owned()),
                        exit_status: job_record.as_ref().and_then(|j| j.outcome.exit_status),
                        signal_reason: job_record.as_ref().and_then(|j| j.outcome.signal_reason.clone()),
                        log_tail: cleaned_log.clone(),
                    };
                    let verdict = classify_job_with_options(
                        &evidence,
                        ClassifyOptions {
                            ci_env_remote_executor_connect_failure: remote_executor_connect_failure,
                        },
                    );
                    let verdict = if publisher.feature_flag_enabled(boss_feature_flags::CI_FLAKY_TEST_HISTORY_FLAG) {
                        provider_call(sweep_deadline, || {
                            boss_ci_log_reader::flaky::refine_test_failure(
                                verdict.clone(),
                                reader.as_ref(),
                                &job_id,
                                cleaned_log.as_deref().unwrap_or_default(),
                            )
                        })
                        .await
                        .unwrap_or(verdict)
                    } else {
                        verdict
                    };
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
                    if coordinator_enabled && !worker_already_retried && classified.prior_retry.is_none() && ambiguous {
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
            Verdict::Flaky { summary, .. } => ("flaky", None, Some(summary.clone())),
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
        "code" | "deterministic" | "flaky" => {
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
#[path = "ci_infra_triage_tests.rs"]
mod tests;
