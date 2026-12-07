//! Periodic PR-lifecycle detection.
//!
//! The on-Stop completion path in the completion service handles the
//! create-and-merge case during a run, but most merges happen *after*
//! the worker has exited and released its lease — so no Stop event
//! ever arrives to drive the `in_review → done` transition. Without
//! this module, every chore or project_task that lands its PR after
//! the worker finished would sit in the kanban "Review" column
//! forever waiting for a manual `boss chore update --status done`.
//!
//! The poller also handles the second-most-common in_review fate: the
//! PR develops a merge conflict against its base while waiting for
//! review. The merge-conflict design (`tools/boss/docs/designs/
//! merge-conflict-handling-in-review.md`, Q1) extends `gh pr view`'s
//! projection with `mergeable` / `mergeStateStatus` / `baseRefOid` and
//! flips conflicting parents to `blocked: merge_conflict` so a
//! resolution worker can take over. The same sweep clears that flag
//! when the PR is mergeable again.
//!
//! The poller iterates candidate lists per sweep:
//!   - [`WorkDb::list_chores_pending_merge_check`] — `in_review` rows
//!     to watch for a clean merge or a fresh conflict.
//!   - [`WorkDb::list_chores_blocked_on_merge_conflict`] — rows the
//!     engine previously flagged as conflicting, to watch for the
//!     resolution signal.
//!   - [`WorkDb::list_stranded_conflict_resolution_attempts`] — rows
//!     whose `conflict_resolutions` attempt is `pending` but has no live
//!     execution. The sweep re-emits a fresh execution request so a
//!     worker can be dispatched (covers engine-restart and worker-die
//!     gaps without a full PR probe).
//!   - [`WorkDb::list_chores_held_active_with_pr`] and
//!     [`WorkDb::list_orphaned_in_review_revision_chains`] — rows on none
//!     of the lists above whose PR nothing else observes: a row held
//!     `active` for a review, and revisions in review whose root is
//!     terminal or deleted. Watched for a merge or a close only.
//!
//! Errors are logged but never propagate — a temporary network blip
//! must not crash the engine.
//!
//! `gh pr view` accepts a full PR URL and resolves the repo from the
//! URL itself, so the poller works fine inside the engine's process
//! (no workspace context needed).

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use tokio::sync::Notify;

use boss_event_bus::Event;
pub use boss_github::{CiProvider, RequiredCheckFailure};
use boss_github::{fetch_failing_checks_for_commit, parse_provider_job_id, provider_for_url};
pub(crate) use boss_observation_contracts::{
    CompletionRequests, MergeQueueTimeline, PrPollStateWriter, ReviewBatchEnqueuer, StopOutcome,
    file_admission_deferred_attention,
};

use crate::blocking_signal::SignalKind;
use crate::metrics::Registry;
#[cfg(test)]
use crate::work::TaskStatus;
use crate::work::{
    CiRemediation, GhPrStateChecker, LatePrCandidate, PendingMergeCheck, PrPollStateInput, PrStateChecker, WorkDb,
    WorkItem,
};
use boss_engine_gh_invocation::gh_output;
use boss_engine_utils::iso8601::parse_iso8601_lenient;
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
// GitHub-call attribution. Every path in this module that reaches GitHub
// runs inside a `gh_scope`, because "the merge poller" is not a fine
// enough answer: the batched full sweep and the un-batched per-PR
// adaptive reconcile spend very differently, and the instrumentation has
// to tell them apart or it will confirm the wrong culprit.
use boss_gh_telemetry::{callers, scope as gh_scope};
use boss_github::gh_runner::pr_merge_queue_entry;
use boss_github::pr_url::{parse_pr_url_parts, repo_from_pr_url};
use boss_protocol::{self, CreateAttentionItemInput, TaskKind};

// Lower-crate vocabulary under the short module aliases the poller's sources use.
pub use boss_ci_log_reader as ci_log_reader;
pub(crate) use boss_engine_storage_values::merge_mechanism;
pub(crate) use boss_metrics as metrics;
pub(crate) use boss_metrics::{register_counter, register_gauge};
pub(crate) use boss_observation_contracts::conflict_stop_gate;
pub(crate) use boss_work_db as work;

