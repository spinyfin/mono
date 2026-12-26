//! Engine-side "Merge When Ready" action.
//!
//! Uses GitHub's live state to choose a pinned squash merge or auto-merge,
//! falling back when readiness changes during the request. If GitHub cannot
//! queue pending checks, the caller records a durable local merge request
//! for the existing merge poller to continue.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;

use boss_engine_gh_invocation::gh_output;
use boss_gh_telemetry::{callers, scope as gh_scope};

#[path = "merge_when_ready_error.rs"]
mod command_error;

use crate::merge_conflict_handoff::{
    ConflictReport, ConflictReportOutcome, ConflictSource, GITHUB_SUBMISSION_CONFLICTED, report_conflict,
};
use command_error::MergeMode;
pub use command_error::{
    GITHUB_PAUSED_MERGE_MESSAGE, MergeFailure, MergeFailureKind, MergeabilityUnsettled, WaitingForChecks,
    classify_direct_merge_error, is_merge_conflict,
};

/// True when `err` represents a merge skipped because runtime GitHub traffic is
/// paused (either [`MergeFailure::Paused`] or a typed [`boss_github::GitHubPausedError`]).
pub(crate) fn is_paused_merge_error(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<MergeFailure>(), Some(MergeFailure::Paused)) || boss_github::is_github_paused(err)
}

#[path = "merge_retry.rs"]
mod retry;
#[path = "merge_waiting.rs"]
mod waiting;
#[cfg(test)]
pub(crate) use retry::with_merge_transient_retry_enabled;
pub use retry::{
    merge_retry_not_before, merge_transient_retry_enabled, schedule_merge_retry, set_merge_transient_retry_enabled,
};
pub use waiting::resume_waiting_merge;

/// Outcome of a successful merge-when-ready call, whichever mechanism
/// produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAction {
    /// GitHub accepted a Merge When Ready request. This is intentionally the
    /// Direct-path response while GitHub's derived queue/auto-merge state is
    /// still converging; it is accurate without a replica-lagged probe.
    Requested,
    /// Conflict resolution already owns the standing merge request.
    ResolvingConflicts,
    /// A request exists but this click did not submit to the queue.
    RequestRecorded,
    /// The queue already reports this PR as merged.
    AlreadyMerged,
    /// An earlier update is waiting for GitHub checks.
    RebaseWaitingForChecks,
    /// Another operation is preparing this PR.
    InProgress,
    /// The PR was submitted to a `trunk_queue`-mechanism product's Trunk
    /// merge queue (`POST submitPullRequest`). Produced by
    /// `app::review::handle_merge_when_ready`'s `MergeMechanism::TrunkQueue`
    /// branch, not by [`gh_merge_when_ready`] — see
    /// `trunk-merge-queue-integration-queue-backed-merges-merging-ui.md`
    /// §"The merge verb: submit + standing merge intent".
    TrunkEnqueued,
    /// A subsequent Merge click found an already-active intent that is
    /// still live in the Trunk queue (or was just submitted and not yet
    /// observed). Distinct from [`Self::TrunkEnqueued`]: this click did
    /// **not** call `submitPullRequest`.
    TrunkAlreadyEnqueued,
    /// A Merge click on a CI-blocked card whose branch is behind base has
    /// committed to running the mechanical rebase rung before arming the
    /// merge. Sent early so the request reply does not time out during a slow
    /// workspace lease/rebase/push; later outcomes are surfaced via card state.
    RebasingOntoBase,
}

impl MergeAction {
    /// Stable snake_case string sent over the wire in
    /// `FrontendEvent::MergeWhenReadyAccepted`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Requested => "merge_requested",
            Self::ResolvingConflicts => "resolving_conflicts",
            Self::RequestRecorded => "merge_request_recorded",
            Self::AlreadyMerged => "already_merged",
            Self::RebaseWaitingForChecks => "rebase_waiting_for_checks",
            Self::InProgress => "merge_in_progress",
            Self::TrunkEnqueued => "trunk_enqueued",
            Self::TrunkAlreadyEnqueued => "trunk_already_enqueued",
            Self::RebasingOntoBase => "rebasing_onto_base",
        }
    }
}

/// The durable facts returned by the GitHub-native merge command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectMergeSuccess {
    /// The PR head guarded by `gh pr merge --match-head-commit`.
    pub head_sha: String,
}

/// The merge command got no answer from GitHub: `gh` did not run, or the
/// request failed on the network, a server error or a rate limit. Nothing
/// was said about the PR, so a caller that must not give up on a person's
/// request can try again, unlike a refusal (a head that moved, a PR that is
/// not mergeable), which is GitHub's answer.
///
/// GitHub's retry deadline, when known, is annotated into the diagnostic
/// as `x-ratelimit-reset:` / `retry-after:` lines for [`merge_retry_not_before`].
#[derive(Debug)]
pub struct MergeNotAnswered {
    message: String,
    pub head_sha: Option<String>,
}

