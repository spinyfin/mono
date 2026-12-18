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
pub use ci_infra_triage::incomplete_build_classification_input;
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
mod probe_ci;
mod probe_tier;
mod query_rejection;
mod queue_capability;
mod schedule;
mod shared_ci;
mod sweep;
mod walk_order;

pub mod blocking_signal;
pub mod ci_main_red;
pub mod ci_stall;
pub mod ci_watch;
pub mod host;
pub mod merge_queue_renumber;
pub mod mutation_guard;
pub mod queue_ci_contract;
pub mod remediation_push;
pub mod trunk_merge;
pub mod trunk_queue_adopt;
pub mod trunk_queue_poller;

pub use boss_observation_contracts::MergeQueueDequeueEvent;
pub use ci_stall::{
    CI_STALL_ENGINE_ALONE_AFTER, CI_STALL_ESCALATION_ALLOWED_AFTER, CI_STALL_MIN_WAITING_PRS, CI_STALL_THRESHOLD,
    CiStallConfig, CiStallDetector, CiStallSignal, CiStallState, CiStallStep, CiStallTransition, ci_stall_signal,
};
pub use classify::*;
pub(crate) use merge_queue::*;
pub use merge_queue::{QUEUED_NO_POSITION_SECTION_ORDER, verified_github_merge_queue_url};
pub use mutation_guard::{
    clear_merge_disarm_backoff, merge_disarm_cooling_down, merge_disarm_global_cooling_down,
    merge_mutation_rate_limit_guard_enabled, note_merge_disarm_failure, note_merge_disarm_unanswered,
    set_merge_mutation_rate_limit_guard_enabled,
};
#[cfg(any(test, feature = "test-support"))]
pub use mutation_guard::{
    expire_merge_disarm_backoff, expire_merge_disarm_cooldown, with_isolated_merge_disarm_cooldown,
};
pub use pass::*;
pub use pass_trace::*;
pub use poll_metrics::*;
#[cfg(test)]
pub(crate) use post_merge_review::maybe_trigger_post_merge_review;
pub use probe::*;
pub use schedule::*;
pub use shared_ci::CiObservationProbe;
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
            boss_github::pr_files::fetch_pr_view_json(
                pr_url,
                "title,headRefName,additions,deletions,changedFiles,files",
            ),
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
                    .maybe_head_ref_name(
                        json.get("headRefName")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                    )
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
    let step = decide_exhausted_budget(work_db, candidate, head_sha, failures, used, budget).await;
    // The Trunk poller records an eviction before handing it over and never
    // revisits a recorded one, so a deferred decision must un-record it.
    if matches!(step, ExhaustedBudgetStep::Deferred) && head_sha.starts_with("trunk:") {
        let forgotten =
            work_db
                .get_active_trunk_merge_intent(&candidate.work_item_id)
                .and_then(|intent| match intent {
                    Some(intent) => work_db.forget_trunk_merge_intent_eviction(&intent.id),
                    None => Ok(false),
                });
        if let Err(err) = forgotten {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "ci_watch: failed to keep a deferred trunk eviction eligible for the next sweep"
            );
        }
    }
    step
}

/// The revision brief for a coordinator-granted attempt, carrying its focus.
pub(crate) fn coordinator_focus_description(
    grant: &work::CiCoordinatorExtraAttempt,
    failures: &[RequiredCheckFailure],
    failure_kind: Option<&str>,
) -> Option<String> {
    let focus = grant.focus.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
    Some(format!(
        "{}\n\nCoordinator diagnosis focus: {focus}",
        ci_watch::ci_revision_description(failures, failure_kind)
    ))
}