// The stub macros live with the contract traits they implement; re-exported so
// `crate::stub_cube_client!` resolves in this crate's tests and fixtures.
#[cfg(any(test, feature = "test-support"))]
pub(crate) use boss_execution_contracts::stub_cube_client;

pub use host::{
    ActiveProducts, ConflictCleared, ConflictHandling, ConflictResponse, EveryProductActive, LoopPasses,
    PopulationRequest, PopulationRequests, QueueConflictHandoff, SweepHost, SweepPasses,
};

mod ci_infra_triage;
mod classify;
mod deferred_review_admission;
mod disarm_drain;
mod merge_queue;
mod pass;
mod pass_environment;
mod pass_trace;
mod poll_metrics;
mod post_merge_review;
mod probe;
mod probe_budget;
mod probe_tier;
mod schedule;
mod sweep;
mod walk_order;

pub mod blocking_signal;
pub mod ci_watch;
pub mod host;
pub mod merge_queue_renumber;
pub mod queue_ci_contract;
pub mod remediation_push;
pub mod trunk_merge;
pub mod trunk_queue_adopt;
pub mod trunk_queue_poller;

pub use boss_observation_contracts::MergeQueueDequeueEvent;
pub use classify::*;
pub(crate) use merge_queue::*;
pub use merge_queue::{QUEUED_NO_POSITION_SECTION_ORDER, github_merge_queue_url};
pub use pass::*;
pub use pass_trace::*;
pub use poll_metrics::*;
#[cfg(test)]
pub(crate) use post_merge_review::maybe_trigger_post_merge_review;
pub use probe::*;
pub use schedule::*;
pub use sweep::*;
pub use walk_order::PassState;
#[cfg(test)]
pub(crate) use walk_order::Rotation;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
// The shared fixtures are public under `test-support` so the engine's
// integration suite can drive the same harness; the test cases themselves are
// compiled only under `cfg(test)`.
#[cfg(any(test, feature = "test-support"))]
pub mod tests;

/// GitHub timeline transport shared with completion at composition time.
pub struct MergePollerQueueTimeline;

#[async_trait]
impl MergeQueueTimeline for MergePollerQueueTimeline {
    async fn fetch_dequeues(&self, pr_url: &str) -> Result<Vec<MergeQueueDequeueEvent>> {
        let mut events = fetch_merge_queue_dequeue_events_batch(&[pr_url.to_owned()]).await;
        events.remove(pr_url).context("queue timeline unavailable")
    }
}

/// Shared per-poller CI log reader factory override for isolated-engine tests.
pub type SharedCiLogReaderFactory = Arc<dyn Fn(CiProvider, &str) -> Box<dyn ci_log_reader::CiLogReader> + Send + Sync>;

/// Shared per-poller PR diff summary fetcher override for isolated-engine tests.
pub type PrDiffSummaryFetcher = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = boss_protocol::CiPrDiffSummary> + Send>>
        + Send
        + Sync,
>;

tokio::task_local! {
    static TASK_CI_LOG_READER_FACTORY: Option<SharedCiLogReaderFactory>;
    static TASK_PR_DIFF_FETCHER: Option<PrDiffSummaryFetcher>;
}

/// Scope optional per-loop CI log reader and PR diff summary overrides around
/// `merge_poller::spawn_loop` so parallel `TestEngine` instances stay isolated.
pub async fn with_poller_ci_overrides<F: std::future::Future>(
    ci_log_reader_factory: Option<SharedCiLogReaderFactory>,
    pr_diff_fetcher: Option<PrDiffSummaryFetcher>,
    fut: F,
) -> F::Output {
    TASK_CI_LOG_READER_FACTORY
        .scope(ci_log_reader_factory, TASK_PR_DIFF_FETCHER.scope(pr_diff_fetcher, fut))
        .await
}

pub(crate) fn try_task_ci_log_reader_factory() -> Option<SharedCiLogReaderFactory> {
    TASK_CI_LOG_READER_FACTORY.try_with(Clone::clone).ok().flatten()
}