impl std::fmt::Display for MergeNotAnswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MergeNotAnswered {}

impl MergeNotAnswered {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            head_sha: None,
        }
    }
}

/// Whether `gh`'s output says the request never got an answer from GitHub.
/// The classification is shared with the poller's reachability check.
fn is_transient_gh_failure(output: &str) -> bool {
    boss_github::availability::is_unanswered_failure(output)
}

/// Perform "Merge When Ready" for `pr_url`.
///
/// Shells out to `gh pr merge --auto --squash <pr_url>`, binding the request
/// to the current head SHA. Returns that SHA on success or an `Err` carrying
/// a plain-language error when rejected, or [`WaitingForChecks`] when the
/// caller must durably hold the approved head for the merge poller.
pub async fn gh_merge_when_ready(pr_url: &str) -> Result<DirectMergeSuccess> {
    gh_merge_when_ready_matching_head(pr_url, None).await
}

/// Perform "Merge When Ready" for `pr_url`, optionally pinning
/// `--match-head-commit` to an already-verified `expected_head_sha`. The fresh
/// readiness probe never replaces that caller-supplied head.
///
/// When `expected_head_sha` is `Some` (non-empty), `gh pr merge` fails before
/// GitHub accepts anything if GitHub's view of the PR head does not match
/// that SHA (preventing a lagged probe from re-introducing a pre-rebase SHA).
/// When `None`, the current head is probed first as in [`gh_merge_when_ready`].
pub async fn gh_merge_when_ready_matching_head(
    pr_url: &str,
    expected_head_sha: Option<&str>,
) -> Result<DirectMergeSuccess> {
    orchestrate(&GithubMergeClient, pr_url, expected_head_sha).await
}

#[path = "merge_orchestration.rs"]
mod orchestration;
use orchestration::{GithubMergeClient, orchestrate};

#[path = "merge_disarm.rs"]
mod disarm;

/// Remove queued and automatic merge requests, confirming GitHub's state.
pub async fn gh_disarm_auto_merge(pr_url: &str) -> Result<()> {
    let github = disarm::Github {
        runner: &boss_github::gh_runner::CommandGhRunner,
    };
    disarm::disarm(&github, pr_url).await
}

/// Executes the Direct merge-mechanism side effect (`gh pr merge --auto
/// --squash`, via [`gh_merge_when_ready`]) for a PR. `app::review`'s
/// `handle_merge_when_ready` calls this instead of the free function
/// directly so test doubles can stub the live `gh` call — see
/// `CommandDirectMergeExecutor` for the production impl and
/// `app::review`'s `trunk_queue_tests` for a fake used by the Direct-branch
/// routing tests.
#[async_trait]
pub trait DirectMergeExecutor: Send + Sync {
    async fn execute(&self, pr_url: &str) -> Result<DirectMergeSuccess>;

    /// Like [`Self::execute`], but when `expected_head_sha` is `Some`, pins
    /// `--match-head-commit` directly to that SHA, regardless of the probe head.
    async fn execute_matching_head(&self, pr_url: &str, expected_head_sha: Option<&str>) -> Result<DirectMergeSuccess> {
        let _ = expected_head_sha;
        self.execute(pr_url).await
    }

    /// Turn off the auto-merge a successful [`Self::execute`] armed, so a PR
    /// the engine has stopped merging cannot be merged by GitHub anyway.
    async fn disarm(&self, pr_url: &str) -> Result<()>;

    /// Whether GitHub currently has a queued or automatic merge for the PR. Consulted
    /// when [`Self::disarm`] fails, to tell "nothing was left to turn off"
    /// from a real failure. Executors that cannot tell report an error, which
    /// is treated as "still armed".
    async fn auto_merge_enabled(&self, _pr_url: &str) -> Result<bool> {
        Err(anyhow!("this executor cannot read auto-merge state"))
    }

    /// Asked just before a standing request's head is submitted. `true` means
    /// the PR is being brought up to date first, so it must not be submitted
    /// now.
    async fn hold_before_submit(&self, _candidate: &crate::work::PendingMergeCheck, _head_sha: &str) -> bool {
        false
    }

    /// For a Merge click: the head to record as a waiting request instead of
    /// submitting it now, because its base has to be updated first.
    async fn defers_for_base_update(&self, _work_item_id: &str, _pr_url: &str) -> Option<String> {
        None
    }
}

/// `DirectMergeExecutor` that shells out to `gh pr merge --auto --squash`
/// via [`gh_merge_when_ready`]. The production default everywhere except
/// tests that inject a fake through `ServerState`'s
/// `direct_merge_executor_override`.
#[derive(Debug, Default)]
pub struct CommandDirectMergeExecutor;

