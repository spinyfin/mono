//! Pre-dispatch CI infrastructure failure classification, bounded Buildkite job
//! retry, same-host retry flagging, and CI-fix attempt refund.
//!
//! Runs inside `ci_watch::on_ci_failure_detected` before the budget-exhaustion
//! check and before spawning a CI-fix revision, gated behind the runtime
//! feature flag `ci_infra_failure_retry` (listed by `bossctl flags`). When the
//! flag is off, this module returns immediately with no side effects and
//! behaviour is identical to the pre-existing path.

use std::time::Duration;

use boss_execution_contracts::ExecutionPublisher;

use crate::RequiredCheckFailure;
use crate::ci_log_reader::transient::{JobEvidence, LOG_TAIL_LINES, Verdict, classify_job, clean_buildkite_log};
use crate::ci_log_reader::{
    BuildkiteBuild, BuildkiteJob, CiLogReader, CiLogReaderFactory, CiProvider, parse_buildkite_build_id,
    parse_buildkite_job_id,
};
use crate::work::{CiFailureClassificationInsertInput, PendingMergeCheck, WorkDb};

/// Engine feature flag name checked on every evaluation (`bossctl flags`).
pub(crate) const CI_INFRA_FAILURE_RETRY_FLAG: &str = "ci_infra_failure_retry";

/// Bound on individual Buildkite CLI calls (`bk api`, `bk job log`, `bk job retry`)
/// so a slow provider never stalls a merge-poller sweep.
const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum age of an un-superseded auto-retry record before we stop waiting on
/// GitHub to flip the check state and fall back to normal CI-fix handling.
const RETRY_IN_FLIGHT_WAIT_SECS: i64 = 30 * 60;

/// Maximum characters stored in `ci_failure_classifications.log_excerpt`.
const MAX_EXCERPT_CHARS: usize = 1_000;

/// Outcome of pre-dispatch infrastructure triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InfraTriageOutcome {
    /// Every failing check on this head was classified as an infrastructure
    /// failure and retried via Buildkite (or already has a fresh automatic
    /// retry in flight). Caller must NOT spend a CI-fix attempt or spawn a
    /// worker.
    HandledByInfraRetry,
    /// At least one failing check is non-infra, exhausted its 1-retry bound,
    /// could not be retried, or the feature flag is off. Caller falls back to
    /// the normal budget check and CI-fix path.
    FallbackToFix,
}

fn is_terminal_failure_state(state: &str) -> bool {
    matches!(state, "failed" | "timed_out" | "expired" | "canceled" | "cancelled")
}

fn is_in_flight_or_passed_state(state: &str) -> bool {
    matches!(
        state,
        "scheduled" | "assigned" | "accepted" | "running" | "waiting" | "passed" | "soft_failed"
    )
}

/// Follow Buildkite's `retry_source.job_id` chain forward from `start_job_id`
/// to the newest job in the chain.
fn follow_retry_chain<'a>(build: &'a BuildkiteBuild, start_job_id: &str) -> Option<&'a BuildkiteJob> {
    let mut current = build.job(start_job_id)?;
    let mut hops = 0usize;
    while current.retry.superseded && hops < 16 {
        let Some(next) = build
            .jobs
            .iter()
            .find(|j| j.retry.source_job_id.as_deref() == Some(current.id.as_str()))
        else {
            break;
        };
        current = next;
        hops += 1;
    }
    Some(current)
}