pub(crate) async fn fetch_pr_diff_summary(pr_url: &str, sweep_deadline: Instant) -> boss_protocol::CiPrDiffSummary {
    let Some(remaining) = sweep_deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
    else {
        return boss_protocol::CiPrDiffSummary::builder()
            .additions(0)
            .changed_files_count(0)
            .deletions(0)
            .status("unavailable")
            .reason("sweep gather budget exhausted")
            .build();
    };
    let timeout = remaining.min(Duration::from_secs(20));
    if let Some(fetcher) = TASK_PR_DIFF_FETCHER.try_with(Clone::clone).ok().flatten() {
        return match tokio::time::timeout(timeout, fetcher(pr_url.to_owned())).await {
            Ok(summary) => summary,
            Err(_) => boss_protocol::CiPrDiffSummary::builder()
                .additions(0)
                .changed_files_count(0)
                .deletions(0)
                .status("unavailable")
                .reason("pr diff lookup timed out")
                .build(),
        };
    }
    #[cfg(test)]
    {
        let _ = (pr_url, timeout);
        boss_protocol::CiPrDiffSummary::builder()
            .additions(0)
            .changed_files_count(0)
            .deletions(0)
            .status("unavailable")
            .reason("disabled in unit tests")
            .build()
    }
    #[cfg(not(test))]
    {
        match tokio::time::timeout(
            timeout,
            boss_github::pr_files::fetch_pr_view_json(pr_url, "title,additions,deletions,changedFiles,files"),
        )
        .await
        {
            Ok(Ok(json)) => {
                let mut files = boss_github::pr_files::parse_changed_file_paths(&json);
                let total_files = json
                    .get("changedFiles")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(files.len() as u64);
                files.truncate(50);
                boss_protocol::CiPrDiffSummary::builder()
                    .additions(json.get("additions").and_then(serde_json::Value::as_u64).unwrap_or(0))
                    .changed_files_count(total_files)
                    .deletions(json.get("deletions").and_then(serde_json::Value::as_u64).unwrap_or(0))
                    .files(files)
                    .status("ok")
                    .maybe_title(json.get("title").and_then(serde_json::Value::as_str).map(str::to_owned))
                    .build()
            }
            Ok(Err(err)) => boss_protocol::CiPrDiffSummary::builder()
                .additions(0)
                .changed_files_count(0)
                .deletions(0)
                .status("unavailable")
                .reason(format!("{err:#}"))
                .build(),
            Err(_) => boss_protocol::CiPrDiffSummary::builder()
                .additions(0)
                .changed_files_count(0)
                .deletions(0)
                .status("unavailable")
                .reason("gh pr view timed out")
                .build(),
        }
    }
}

pub(crate) enum ExhaustedBudgetStep {
    Deferred,
    ConsumeExtraAttempt(Box<work::CiCoordinatorExtraAttempt>),
    Exhaust,
}