/// Run the GitHub merge command and record the attempt in the merge lifecycle
/// history. Callers record any failure via [`FailedMergeObservation`]
/// after their durable failure-handling writes commit so bus subscribers read
/// settled state.
async fn execute_observed(
    db: &crate::work::WorkDb,
    candidate: &crate::work::PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
    basis: &str,
) -> Result<DirectMergeSuccess> {
    db.observe_merge_lifecycle(&candidate.work_item_id, MergeLedgerEvent::MergeAttempted, basis);
    executor.execute(&candidate.pr_url).await
}

/// Records the failed external attempt after handling finishes, including early errors.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct FailedMergeObservation<'a> {
    db: &'a crate::work::WorkDb,
    candidate: &'a crate::work::PendingMergeCheck,
    reason: &'static str,
    classification: &'static str,
    detail: String,
    head: Option<String>,
}

impl<'a> FailedMergeObservation<'a> {
    pub(crate) fn new(
        db: &'a crate::work::WorkDb,
        candidate: &'a crate::work::PendingMergeCheck,
        err: &anyhow::Error,
        head: Option<&str>,
        reason: &'static str,
    ) -> Self {
        Self {
            db,
            candidate,
            reason,
            classification: classify_direct_merge_error(err),
            detail: format!("{err:#}"),
            head: head.or_else(|| observed_head(err)).map(str::to_owned),
        }
    }
}

impl Drop for FailedMergeObservation<'_> {
    fn drop(&mut self) {
        self.db.observe_direct_merge_attempt_failed(
            &self.candidate.work_item_id,
            &self.candidate.pr_url,
            self.reason,
            self.classification,
            Some(&self.detail),
            self.head.as_deref(),
        );
    }
}