fn parse_retry_job_id(stdout: &str) -> Option<String> {
    if let Some(id) = parse_buildkite_job_id(stdout.trim()) {
        return Some(id);
    }
    for token in stdout.split_whitespace() {
        if let Some(id) = parse_buildkite_job_id(token) {
            return Some(id);
        }
    }
    None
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
    reader: Box<dyn CiLogReader>,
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
    if !publisher.feature_flag_enabled(CI_INFRA_FAILURE_RETRY_FLAG) {
        return InfraTriageOutcome::FallbackToFix;
    }
    if failures.is_empty() {
        return InfraTriageOutcome::FallbackToFix;
    }

    let mut infra_retryable: Vec<ClassifiedJob> = Vec::new();
    let mut non_retryable: Vec<ClassifiedJob> = Vec::new();
    let mut in_flight_retry_count = 0usize;
    let mut unclassifiable_or_prior_fallback = 0usize;

    for failure in failures {
        if failure.provider != CiProvider::Buildkite {
            unclassifiable_or_prior_fallback += 1;
            continue;
        }
        let reader = make_reader(failure.provider, &failure.target_url);
        let build = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_build_record())
            .await
            .ok()
            .and_then(|res| res.ok())
            .flatten();
        let build_id = build
            .as_ref()
            .map(|b| b.number.to_string())
            .or_else(|| parse_buildkite_build_id(&failure.target_url));

        // Resolve the active job record & id for this failing check.
        let (job_id, job_record) = if let Some(raw_id) = failure.provider_job_id.as_deref() {
            if let Some(ref b) = build
                && let Some(tip) = follow_retry_chain(b, raw_id)
            {
                if is_in_flight_or_passed_state(&tip.outcome.state) {
                    // Retry child is running or already passed; do not spend a fix attempt.
                    in_flight_retry_count += 1;
                    continue;
                }
                (tip.id.clone(), Some(tip.clone()))
            } else {
                (raw_id.to_owned(), None)
            }
        } else if let Some(ref b) = build {
            let matching = b.jobs.iter().filter(|j| {
                !j.retry.superseded
                    && failure
                        .job_key
                        .as_deref()
                        .is_none_or(|key| j.step_key.as_deref() == Some(key))
            });
            let failed_job = matching.clone().find(|j| is_terminal_failure_state(&j.outcome.state));
            if let Some(job) = failed_job {
                (job.id.clone(), Some(job.clone()))
            } else if matching.clone().any(|j| is_in_flight_or_passed_state(&j.outcome.state)) {
                in_flight_retry_count += 1;
                continue;
            } else {
                unclassifiable_or_prior_fallback += 1;
                continue;
            }
        } else {
            unclassifiable_or_prior_fallback += 1;
            continue;
        };

        // Dedup: if we already classified this exact `(work_item_id, head_sha, job_id)`
        // on a previous poll pass, respect that recorded decision without re-retrying.
        if let Ok(Some(existing)) =
            work_db.find_ci_failure_classification_by_job(&candidate.work_item_id, head_sha, &job_id)
        {
            if existing.is_auto_retry() && is_fresh_epoch_secs(&existing.created_at) {
                in_flight_retry_count += 1;
            } else {
                unclassifiable_or_prior_fallback += 1;
            }
            continue;
        }

        let host = match job_record.as_ref().and_then(|j| j.agent_name.clone()) {
            Some(h) if !h.is_empty() => Some(h),
            _ => tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_host(&job_id))
                .await
                .ok()
                .and_then(|r| r.ok())
                .and_then(|(h, _)| h)
                .filter(|h| !h.is_empty()),
        };
        let source_job_id = job_record.as_ref().and_then(|j| j.retry.source_job_id.clone());

        let raw_log = tokio::time::timeout(PROVIDER_CALL_TIMEOUT, reader.read_log_tail(&job_id, LOG_TAIL_LINES))
            .await
            .ok()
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

        let prior_retry = work_db
            .find_prior_infra_retry(
                &candidate.work_item_id,
                head_sha,
                &job_id,
                source_job_id.as_deref(),
                build_id.as_deref(),
                &failure.name,
            )
            .ok()
            .flatten();

        let classified = ClassifiedJob {
            check_name: failure.name.clone(),
            build_id,
            job_id,
            host,
            source_job_id,
            verdict,
            log_excerpt,
            prior_retry,
            reader,
        };

        if classified.prior_retry.is_none() && matches!(classified.verdict, Verdict::Transient { .. }) {
            infra_retryable.push(classified);
        } else {
            non_retryable.push(classified);
        }
    }

    let pure_infra_build = (!infra_retryable.is_empty() || in_flight_retry_count > 0)
        && non_retryable.is_empty()
        && unclassifiable_or_prior_fallback == 0;

    let mut recorded_any = false;
    let mut any_retry_failed = false;
    let mut refunded_for_head: Option<String> = None;

    for job in infra_retryable {
        let (matched_signature, signal_label) = match &job.verdict {
            Verdict::Transient { signal, summary, .. } => (Some(signal.as_str().to_owned()), Some(summary.clone())),
            _ => (None, Some(job.verdict.summary().to_owned())),
        };
        match tokio::time::timeout(PROVIDER_CALL_TIMEOUT, job.reader.retry_job(&job.job_id)).await {
            Ok(Ok(retry_stdout)) => {
                let retry_job_id = parse_retry_job_id(&retry_stdout);
                let refunded_attempt_id = if pure_infra_build && refunded_for_head.is_none() {
                    match work_db.refund_ci_attempt_for_infra_failure(&candidate.work_item_id, head_sha) {
                        Ok(Some(attempt_id)) => {
                            refunded_for_head = Some(attempt_id.clone());
                            Some(attempt_id)
                        }
                        Ok(None) => None,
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
                let decision = if refunded_attempt_id.is_some() {
                    "retried_and_refunded"
                } else {
                    "retried"
                };
                let input = CiFailureClassificationInsertInput::builder()
                    .product_id(candidate.product_id.clone())
                    .work_item_id(candidate.work_item_id.clone())
                    .pr_url(candidate.pr_url.clone())
                    .head_sha(head_sha)
                    .check_name(job.check_name.clone())
                    .maybe_build_id(job.build_id.clone())
                    .job_id(job.job_id.clone())
                    .maybe_host(job.host.clone())
                    .verdict("infra")
                    .decision(decision)
                    .maybe_matched_signature(matched_signature)
                    .maybe_signal_label(signal_label)
                    .maybe_log_excerpt(job.log_excerpt)
                    .maybe_retry_job_id(retry_job_id)
                    .maybe_retry_source_job_id(job.source_job_id)
                    .maybe_refunded_attempt_id(refunded_attempt_id.clone())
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
                            decision = %row.decision,
                            signature = row.matched_signature.as_deref().unwrap_or(""),
                            refunded_attempt_id = refunded_attempt_id.as_deref().unwrap_or(""),
                            "ci_infra_triage: retried Buildkite job after infrastructure failure",
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            job_id = %job.job_id,
                            ?err,
                            "ci_infra_triage: failed to persist retry classification",
                        );
                    }
                }
            }
            Ok(Err(err)) => {
                any_retry_failed = true;
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    job_id = %job.job_id,
                    ?err,
                    "ci_infra_triage: Buildkite job retry failed; falling back to CI-fix path",
                );
                let input = CiFailureClassificationInsertInput::builder()
                    .product_id(candidate.product_id.clone())
                    .work_item_id(candidate.work_item_id.clone())
                    .pr_url(candidate.pr_url.clone())
                    .head_sha(head_sha)
                    .check_name(job.check_name)
                    .maybe_build_id(job.build_id)
                    .job_id(job.job_id)
                    .maybe_host(job.host)
                    .verdict("infra")
                    .decision("fallback_retry_failed")
                    .maybe_matched_signature(matched_signature)
                    .maybe_signal_label(signal_label)
                    .maybe_log_excerpt(job.log_excerpt)
                    .maybe_retry_source_job_id(job.source_job_id)
                    .build();
                if work_db.record_ci_failure_classification(input).is_ok() {
                    recorded_any = true;
                }
            }
            Err(_) => {
                any_retry_failed = true;
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    job_id = %job.job_id,
                    "ci_infra_triage: Buildkite job retry timed out; falling back to CI-fix path",
                );
                let input = CiFailureClassificationInsertInput::builder()
                    .product_id(candidate.product_id.clone())
                    .work_item_id(candidate.work_item_id.clone())
                    .pr_url(candidate.pr_url.clone())
                    .head_sha(head_sha)
                    .check_name(job.check_name)
                    .maybe_build_id(job.build_id)
                    .job_id(job.job_id)
                    .maybe_host(job.host)
                    .verdict("infra")
                    .decision("fallback_retry_failed")
                    .maybe_matched_signature(matched_signature)
                    .maybe_signal_label(signal_label)
                    .maybe_log_excerpt(job.log_excerpt)
                    .maybe_retry_source_job_id(job.source_job_id)
                    .build();
                if work_db.record_ci_failure_classification(input).is_ok() {
                    recorded_any = true;
                }
            }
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
            let same_host = match (prior.host.as_deref(), job.host.as_deref()) {
                (Some(p), Some(c)) => !p.is_empty() && p == c,
                _ => false,
            };
            (
                "fallback_retry_limit",
                job.source_job_id.or(Some(prior.job_id)),
                prior.host,
                same_host,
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

    if pure_infra_build && !any_retry_failed {
        InfraTriageOutcome::HandledByInfraRetry
    } else {
        InfraTriageOutcome::FallbackToFix
    }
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
            let guard = self.state.lock().unwrap();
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
            Ok(self.state.lock().unwrap().build.clone())
        }
        async fn retry_job(&self, job_id: &str) -> anyhow::Result<String> {
            let mut guard = self.state.lock().unwrap();
            guard.retried_jobs.push(job_id.to_owned());
            match &guard.retry_response {
                Some(Ok(resp)) => Ok(resp.clone()),
                Some(Err(err)) => Err(anyhow::anyhow!("{err}")),
                None => Ok(format!(
                    "Retried job {job_id} -> https://buildkite.com/spinyfin/mono/builds/32156#retry-of-{job_id}"
                )),
            }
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
        let failures = vec![failure];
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
}