pub(crate) async fn evaluate_exhausted_budget_with_coordinator(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    used: i64,
    budget: i64,
) -> ExhaustedBudgetStep {
    if let Ok(Some(grant)) =
        work_db.unconsumed_coordinator_extra_attempt(&candidate.work_item_id, &candidate.pr_url, head_sha)
    {
        return ExhaustedBudgetStep::ConsumeExtraAttempt(Box::new(grant));
    }
    if work_db
        .has_granted_coordinator_extra_attempt(&candidate.work_item_id, &candidate.pr_url)
        .unwrap_or(false)
    {
        return ExhaustedBudgetStep::Exhaust;
    }
    match work_db.find_ci_exhausted_budget_judgement(&candidate.work_item_id, &candidate.pr_url, head_sha) {
        Ok(Some(work::CiJudgementLookup::Pending { event_id })) => {
            ci_watch::log_ci_failure_deferred(
                candidate,
                "awaiting_coordinator_exhausted_budget_judgement",
                Some(&event_id),
            );
            return ExhaustedBudgetStep::Deferred;
        }
        Ok(Some(work::CiJudgementLookup::Resolved { .. } | work::CiJudgementLookup::Fallback { .. })) => {
            return ExhaustedBudgetStep::Exhaust;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "ci_watch: exhausted-budget coordinator lookup failed; falling back to exhaustion"
            );
            return ExhaustedBudgetStep::Exhaust;
        }
    }
    let req = ci_infra_triage::build_exhausted_budget_request(
        work_db,
        candidate,
        head_sha,
        failures,
        used,
        budget,
        ci_watch::resolve_ci_log_reader_factory(),
    )
    .await;
    let Ok(payload_json) = serde_json::to_string(&req) else {
        return ExhaustedBudgetStep::Exhaust;
    };
    match work_db.enqueue_ci_judgement_event(
        &candidate.work_item_id,
        boss_protocol::GatekeeperTriggerKind::CiExhaustedBudget,
        head_sha,
        &candidate.pr_url,
        &payload_json,
    ) {
        Ok(work::GatekeeperIngressOutcome::Queued { .. } | work::GatekeeperIngressOutcome::AlreadyActive) => {
            ci_watch::log_ci_failure_deferred(candidate, "awaiting_coordinator_exhausted_budget_judgement", None);
            ExhaustedBudgetStep::Deferred
        }
        _ => ExhaustedBudgetStep::Exhaust,
    }
}

pub(crate) async fn mark_parent_ci_failure_exhausted(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    failures: &[RequiredCheckFailure],
    (used, budget): (i64, i64),
    post_rebase_reason: Option<&str>,
) -> bool {
    match work_db.mark_chore_blocked_ci_failure_exhausted(&candidate.work_item_id, &candidate.pr_url) {
        Ok(Some(_)) => {
            if let Some(reason) = post_rebase_reason
                && let Err(err) =
                    work_db.set_ci_failure_blocked_detail(&candidate.work_item_id, &candidate.pr_url, reason)
            {
                tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "ci_watch: failed to stamp post-rebase blocked_detail");
            }
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "blocked_ci_failure_exhausted",
                )
                .await;
            publisher
                .publish_frontend_event_on_product(
                    &candidate.product_id,
                    boss_protocol::FrontendEvent::CiRemediationExhausted {
                        product_id: candidate.product_id.clone(),
                        work_item_id: candidate.work_item_id.clone(),
                        pr_url: candidate.pr_url.clone(),
                        attempts_used: used,
                        budget,
                    },
                )
                .await;
            let check_names: Vec<&str> = failures.iter().map(|f| f.name.as_str()).collect();
            ci_watch::emit_exhausted_attention(work_db, publisher, candidate, used, budget, &check_names).await;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                used,
                budget,
                "ci_watch: budget exhausted; parent flipped to blocked: ci_failure_exhausted",
            );
            true
        }
        Ok(None) => {
            ci_watch::log_ci_failure_deferred(candidate, "ci_failure_exhausted_guard_missed", None);
            false
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "ci_watch: failed to flip row to blocked: ci_failure_exhausted",
            );
            ci_watch::log_ci_failure_deferred(candidate, "ci_failure_exhausted_flip_failed", None);
            false
        }
    }
}

#[cfg(test)]
mod coordinator_exhausted_grant_tests {
    use super::*;
    use crate::test_support::{RecordingPublisher, create_test_chore_manual, create_test_product};
    use crate::work::{CiRemediationInsertInput, PrOpenState, StaticPrStateChecker};

    #[tokio::test]
    async fn coordinator_extra_attempt_cap_preserves_popover_grant_ci_fix_attempt() {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product = create_test_product(&db).id;
        let chore = create_test_chore_manual(&db, product.clone(), "Popover Try again after coordinator extra").id;
        let pr_url = "https://github.com/spinyfin/mono/pull/4401";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'head-4', status = 'in_review' WHERE id = ?1",
                rusqlite::params![chore, pr_url],
            )
            .unwrap();