/// Finish stopping a merge request whose GitHub queued or automatic merge was
/// still armed when conflict resolution gave up: withdraw it. A failure is
/// shown on the card (the pause is not real yet) and retried on the next sweep.
pub async fn disarm_stopped_merge(
    db: &crate::work::WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    candidate: &crate::work::PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
) {
    type DisarmKey = (std::path::PathBuf, String);
    type DisarmLock = std::sync::Arc<tokio::sync::Mutex<()>>;
    static LOCKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<DisarmKey, DisarmLock>>> =
        std::sync::OnceLock::new();
    let lock = LOCKS
        .get_or_init(Default::default)
        .lock()
        .expect("disarm locks poisoned")
        .entry((db.path().to_owned(), candidate.pr_url.clone()))
        .or_default()
        .clone();
    let _guard = lock.lock().await;
    let outcome: Result<Option<&'static str>> = async {
        if !db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)? {
            return Ok(None);
        }
        if db
            .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
            .is_some()
        {
            return Ok(None);
        }
        // This PR's last withdrawal failed: keep the obligation pending
        // and retry once its backoff ends. Other PRs are unaffected.
        if boss_engine_merge_poller::merge_disarm_cooling_down(&candidate.work_item_id) {
            return Ok(None);
        }
        match executor.disarm(&candidate.pr_url).await {
            Ok(()) => {
                boss_engine_merge_poller::clear_merge_disarm_backoff(&candidate.work_item_id);
                // The newer request this disarm raced with, captured before
                // the re-arm so a failure retires exactly that request.
                if let Some(rearmed) =
                    db.get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                {
                    match execute_observed(db, candidate, executor, "rearm_after_disarm_race").await {
                        Ok(_) => {
                            db.observe_merge_lifecycle(&candidate.work_item_id, MergeLedgerEvent::Enqueued, "rearm_after_disarm_race");
                            let _ = db.complete_merge_disarm(&candidate.work_item_id, &candidate.pr_url)?;
                            Ok(None)
                        }
                        Err(err) if err.is::<WaitingForChecks>() || err.is::<MergeabilityUnsettled>() => {
                            let _failure = (!err.is::<WaitingForChecks>()).then(|| {
                                FailedMergeObservation::new(db, candidate, &err, None, "direct_merge_error")
                            });
                            let head_sha = err
                                .downcast_ref::<WaitingForChecks>()
                                .map(|w| w.head_sha.as_str())
                                .or_else(|| err.downcast_ref::<MergeabilityUnsettled>().map(|u| u.head_sha.as_str()))
                                .expect("typed waiting or unsettled result");
                            db.complete_merge_disarm(&candidate.work_item_id, &candidate.pr_url)?;
                            db.record_waiting_merge_rearm(&candidate.work_item_id, &candidate.pr_url, head_sha, &rearmed.id)?;
                            Ok(Some("merge_waiting_for_checks"))
                        }
                        Err(err) => {
                            let _failure = FailedMergeObservation::new(db, candidate, &err, None, "direct_merge_error");
                            tracing::warn!(
                                work_item_id = %candidate.work_item_id,
                                pr_url = %candidate.pr_url,
                                ?err,
                                "withdrew the merge while a newer merge request was in flight, and could not turn it back on"
                            );
                            let _ = db.complete_merge_disarm(&candidate.work_item_id, &candidate.pr_url)?;
                            // The newer request stands; the conflict is the
                            // engine's to fix.
                            if is_merge_conflict(&err)
                                && conflict_owed(
                                    db,
                                    candidate,
                                    ConflictSource::AutoMergeRearmRefused,
                                    observed_head(&err),
                                )?
                            {
                                db.retire_github_merge_intent(
                                    &candidate.work_item_id,
                                    &candidate.pr_url,
                                    GITHUB_SUBMISSION_CONFLICTED,
                                )?;
                                return Ok(Some("merge_conflict_resolution_requested"));
                            }
                            let recorded = db.record_merge_rearm_failure(
                                &candidate.work_item_id,
                                &candidate.pr_url,
                                &rearmed.id,
                                &format!("{err:#}"),
                            )?;
                            Ok(recorded.then_some("merge_rearm_failed"))
                        }
                    }
                } else {
                    trace_auto_merge_turned_off(db, candidate, false);
                    Ok(db
                        .complete_merge_disarm(&candidate.work_item_id, &candidate.pr_url)?
                        .then_some("merge_disarm_completed"))
                }
            }
            Err(err) if err.is::<disarm::MergeCompletedDuringDisarm>() => Ok(None),
            Err(err) if is_paused_merge_error(&err) => {
                tracing::debug!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    "merge withdrawal deferred while GitHub traffic is paused"
                );
                Ok(None)
            }
            Err(err) if err.is::<disarm::MergeStateStillMaterializing>() => {
                if db.note_merge_disarm_empty_probe(&candidate.work_item_id)? {
                    Ok(None)
                } else {
                    boss_engine_merge_poller::clear_merge_disarm_backoff(&candidate.work_item_id);
                    trace_auto_merge_turned_off(db, candidate, true);
                    Ok(db
                        .complete_merge_disarm(&candidate.work_item_id, &candidate.pr_url)?
                        .then_some("merge_disarm_completed"))
                }
            }
            // GitHub rate limited or did not answer: pause pending disarms
            // engine-wide and back off this PR instead of retrying on every
            // pass. The obligation stays pending and is retried after the
            // cooldown.
            Err(err)
                if boss_engine_merge_poller::merge_mutation_rate_limit_guard_enabled()
                    && is_transient_gh_failure(&format!("{err:#}")) =>
            {
                boss_engine_merge_poller::note_merge_disarm_unanswered(&candidate.work_item_id);
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    ?err,
                    "merge withdrawal was rate limited or unanswered; retrying after the cooldown"
                );
                Ok(db
                    .record_merge_disarm_failure(&candidate.work_item_id, &format!("{err:#}"))?
                    .then_some("merge_disarm_failed"))
            }
            // A concurrent withdrawal may have finished the job. Confirm both
            // queue membership and auto-merge state before retiring the obligation.
            Err(err) => match executor.auto_merge_enabled(&candidate.pr_url).await {
                Ok(false) => {
                    tracing::debug!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        ?err,
                        "merge withdrawal failed because nothing was armed"
                    );
                    boss_engine_merge_poller::clear_merge_disarm_backoff(&candidate.work_item_id);
                    trace_auto_merge_turned_off(db, candidate, true);
                    Ok(db
                        .complete_merge_disarm(&candidate.work_item_id, &candidate.pr_url)?
                        .then_some("merge_disarm_completed"))
                }
                Err(probe_err) if probe_err.is::<disarm::MergeCompletedDuringDisarm>() => Ok(None),
                _ => {
                    db.observe_merge_lifecycle_detail(
                        &candidate.work_item_id,
                        MergeLedgerEvent::DisarmFailed,
                        "github_withdrawal_failed",
                        Some(&format!("{err:#}")),
                    );
                    tracing::warn!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        ?err,
                        "could not withdraw the merge after conflict resolution stopped"
                    );
                    if boss_engine_merge_poller::merge_mutation_rate_limit_guard_enabled() {
                        boss_engine_merge_poller::note_merge_disarm_failure(&candidate.work_item_id);
                    }
                    Ok(db
                        .record_merge_disarm_failure(&candidate.work_item_id, &format!("{err:#}"))?
                        .then_some("merge_disarm_failed"))
                }
            },
        }
    }
    .await;
    match outcome {
        Ok(Some(reason)) => {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, reason)
                .await
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "could not withdraw the GitHub merge")
        }
    }
}

/// Log that GitHub auto-merge is off for a stopped merge attempt, with the
/// reason the attempt stopped and whether the request behind it still stands.
/// GitHub's own timeline records this only as "manually disabled" by the
/// engine's account, so the engine log has to say what it was for.
fn trace_auto_merge_turned_off(
    db: &crate::work::WorkDb,
    candidate: &crate::work::PendingMergeCheck,
    already_off: bool,
) {
    let reason = db.merge_stopped_reason(&candidate.work_item_id).ok().flatten();
    let request_standing = db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)
        .ok()
        .flatten()
        .is_some();
    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr_url = %candidate.pr_url,
        reason = reason.as_deref().unwrap_or("the merge attempt was stopped"),
        already_off,
        merge_request_standing = request_standing,
        "merge_when_ready: GitHub auto-merge turned off for a stopped merge attempt",
    );
}