/// Create the focused revision for every granted extra attempt whose dispatch
/// was interrupted after its remediation row was reserved. Queue-side episodes
/// are not re-detected once that row exists, so this cannot rely on detection.
pub(crate) async fn resume_reserved_coordinator_attempts(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
) -> usize {
    if !publisher.feature_flag_enabled(boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG) {
        return 0;
    }
    let grants = match work_db.list_reserved_coordinator_extra_attempts() {
        Ok(grants) => grants,
        Err(err) => {
            tracing::warn!(?err, "ci_watch: failed to list reserved coordinator attempts");
            return 0;
        }
    };
    let mut resumed = 0;
    for grant in grants {
        let Some(Ok(Some(attempt))) = grant
            .consumed_attempt_id
            .as_deref()
            .map(|id| work_db.get_ci_remediation(id))
        else {
            continue;
        };
        let candidate = PendingMergeCheck {
            work_item_id: grant.work_item_id.clone(),
            product_id: grant.product_id.clone(),
            pr_url: grant.pr_url.clone(),
        };
        let failures = ci_watch::decode_failed_checks(&attempt.failed_checks);
        if let Err(err) = work_db.mark_chore_blocked_ci_failure(&grant.work_item_id, &grant.pr_url, Some(&attempt.id)) {
            tracing::warn!(attempt_id = %attempt.id, ?err, "ci_watch: failed to block parent while resuming");
            continue;
        }
        let description = coordinator_focus_description(&grant, &failures, attempt.failure_kind.as_deref());
        let spawned = ci_watch::maybe_spawn_ci_revision(
            work_db,
            publisher,
            pr_checker,
            &candidate,
            &failures,
            &attempt,
            description,
        )
        .await;
        let reason = match spawned {
            Ok(_) => {
                resumed += 1;
                blocking_signal::unblock_for_revision(work_db, SignalKind::CiFailure, &candidate, &attempt.id);
                "ci_revision_in_flight"
            }
            Err(_) => "blocked_ci_failure",
        };
        publisher
            .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, reason)
            .await;
    }
    resumed
}

async fn decide_exhausted_budget(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    head_sha: &str,
    failures: &[RequiredCheckFailure],
    used: i64,
    budget: i64,
) -> ExhaustedBudgetStep {
    if let Ok(Some(grant)) = work_db.unconsumed_coordinator_extra_attempt(&candidate.work_item_id, &candidate.pr_url) {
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
        for clears_enabled in [false, true] {
            let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
            db.set_attention_signal_clears(clears_enabled).unwrap();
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
            let granted =
                ci_watch::grant_ci_fix_attempt(&db, &publisher, &StaticPrStateChecker(PrOpenState::Open), &chore)
                    .await
                    .expect("popover Try again grant succeeds");
            ci_watch::failing_checks_hooks::reset();

            assert_eq!(db.count_granted_ci_attempts(&chore).unwrap(), 1);
            assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 5);
            assert!(!granted.revision_task_id.is_empty());
            let signals = db.list_attention_items_for_work_item(&chore).unwrap();
            let signal = signals
                .iter()
                .find(|item| item.kind == ci_watch::CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND)
                .unwrap();
            assert_eq!(signal.status, if clears_enabled { "resolved" } else { "open" });
            assert_eq!(signal.body_markdown.contains("CI retried by owner."), clears_enabled);
        }
    }
}

#[cfg(test)]
mod coordinator_judgement_routing_tests {
    use std::sync::atomic::AtomicUsize;

    use boss_protocol::{FrontendEvent, GatekeeperResolution, GatekeeperTriggerKind};

    use super::*;
    use crate::ci_log_reader::{BuildkiteBuild, BuildkiteJob, CiLogReader, JobOutcome, JobRetry, RecentJobRun};
    use crate::test_support::{create_test_chore_manual, create_test_product};
    use crate::work::gatekeeper_guard::GatekeeperBinding;
    use crate::work::{PrOpenState, StaticPrStateChecker, TrunkMergeIntentInsertInput};

    const PR: &str = "https://github.com/spinyfin/mono/pull/4402";

    struct CoordinatorOn;

    #[async_trait]
    impl ExecutionPublisher for CoordinatorOn {
        async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
        async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
        async fn publish_frontend_event_on_product(&self, _: &str, _: FrontendEvent) {}
        fn feature_flag_enabled(&self, flag: &str) -> bool {
            flag == boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG
        }
    }

    static HISTORY_READS: AtomicUsize = AtomicUsize::new(0);

    struct StubReader;

    fn stub_factory(_: CiProvider, _: &str) -> Box<dyn CiLogReader> {
        Box::new(StubReader)
    }