        let failed_checks = r#"[{"name":"buildkite/mono/bazel-build-test","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/44#job","provider":"buildkite"}]"#;
        for idx in 1..=3 {
            let attempt = db
                .insert_ci_remediation(CiRemediationInsertInput {
                    product_id: product.clone(),
                    work_item_id: chore.clone(),
                    pr_url: pr_url.into(),
                    pr_number: 4401,
                    head_branch: "feature".into(),
                    head_sha_at_trigger: format!("head-{idx}"),
                    attempt_kind: "fix".into(),
                    consumes_budget: 1,
                    failed_checks: failed_checks.into(),
                    failure_kind: "pr_branch_ci".into(),
                    before_commit_sha: None,
                })
                .unwrap()
                .expect("insert automatic attempt");
            db.mark_ci_remediation_failed(&attempt.id, "automatic attempt failed")
                .unwrap();
            db.increment_ci_attempts_used(&chore).unwrap();
        }

        // Record the single coordinator-granted extra attempt and consume it as a 4th failed attempt.
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO ci_coordinator_extra_attempts (
                    id, product_id, work_item_id, pr_url, head_sha, gatekeeper_event_id,
                    granted, focus, reason, consumed_attempt_id, created_at
                 ) VALUES ('ccea_1', ?1, ?2, ?3, 'head-3', 'gk_1', 1, 'fix Linux argv cap', 'worth one try', NULL, '1')",
                rusqlite::params![product, chore, pr_url],
            )
            .unwrap();
        let extra = db
            .consume_coordinator_extra_attempt_and_insert_remediation(
                "ccea_1",
                CiRemediationInsertInput {
                    product_id: product.clone(),
                    work_item_id: chore.clone(),
                    pr_url: pr_url.into(),
                    pr_number: 4401,
                    head_branch: "feature".into(),
                    head_sha_at_trigger: "head-3".into(),
                    attempt_kind: "fix".into(),
                    consumes_budget: 1,
                    failed_checks: failed_checks.into(),
                    failure_kind: "pr_branch_ci".into(),
                    before_commit_sha: None,
                },
                None,
            )
            .unwrap()
            .expect("consume coordinator extra attempt");
        db.mark_ci_remediation_failed(&extra.id, "coordinator extra attempt failed")
            .unwrap();
        db.increment_ci_attempts_used(&chore).unwrap();
        db.set_ci_remediation_log_excerpt(&extra.id, "error: Linux argv limit exceeded")
            .unwrap();

        let candidate = PendingMergeCheck {
            work_item_id: chore.clone(),
            product_id: product.clone(),
            pr_url: pr_url.into(),
        };
        let failures = vec![
            RequiredCheckFailure::builder()
                .name("buildkite/mono/bazel-build-test")
                .conclusion("FAILURE")
                .target_url("https://buildkite.com/spinyfin/mono/builds/45#job")
                .provider(CiProvider::Buildkite)
                .build(),
        ];

        // One-extra-attempt-per-PR cap: a fresh failing head after the coordinator extra attempt
        // must exhaust immediately without queuing another coordinator event.
        assert!(matches!(
            evaluate_exhausted_budget_with_coordinator(&db, &candidate, "head-4", &failures, 4, 3).await,
            ExhaustedBudgetStep::Exhaust
        ));
        assert!(db.list_gatekeeper_events_for_item(&chore).unwrap().is_empty());

        let publisher = RecordingPublisher::default();
        assert!(
            mark_parent_ci_failure_exhausted(&db, &publisher, &candidate, &failures, (4, 3), None).await,
            "parent must transition to blocked: ci_failure_exhausted"
        );

        // Manual CI popover "Try again" (`grant_ci_fix_attempt`) still works after coordinator exhaustion.
        ci_watch::failing_checks_hooks::set_commit_failures(Some(failures));
        let granted = ci_watch::grant_ci_fix_attempt(&db, &publisher, &StaticPrStateChecker(PrOpenState::Open), &chore)
            .await
            .expect("popover Try again grant succeeds");
        ci_watch::failing_checks_hooks::reset();

        assert_eq!(db.count_granted_ci_attempts(&chore).unwrap(), 1);
        assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 5);
        assert!(!granted.revision_task_id.is_empty());
    }
}