type ConflictGeneration = (Option<String>, Option<String>);
static CONFLICT_REFUSALS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, ConflictGeneration>>> =
    std::sync::LazyLock::new(Default::default);

/// Settlement must not retry a typed conflict refused by the preceding continuation.
pub(crate) fn conflict_continuation_refused(
    db: &crate::work::WorkDb,
    candidate: &crate::work::PendingMergeCheck,
) -> Result<bool> {
    let standing = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?;
    let attempt = db.latest_conflict_attempt_for_work_item(&candidate.work_item_id)?;
    let generation = (standing.map(|i| i.id), attempt.map(|a| a.id));
    Ok(CONFLICT_REFUSALS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&candidate.work_item_id)
        == Some(&generation))
}

pub(crate) fn note_conflict_continuation_refusal(
    work_item_id: &str,
    request_id: Option<String>,
    attempt_id: Option<String>,
) {
    CONFLICT_REFUSALS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(work_item_id.to_owned(), (request_id, attempt_id));
}

/// The head a conflict refusal was observed on, when it names one.
fn observed_head(err: &anyhow::Error) -> Option<&str> {
    err.downcast_ref::<MergeConflictObserved>()
        .map(|observed| observed.head_sha.as_str())
}

/// Record the conflict a merge was refused for as the engine's to fix. False
/// when no request stands or the kill switch is off.
fn conflict_owed(
    db: &crate::work::WorkDb,
    candidate: &crate::work::PendingMergeCheck,
    source: ConflictSource,
    head_sha: Option<&str>,
) -> Result<bool> {
    let report = ConflictReport {
        source,
        work_item_id: &candidate.work_item_id,
        pr_url: &candidate.pr_url,
        base_branch: None,
        head_sha,
    };
    Ok(matches!(
        report_conflict(db, &report)?,
        ConflictReportOutcome::Owed { .. }
    ))
}