    fn job(id: &str, exit_status: i64) -> BuildkiteJob {
        BuildkiteJob::builder()
            .id(id)
            .name(id)
            .step_key(id)
            .outcome(JobOutcome {
                state: "failed".into(),
                exit_status: Some(exit_status),
                signal_reason: None,
            })
            .retry(JobRetry {
                superseded: false,
                source_job_id: None,
            })
            .build()
    }

    fn run(branch: &str, job_id: &str) -> RecentJobRun {
        RecentJobRun::builder()
            .job_id(job_id)
            .build_number("1")
            .branch(branch)
            .state("failed")
            .build()
    }

    #[async_trait]
    impl CiLogReader for StubReader {
        async fn read_log_tail(&self, job_id: &str, _: usize) -> Result<String> {
            Ok(match job_id {
                "compile" => "error[E0308]: mismatched types\nerror: could not compile `engine`",
                _ => "FATAL: bazel crashed due to an internal error",
            }
            .to_owned())
        }
        async fn read_log_full(&self, job_id: &str) -> Result<String> {
            self.read_log_tail(job_id, 0).await
        }
        async fn read_build_record(&self) -> Result<Option<BuildkiteBuild>> {
            Ok(Some(BuildkiteBuild {
                commit: String::new(),
                number: 9,
                branch: "gh-readonly-queue/main/pr-4402".into(),
                state: "failed".into(),
                web_url: "https://buildkite.com/spinyfin/mono/builds/9".into(),
                jobs: vec![job("compile", 1), job("crash", 137), job("crash-2", 137)],
            }))
        }
        async fn read_recent_job_history(&self, _: Option<&str>, _: Option<&str>) -> Result<Vec<RecentJobRun>> {
            HISTORY_READS.fetch_add(1, Ordering::SeqCst);
            let mut runs = vec![run("main", "j-main"), run("gh-readonly-queue/main/pr-4402", "j-queue")];
            runs.extend((0..9).map(|i| run("boss/this-pr", &format!("j-own-{i}"))));
            runs.push(run("boss/other-pr", "j-other"));
            Ok(runs)
        }
        async fn retry_job(&self, id: &str) -> Result<String> {
            Ok(format!("https://buildkite.com/spinyfin/mono/builds/9#retry-{id}"))
        }
        async fn retrigger(&self, id: &str) -> Result<String> {
            Ok(id.to_owned())
        }
        fn worker_cli_invocation_hint(&self, job_id: &str) -> String {
            format!("bk job log {job_id}")
        }
    }

    fn failure(job_id: &str) -> RequiredCheckFailure {
        RequiredCheckFailure::builder()
            .name(job_id)
            .conclusion("FAILURE")
            .target_url(format!("https://buildkite.com/spinyfin/mono/builds/9#{job_id}"))
            .provider(CiProvider::Buildkite)
            .provider_job_id(job_id)
            .build()
    }