/// Continue the user's standing request, never a merge inferred from readiness.
/// Called only after a definitive clean probe. Keeping the request in the DB
/// also recovers the gap between a successful rebase and an engine restart.
pub async fn resume_after_conflict(
    db: &crate::work::WorkDb,
    publisher: &dyn boss_execution_contracts::ExecutionPublisher,
    candidate: &crate::work::PendingMergeCheck,
    executor: &dyn DirectMergeExecutor,
) {
    let result: Result<bool> = async {
        if !db.merge_conflict_resolution_requested(&candidate.work_item_id, &candidate.pr_url)? {
            CONFLICT_REFUSALS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&candidate.work_item_id);
            return Ok(false);
        }
        if db.merge_intent_ended(&candidate.work_item_id, &candidate.pr_url)? {
            return db.stop_merge_conflict_resolution(
                &candidate.work_item_id,
                "The merge request ended; see the recorded reason on the card",
            );
        }
        if db.is_parked_or_assume_not(&candidate.work_item_id, "resume merge after conflict") {
            return Ok(false);
        }
        // A clean observation can race a mechanical push. Wait until the
        // resolver has finished its safety checks and released the attempt.
        if db
            .active_conflict_resolution_for_work_item(&candidate.work_item_id)?
            .is_some()
        {
            return Ok(false);
        }
        let has_trunk_intent = db.get_active_trunk_merge_intent(&candidate.work_item_id)?.is_some();
        if has_trunk_intent && db.has_live_conflict_revision_for_pr(&candidate.pr_url)? {
            return Ok(false);
        }
        // Revisions open when the merge was requested were confirmed by the
        // person asking; a newer one may still add commits to the PR.
        if !db.unconfirmed_merge_revisions(&candidate.work_item_id)?.is_empty() {
            return db.stop_merge_conflict_resolution(
                &candidate.work_item_id,
                "A new revision opened while the merge waited for conflict resolution",
            );
        }
        // Standing requests share the semantic repair gate, including a
        // successful mechanical rebase or a conflict that cleared on its own.
        // Queue-backed requests also release `resolving_conflicts` here once
        // no conflict resolution is live, while leaving resubmission to the
        // queue poller.
        if let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? {
            if db.task_blocked_reason(&candidate.work_item_id)?.as_deref() == Some("merge_conflict") {
                return Ok(false);
            }
            return db.hold_merge_intent_after_conflict(&intent);
        }
        // A queue-backed request is resubmitted by the queue poller once the
        // resolution lands; a GitHub-native merge here would bypass the queue.
        if has_trunk_intent {
            return Ok(false);
        }
        // Never run the merge command unless the intent can be recorded for it.
        if !db.merge_conflict_resolution_ready(&candidate.work_item_id, &candidate.pr_url)? {
            return Ok(false);
        }
        let current_head = db
            .get_pr_status_snapshot(&candidate.work_item_id)?
            .and_then(|s| s.head_sha)
            .filter(|sha| !sha.is_empty());
        if !db.design_plan_merge_signoff_allows_continuation(
            &candidate.work_item_id,
            &candidate.pr_url,
            current_head.as_deref(),
            publisher.feature_flag_enabled("background_coordinator"),
        )? {
            db.clear_design_plan_merge_approval_logged(&candidate.work_item_id, "conflict continuation refused");
            return db.stop_merge_conflict_resolution(
                &candidate.work_item_id,
                "This design PR changed; review and approve the plan disclosures in Review before merging",
            );
        }
        let attempt = db.latest_conflict_attempt_for_work_item(&candidate.work_item_id)?;
        let generation = (None::<String>, attempt.as_ref().map(|a| a.id.clone()));
        if CONFLICT_REFUSALS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&candidate.work_item_id)
            == Some(&generation)
        {
            return Ok(false);
        }
        // The request this continuation serves; a different active request
        // seen after the GitHub call is a newer one the person made meanwhile.
        let prior_intent = db
            .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
            .map(|intent| intent.id);
        match execute_observed(db, candidate, executor, "conflict_resolved").await {
            Ok(success) => {
                CONFLICT_REFUSALS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&candidate.work_item_id);
                if db.merge_intent_ended(&candidate.work_item_id, &candidate.pr_url)? {
                    db.stop_merge_conflict_resolution(
                        &candidate.work_item_id,
                        "The merge request ended; see the recorded reason on the card",
                    )?;
                    db.record_unrecorded_merge_disarm(
                        &candidate.work_item_id,
                        &candidate.pr_url,
                        &success.head_sha,
                        prior_intent.as_deref(),
                    )?;
                    return Ok(true);
                }
                match db.finish_merge_conflict_resolution(&candidate.work_item_id, &candidate.pr_url, &success.head_sha)
                {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            "merge command succeeded but the card moved on before its intent was recorded"
                        );
                        db.record_unrecorded_merge_disarm(
                            &candidate.work_item_id,
                            &candidate.pr_url,
                            &success.head_sha,
                            prior_intent.as_deref(),
                        )?;
                        return Ok(false);
                    }
                    Err(err) => {
                        if let Err(disarm_err) = db.record_unrecorded_merge_disarm(
                            &candidate.work_item_id,
                            &candidate.pr_url,
                            &success.head_sha,
                            prior_intent.as_deref(),
                        ) {
                            tracing::warn!(
                                work_item_id = %candidate.work_item_id,
                                pr_url = %candidate.pr_url,
                                ?disarm_err,
                                "could not record a disarm obligation after an unrecorded merge"
                            );
                        }
                        return Err(err);
                    }
                }
            }
            Err(err) if err.is::<WaitingForChecks>() || err.is::<MergeabilityUnsettled>() => {
                let _failure = (!err.is::<WaitingForChecks>())
                    .then(|| FailedMergeObservation::new(db, candidate, &err, None, "direct_merge_error"));
                let head_sha = err
                    .downcast_ref::<WaitingForChecks>()
                    .map(|w| w.head_sha.as_str())
                    .or_else(|| err.downcast_ref::<MergeabilityUnsettled>().map(|u| u.head_sha.as_str()))
                    .expect("typed waiting or unsettled result");
                if let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? {
                    db.hold_merge_intent_after_conflict(&intent)?;
                } else if !db.merge_intent_ended(&candidate.work_item_id, &candidate.pr_url)? {
                    // Compatibility for mechanical requests predating the
                    // standing-intent record, never a withdrawn approval.
                    db.record_waiting_merge_intent(&candidate.work_item_id, &candidate.pr_url, head_sha)?;
                }
            }
            Err(err) if is_merge_conflict(&err) => {
                let _failure = FailedMergeObservation::new(db, candidate, &err, None, "direct_merge_error");
                note_conflict_continuation_refusal(&candidate.work_item_id, generation.0, generation.1);
                // Only a request older than the standing-request record gets
                // here without one. Give it one, so the fix is owed to it.
                if db.merge_conflict_engine_owned()?
                    && !db.merge_intent_ended(&candidate.work_item_id, &candidate.pr_url)?
                {
                    let head = observed_head(&err);
                    // A request made while the merge command ran stays as it is.
                    if db
                        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                        .is_none()
                    {
                        db.record_merge_intent(&candidate.work_item_id, &candidate.pr_url, head)?;
                    }
                    conflict_owed(db, candidate, ConflictSource::MergeRetryRefused, head)?;
                }
                // GitHub still reports a conflict on this head: keep the card
                // in `resolving_conflicts` so the conflict watcher resolves it
                // rather than formatting the conflict as a terminal failure.
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    "merge_when_ready: conflict persists when resuming merge; keeping resolving state",
                );
                return Ok(false);
            }
            Err(err) if is_paused_merge_error(&err) => {
                tracing::debug!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    "merge_when_ready: continuation after conflict deferred while GitHub traffic is paused",
                );
                return Ok(false);
            }
            Err(err) => {
                let _failure = FailedMergeObservation::new(db, candidate, &err, None, "direct_merge_error");
                db.stop_merge_conflict_resolution(
                    &candidate.work_item_id,
                    &format!("Merge failed after conflict resolution: {err:#}"),
                )?;
            }
        }
        Ok(true)
    }
    .await;
    match result {
        Ok(true) => {
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "merge_conflict_continuation",
                )
                .await
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "could not continue merge after conflict resolution")
        }
    }
}

#[async_trait]
impl DirectMergeExecutor for CommandDirectMergeExecutor {
    async fn execute(&self, pr_url: &str) -> Result<DirectMergeSuccess> {
        gh_merge_when_ready(pr_url).await
    }

    async fn execute_matching_head(&self, pr_url: &str, expected_head_sha: Option<&str>) -> Result<DirectMergeSuccess> {
        gh_merge_when_ready_matching_head(pr_url, expected_head_sha).await
    }

    async fn disarm(&self, pr_url: &str) -> Result<()> {
        gh_disarm_auto_merge(pr_url).await
    }

    async fn auto_merge_enabled(&self, pr_url: &str) -> Result<bool> {
        gh_auto_merge_enabled(pr_url).await
    }
}

/// Whether GitHub still has a queued or automatic merge request for `pr_url`.
pub async fn gh_auto_merge_enabled(pr_url: &str) -> Result<bool> {
    use disarm::Client;
    let github = disarm::Github {
        runner: &boss_github::gh_runner::CommandGhRunner,
    };
    let state = github.probe(pr_url).await?;
    if state.merged {
        return Err(disarm::MergeCompletedDuringDisarm.into());
    }
    Ok(state.queued || state.auto)
}

/// Classify failed `gh pr merge` output. Unanswered transport, 5xx and
/// rate-limit output is [`MergeFailure::NotAnswered`]; a refusal is GitHub's
/// answer.
fn merge_failure_from_gh_output(output: &str) -> MergeFailure {
    if is_transient_gh_failure(output) {
        MergeFailure::NotAnswered(format!("gh pr merge failed: {}", output.trim()))
    } else {
        MergeFailure::classify(output)
    }
}

async fn run_merge_command(pr_url: &str, head_sha: &str, mode: MergeMode) -> Result<(), MergeFailure> {
    let mut args = vec!["pr", "merge", "--squash", "--match-head-commit", head_sha, pr_url];
    if mode == MergeMode::Auto {
        args.push("--auto");
    }
    let started = std::time::Instant::now();
    let output = match gh_scope(callers::MERGE_WHEN_READY, gh_output(&args)).await {
        Ok(output) => output,
        Err(err) => {
            if boss_github::is_github_paused_io(&err) {
                return Err(MergeFailure::Paused);
            }
            tracing::warn!(?err, pr_url, "could not run GitHub merge command");
            return Err(MergeFailure::NotAnswered(
                retry::annotate_rate_limit_deadline(format!("failed to spawn `gh pr merge`: {err}")).await,
            ));
        }
    };
    tracing::info!(
        pr_url,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        success = output.status.success(),
        "merge request GitHub command completed"
    );
    if output.status.success() {
        return Ok(());
    }
    let output = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    tracing::warn!(pr_url, %output, "GitHub refused merge command");
    match merge_failure_from_gh_output(&output) {
        MergeFailure::NotAnswered(message) => Err(MergeFailure::NotAnswered(
            retry::annotate_rate_limit_deadline(message).await,
        )),
        failure => Err(failure),
    }
}

/// Probed PR head and base branch carried alongside a [`MergeFailure::Conflict`]
/// refusal so callers can record the standing merge intent and start conflict
/// resolution immediately without running a second multi-command PR probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflictObserved {
    pub head_sha: String,
    pub base_ref_name: Option<String>,
}

impl std::fmt::Display for MergeConflictObserved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        MergeFailure::Conflict.fmt(f)
    }
}

#[derive(serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(rename_all = "camelCase")]
struct MergeProbe {
    head_ref_oid: String,
    #[serde(default)]
    head_ref_name: Option<String>,
    #[serde(default)]
    base_ref_name: Option<String>,
    merge_state_status: String,
    mergeable: String,
    state: String,
    is_draft: bool,
    review_decision: Option<String>,
}

fn error_from_probe_spawn(err: impl std::fmt::Display) -> anyhow::Error {
    if merge_transient_retry_enabled() {
        MergeNotAnswered::new(format!("Could not read PR before merge: {err}")).into()
    } else {
        MergeFailure::ProbeUnavailable.into()
    }
}