    /// An `in_review` chore on [`PR`] with `used` of its CI-fix budget spent.
    fn seed(used: usize) -> (WorkDb, PendingMergeCheck) {
        let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
        let product_id = create_test_product(&db).id;
        let work_item_id = create_test_chore_manual(&db, product_id.clone(), "Coordinator routing").id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2, pr_head_sha = 'head-1', status = 'in_review' WHERE id = ?1",
                rusqlite::params![work_item_id, PR],
            )
            .unwrap();
        for _ in 0..used {
            db.increment_ci_attempts_used(&work_item_id).unwrap();
        }
        let candidate = PendingMergeCheck {
            work_item_id,
            product_id,
            pr_url: PR.into(),
        };
        (db, candidate)
    }

    async fn evict(db: &WorkDb, candidate: &PendingMergeCheck, entry: &str) -> bool {
        ci_watch::on_trunk_queue_eviction_detected(
            db,
            queue_ci_contract::test_context(&CoordinatorOn),
            candidate,
            Some("boss/this-pr"),
            entry,
            "2026-12-07T00:00:00Z",
            &[failure("crash")],
        )
        .await
    }

    /// Answer the single queued exhausted-budget question.
    fn answer(db: &WorkDb, candidate: &PendingMergeCheck, grant: bool) {
        let events = db.list_gatekeeper_events_for_item(&candidate.work_item_id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trigger_kind, GatekeeperTriggerKind::CiExhaustedBudget);
        db.mark_gatekeeper_event_evaluating(&events[0].id, Some("spawn"))
            .unwrap()
            .expect("event evaluating");
        let binding = GatekeeperBinding {
            event_id: events[0].id.clone(),
            spawn_token: "spawn".into(),
        };
        db.resolve_gatekeeper_event(
            &binding,
            "judged",
            GatekeeperResolution::CiGrantExtraAttempt {
                grant,
                focus: grant.then(|| "fix the Linux argv limit".to_owned()),
            },
        )
        .unwrap();
    }

    fn blocked_reason(db: &WorkDb, candidate: &PendingMergeCheck) -> Option<String> {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT blocked_reason FROM tasks WHERE id = ?1",
                [&candidate.work_item_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn description(db: &WorkDb, task_id: &str) -> String {
        db.connect()
            .unwrap()
            .query_row("SELECT description FROM tasks WHERE id = ?1", [task_id], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[tokio::test]
    async fn queue_exhaustion_grant_spawns_focused_revision_and_shares_the_per_pr_cap() {
        for clears_enabled in [false, true] {
            let (db, candidate) = seed(3);
            db.set_attention_signal_clears(clears_enabled).unwrap();
            assert!(!evict(&db, &candidate, "entry-1").await, "waits for the coordinator");
            assert_eq!(blocked_reason(&db, &candidate), None);

            answer(&db, &candidate, true);
            assert!(evict(&db, &candidate, "entry-1").await);
            let attempt = db
                .active_ci_remediation_for_work_item(&candidate.work_item_id)
                .unwrap()
                .expect("granted attempt");
            assert_eq!(attempt.failure_kind.as_deref(), Some("trunk_queue_eviction"));
            assert_eq!(attempt.head_sha_at_trigger, "trunk:entry-1@2026-12-07T00:00:00Z");
            let revision = attempt.revision_task_id.expect("revision spawned");
            assert!(description(&db, &revision).contains("fix the Linux argv limit"));

            // The PR's one extra attempt is spent for branch and queue failures alike.
            for episode in ["head-2", "trunk:entry-2@later"] {
                assert!(matches!(
                    evaluate_exhausted_budget_with_coordinator(&db, &candidate, episode, &[failure("crash")], 4, 3)
                        .await,
                    ExhaustedBudgetStep::Exhaust
                ));
            }
            assert!(
                !db.list_attention_items_for_work_item(&candidate.work_item_id)
                    .unwrap()
                    .iter()
                    .any(|item| item.kind == ci_watch::CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND)
            );
        }
    }

    #[tokio::test]
    async fn queue_exhaustion_declined_or_unavailable_stays_exhausted() {
        for clears_enabled in [false, true] {
            let (db, candidate) = seed(3);
            db.set_attention_signal_clears(clears_enabled).unwrap();
            assert!(!evict(&db, &candidate, "entry-1").await);
            assert!(
                db.list_attention_items_for_work_item(&candidate.work_item_id)
                    .unwrap()
                    .is_empty()
            );
            answer(&db, &candidate, false);
            assert!(evict(&db, &candidate, "entry-1").await);
            assert_eq!(blocked_reason(&db, &candidate).as_deref(), Some("ci_failure_exhausted"));

            let (db, candidate) = seed(3);
            db.set_attention_signal_clears(clears_enabled).unwrap();
            db.set_bg_coordinator_available(false).unwrap();
            assert!(evict(&db, &candidate, "entry-1").await, "no coordinator, no waiting");
            assert_eq!(blocked_reason(&db, &candidate).as_deref(), Some("ci_failure_exhausted"));
            let signals = db.list_attention_items_for_work_item(&candidate.work_item_id).unwrap();
            assert!(signals.iter().any(|item| item.kind == ci_watch::CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND && item.status == "open"));
        }
    }

    #[tokio::test]
    async fn judgement_disabled_still_exhausts_immediately_with_either_signal_flag_value() {
        for clears_enabled in [false, true] {
            let (db, candidate) = seed(3);
            db.set_attention_signal_clears(clears_enabled).unwrap();
            let publisher = crate::test_support::RecordingPublisher::default();
            assert!(!publisher.feature_flag_enabled(boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG));
            assert!(
                ci_watch::on_trunk_queue_eviction_detected(
                    &db,
                    queue_ci_contract::test_context(&publisher),
                    &candidate,
                    Some("boss/this-pr"),
                    "entry-1",
                    "2026-12-07T00:00:00Z",
                    &[failure("crash")],
                )
                .await
            );
            assert!(
                db.list_gatekeeper_events_for_item(&candidate.work_item_id)
                    .unwrap()
                    .is_empty()
            );
            assert!(db.list_attention_items_for_work_item(&candidate.work_item_id).unwrap().iter()
                .any(|item| item.kind == ci_watch::CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND && item.status == "open"));
        }
    }

    #[tokio::test]
    async fn deferred_trunk_judgement_leaves_the_eviction_to_be_revisited() {
        let (db, candidate) = seed(3);
        let intent = db
            .insert_trunk_merge_intent(TrunkMergeIntentInsertInput {
                work_item_id: candidate.work_item_id.clone(),
                pr_url: PR.into(),
                pr_number: 4402,
                repo: "spinyfin/mono".into(),
                target_branch: "main".into(),
                adopted_at_head_sha: None,
                adopted_at_check_completed_at: None,
                initial_trunk_state: None,
            })
            .unwrap()
            .expect("intent");
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        assert!(!evict(&db, &candidate, "entry-1").await);

        let intent = db
            .get_active_trunk_merge_intent(&candidate.work_item_id)
            .unwrap()
            .expect("intent stays active");
        assert_eq!(intent.last_trunk_state, None);
    }

    #[tokio::test]
    async fn interrupted_grant_resumes_after_the_head_moves() {
        let (db, candidate) = seed(3);
        assert!(!evict(&db, &candidate, "entry-1").await);
        answer(&db, &candidate, true);

        // The head has moved since the grant; it is still honoured.
        let ExhaustedBudgetStep::ConsumeExtraAttempt(grant) =
            evaluate_exhausted_budget_with_coordinator(&db, &candidate, "head-moved", &[failure("crash")], 3, 3).await
        else {
            panic!("unconsumed grant must survive a head change");
        };
        // Reserve, then stop before any revision is created.
        let reserved = db
            .consume_coordinator_extra_attempt_and_insert_remediation(
                &grant.id,
                crate::work::CiRemediationInsertInput {
                    product_id: candidate.product_id.clone(),
                    work_item_id: candidate.work_item_id.clone(),
                    pr_url: PR.into(),
                    pr_number: 4402,
                    head_branch: "boss/this-pr".into(),
                    head_sha_at_trigger: "head-moved".into(),
                    attempt_kind: "fix".into(),
                    consumes_budget: 1,
                    failed_checks: ci_watch::encode_failed_checks(&[failure("crash")]),
                    failure_kind: "pr_branch_ci".into(),
                    before_commit_sha: None,
                },
                None,
            )
            .unwrap()
            .expect("reserved attempt");
        assert!(reserved.revision_task_id.is_none());

        let checker = StaticPrStateChecker(PrOpenState::Open);
        assert_eq!(
            resume_reserved_coordinator_attempts(&db, &CoordinatorOn, &checker).await,
            1
        );
        let linked = db.get_ci_remediation(&reserved.id).unwrap().unwrap();
        let revision = linked.revision_task_id.expect("revision linked on resume");
        assert!(description(&db, &revision).contains("fix the Linux argv limit"));
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 4);
        assert_eq!(
            resume_reserved_coordinator_attempts(&db, &CoordinatorOn, &checker).await,
            0
        );
    }

    #[tokio::test]
    async fn successive_coordinator_infra_verdicts_share_one_refund() {
        let (db, candidate) = seed(0);
        for (index, job_id) in [(1, "crash"), (2, "crash-2")] {
            let head = format!("fix-head-{index}");
            let attempt = db
                .insert_ci_remediation(crate::work::CiRemediationInsertInput {
                    product_id: candidate.product_id.clone(),
                    work_item_id: candidate.work_item_id.clone(),
                    pr_url: PR.into(),
                    pr_number: 4402,
                    head_branch: "boss/this-pr".into(),
                    head_sha_at_trigger: format!("before-{index}"),
                    attempt_kind: "fix".into(),
                    consumes_budget: 1,
                    failed_checks: "[]".into(),
                    failure_kind: "pr_branch_ci".into(),
                    before_commit_sha: None,
                })
                .unwrap()
                .unwrap();
            db.increment_ci_attempts_used(&candidate.work_item_id).unwrap();
            db.mark_ci_remediation_abandoned_with_head(&attempt.id, "new_head_sha_inflight", Some(&head))
                .unwrap();
            let failures = [failure(job_id)];
            let triage = || {
                ci_infra_triage::triage_infra_failures_before_dispatch(
                    &db,
                    &CoordinatorOn,
                    &candidate,
                    &head,
                    &failures,
                    stub_factory,
                )
            };
            assert_eq!(triage().await, ci_infra_triage::InfraTriageOutcome::HandledByInfraRetry);
            let event = db
                .list_gatekeeper_events_for_item(&candidate.work_item_id)
                .unwrap()
                .into_iter()
                .find(|event| event.disposition.is_none())
                .expect("pending classification");
            db.mark_gatekeeper_event_evaluating(&event.id, Some("spawn"))
                .unwrap()
                .unwrap();
            db.resolve_gatekeeper_event(
                &GatekeeperBinding {
                    event_id: event.id,
                    spawn_token: "spawn".into(),
                },
                "provider failure",
                GatekeeperResolution::CiClassify {
                    classification: boss_protocol::CiCoordinatorClassification::Infrastructure,
                },
            )
            .unwrap();
            assert_eq!(triage().await, ci_infra_triage::InfraTriageOutcome::HandledByInfraRetry);
            let prior = db.get_ci_remediation(&attempt.id).unwrap().unwrap();
            assert_eq!(prior.consumes_budget, if index == 1 { 0 } else { 1 });
            let records = db
                .list_ci_failure_classifications_for_work_item(&candidate.work_item_id, 20)
                .unwrap();
            let retry = records
                .iter()
                .find(|row| row.job_id == job_id)
                .expect("job retried even without refund");
            assert_eq!(retry.retry_job_id.as_deref(), Some(format!("retry-{job_id}").as_str()));
            assert_eq!(
                retry.decision,
                if index == 1 { "retried_and_refunded" } else { "retried" }
            );
        }
        assert_eq!(db.get_ci_attempts_used(&candidate.work_item_id).unwrap(), 1);
    }

    #[tokio::test]
    async fn queue_history_omits_this_prs_head_and_queue_builds_before_capping() {
        let (db, candidate) = seed(0);
        let history = ci_infra_triage::gather_job_history(
            &db,
            &candidate,
            "crash",
            None,
            Some(&StubReader),
            Some("boss/this-pr"),
            Instant::now() + Duration::from_secs(30),
        )
        .await;
        let ids = |runs: &[boss_protocol::CiRecentJobRun]| runs.iter().map(|r| r.job_id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&history.on_main), ["j-main"]);
        assert_eq!(ids(&history.on_other_prs), ["j-other"]);
    }

    #[tokio::test]
    async fn concrete_code_failure_is_not_held_for_an_ambiguous_job() {
        let (db, candidate) = seed(0);
        let triage = |failures: Vec<RequiredCheckFailure>| {
            let (db, candidate) = (&db, &candidate);
            async move {
                ci_infra_triage::triage_infra_failures_before_dispatch(
                    db,
                    &CoordinatorOn,
                    candidate,
                    "head-1",
                    &failures,
                    stub_factory,
                )
                .await
            }
        };
        let outcome = triage(vec![failure("crash"), failure("compile")]).await;
        assert!(matches!(
            outcome,
            ci_infra_triage::InfraTriageOutcome::FallbackToFix { .. }
        ));
        assert_eq!(
            db.list_gatekeeper_events_for_item(&candidate.work_item_id)
                .unwrap()
                .len(),
            1
        );

        assert!(outcome.excluded_check_names().is_empty());

        // A second ambiguous job finds that question active and gathers nothing.
        let reads = HISTORY_READS.load(Ordering::SeqCst);
        let outcome = triage(vec![failure("crash-2")]).await;
        assert_eq!(outcome, ci_infra_triage::InfraTriageOutcome::HandledByInfraRetry);
        assert_eq!(HISTORY_READS.load(Ordering::SeqCst), reads);
    }
}