async fn error_from_unsuccessful_probe(diagnostic: String) -> anyhow::Error {
    if merge_transient_retry_enabled() && is_transient_gh_failure(&diagnostic) {
        return MergeNotAnswered::new(retry::annotate_rate_limit_deadline(diagnostic).await).into();
    }
    let failure = MergeFailure::classify(&diagnostic);
    if matches!(
        failure,
        MergeFailure::Permission | MergeFailure::Closed | MergeFailure::HeadChanged | MergeFailure::Conflict
    ) {
        return failure.into();
    }
    MergeFailure::ProbeAccessDenied.into()
}

async fn probe_merge_state(pr_url: &str) -> Result<MergeProbe> {
    let output = gh_scope(
        callers::MERGE_WHEN_READY,
        gh_output(&[
            "pr",
            "view",
            pr_url,
            "--json",
            "headRefOid,headRefName,baseRefName,mergeStateStatus,mergeable,state,isDraft,reviewDecision",
        ]),
    )
    .await
    .map_err(|err| {
        if boss_github::is_github_paused_io(&err) {
            return MergeFailure::Paused.into();
        }
        tracing::warn!(?err, "could not read PR before merge");
        error_from_probe_spawn(err)
    })?;
    if !output.status.success() {
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(stderr = %diagnostic, "could not read PR before merge");
        return Err(error_from_unsuccessful_probe(diagnostic.into_owned()).await);
    }
    let probe: MergeProbe = serde_json::from_slice(&output.stdout).map_err(|_| MergeFailure::IncompletePr)?;
    if probe.head_ref_oid.is_empty() {
        return Err(MergeFailure::MissingHead.into());
    }
    Ok(probe)
}

fn reject_failed_checks(checks: &[serde_json::Value]) -> Result<()> {
    if checks
        .iter()
        .any(|check| matches!(check["bucket"].as_str(), Some("fail" | "cancel")))
    {
        return Err(MergeFailure::FailedChecks.into());
    }
    Ok(())
}

async fn required_check_buckets(pr_url: &str) -> Result<Vec<serde_json::Value>> {
    let output = match gh_scope(
        callers::MERGE_WHEN_READY,
        gh_output(&["pr", "checks", pr_url, "--required", "--json", "bucket"]),
    )
    .await
    {
        Ok(output) => output,
        Err(err) => {
            if boss_github::is_github_paused_io(&err) {
                return Err(MergeFailure::Paused.into());
            }
            let diagnostic = format!("{err:#}");
            return Err(if is_transient_gh_failure(&diagnostic) {
                MergeFailure::NotAnswered(
                    retry::annotate_rate_limit_deadline(format!("failed to spawn `gh pr checks`: {err}")).await,
                )
                .into()
            } else {
                MergeFailure::RequiredChecksUnreadable.into()
            });
        }
    };
    let stderr = retry::annotate_rate_limit_deadline(String::from_utf8_lossy(&output.stderr).into_owned()).await;
    // gh exits 8 for pending checks and 1 for failed checks. Parse its typed
    // buckets even on those exits; an unparseable response is never approval.
    parse_required_checks(&output.stdout, stderr.as_bytes())
}

fn parse_required_checks(stdout: &[u8], stderr: &[u8]) -> Result<Vec<serde_json::Value>> {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if stdout.iter().all(u8::is_ascii_whitespace)
        && (message.contains("no required checks") || message.contains("no checks reported"))
    {
        return Ok(vec![]);
    }
    if is_transient_gh_failure(&message) {
        return Err(MergeFailure::NotAnswered(format!(
            "gh pr checks failed: {}",
            String::from_utf8_lossy(stderr).trim()
        ))
        .into());
    }
    serde_json::from_slice(stdout).map_err(|_| MergeFailure::RequiredChecksUnconfirmed.into())
}

#[cfg(test)]
#[path = "merge_when_ready_tests.rs"]
mod tests;

#[cfg(test)]
mod github_pause_merge_tests {
    use super::*;

    #[tokio::test]
    async fn paused_github_traffic_fails_fast_with_typed_paused_error_and_defers_disarm() {
        let pr_url = "https://github.com/spinyfin/mono/pull/42";
        boss_github::with_github_traffic_enabled_for_test(false, async {
            let merge_err = gh_merge_when_ready(pr_url)
                .await
                .expect_err("gh_merge_when_ready must fail fast while paused");
            assert_eq!(
                merge_err.downcast_ref::<MergeFailure>(),
                Some(&MergeFailure::Paused),
                "expected MergeFailure::Paused, got {merge_err:#}"
            );
            assert_eq!(merge_err.to_string(), GITHUB_PAUSED_MERGE_MESSAGE);
            assert!(is_paused_merge_error(&merge_err));

            let disarm_err = gh_disarm_auto_merge(pr_url)
                .await
                .expect_err("gh_disarm_auto_merge must fail fast while paused");
            assert!(
                is_paused_merge_error(&disarm_err),
                "disarm error must preserve typed GitHubPausedError: {disarm_err:#}"
            );
        })
        .await;
    }
}
