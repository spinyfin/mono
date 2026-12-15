//! Detection-trigger pipeline for merge-conflict handling on
//! `in_review` PRs (`tools/boss/docs/designs/merge-conflict-handling-in-review.md`).
//!
//! **Invariant: resolving a merge conflict is the engine's job.** However the
//! engine learns of a conflict, the next step is [`resolve_conflict`]. A
//! person is asked only when the engine could not resolve the conflict, and
//! then with the reason. Code that observes a conflict must not park the PR,
//! end the merge request, or ask for the merge to be requested again.
//!
//! A conflict arrives in one of two ways ([`ConflictSignal`]):
//!
//!   - GitHub reads the PR as conflicting. The mergeability sweep calls
//!     [`resolve_conflict`] directly, and the full ladder runs.
//!   - A merge queue or a refused merge says so, whatever GitHub reads. With
//!     a PR probe at hand the caller calls [`resolve_conflict`]. Without one
//!     it calls `merge_conflict_handoff::report_conflict`, which records the
//!     fix as owed, and [`resume_owed_resolution`] starts it on the next sweep.
//!
//! The database half, with the list of sources, is
//! [`crate::merge_conflict_handoff`]. See `tools/boss/docs/merge-intent.md`,
//! "Conflicts are the engine's job". What runs from [`resolve_conflict`]:
//!
//!   - [`on_conflict_detected_with`] — the PR reads
//!     [`OpenPrMergeability::Conflict`]. Checks [`conflict_deferral::gate`]
//!     and, when resolving, flips the parent `tasks` row from `in_review` to
//!     `blocked: merge_conflict` unless the auto-rebase flow already owns the
//!     slot (design Q7) or the WHERE-guard misses (human moved the row).
//!
//!   - `on_queue_conflict_eviction` — a merge queue or a refused merge
//!     reported the conflict, whatever the PR reads.
//!
//! The way back, invoked from `merge_poller::sweep_one`:
//!
//!   - [`on_resolved`] — fired when the probe reports a previously
//!     conflicting PR back in [`OpenPrMergeability::Clean`]. Flips
//!     the parent back to `in_review`, flips the engine-owned
//!     `conflict_resolutions` row to `succeeded`, and releases the
//!     worker's cube lease (design Q5). The WHERE guard ensures we
//!     only undo engine-owned transitions; a human who manually
//!     reclassified the row stays in charge.
//!
//! Both transitions are idempotent: a second call for the same
//! `(work_item, pr_url)` finds the row already in the target state
//! and updates zero rows, so re-firing on every sweep is harmless.
//!
//! Worker spawn lives in Phase 3 (`runner.rs`); this module reads the
//! attempt row written by that path to drive the retire side.
//!
//! [`OpenPrMergeability`]: crate::merge_poller::OpenPrMergeability

use boss_protocol::{
    CREATED_VIA_MERGE_CONFLICT_PREFIX, CreateRevisionInput, EffortLevel, FrontendEvent, ReasoningMode,
};

use crate::blocking_signal::{self, SignalKind};
use crate::conflict_deferral;
use crate::conflict_ladder;
use crate::conflict_remediation::{ConflictRemediationQueue, EnqueueOutcome};
use crate::merge_conflict_handoff::{ConflictReport, ConflictSource, OwedConflictFix, report_conflict};
use crate::merge_poller::{
    OpenPrMergeability, PrLifecycleProbe, PrLifecycleState, pr_labels_opt_out, stored_pr_number,
};
use crate::work::{
    ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION, ArchiveProvenance, ClearResolvedSignal,
    ConflictResolutionInsertInput, PendingMergeCheck, PrOpenState, PrStateChecker, StaticPrStateChecker, WorkDb,
};
use async_trait::async_trait;
use boss_engine_merge_poller::QueueConflictHandoff;
use boss_execution_contracts::{CubeClient, ExecutionPublisher};

/// Best-effort non-interrupting mid-run notice channel used when conflict
/// detection absorbs a new conflict into an already-running revision worker.
#[async_trait]
pub trait LiveWorkerNotifier: Send + Sync {
    async fn notify_live_worker(&self, execution_id: &str, text: String);
}

/// Decide whether the unified `auto_pr_maintenance_enabled` opt-out
/// (per-product flag or per-PR label), or the row being parked, suppresses this
/// conflict-watch transition. Returns `true` to gate the path off, logging at debug
/// for traceability. DB-read errors fall through to "not opted out"
/// so a transient lookup failure doesn't silently drop a real signal —
/// the per-PR label is the second line of defence in that case.
///
/// Phase 6 #18 / design Q7: both gates fire on either the conflict
/// flip or the retire path; "opted out" means leave the row alone.
pub(crate) fn auto_pr_maintenance_disabled(work_db: &WorkDb, candidate: &PendingMergeCheck, labels: &[String]) -> bool {
    if pr_labels_opt_out(labels) {
        tracing::debug!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            "conflict_watch: PR labelled with opt-out; skipping",
        );
        return true;
    }
    // A parked row atrophies: conflict resolution (including the mechanical
    // rebase rung it hands to the ladder) is upkeep, so every entry point
    // that shares this gate leaves the row alone until it is un-parked.
    if work_db.is_parked_or_assume_not(&candidate.work_item_id, "conflict_watch") {
        tracing::debug!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            "conflict_watch: row is parked; skipping",
        );
        return true;
    }
    match work_db.product_auto_pr_maintenance_enabled(&candidate.product_id) {
        Ok(true) => false,
        Ok(false) => {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                product_id = %candidate.product_id,
                pr_url = %candidate.pr_url,
                "conflict_watch: product opted out of auto_pr_maintenance; skipping",
            );
            true
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                product_id = %candidate.product_id,
                ?err,
                "conflict_watch: failed to read auto_pr_maintenance_enabled; treating as enabled",
            );
            false
        }
    }
}

/// When conflict remediation stopped because two consecutive workers hit the
/// same declared blocker on an unchanged base and PR head, hold until either
/// the base branch tip or the PR head advances. Once either moves, release
/// the failed row's `(work_item_id, base_sha_at_trigger, head_sha_before)`
/// UNIQUE slot (GitHub's `baseRefOid` stays pinned to PR-open time even when
/// `main` moves) so a fresh attempt can resume the preserved resolution.
fn repeated_declared_blocker_holds(work_db: &WorkDb, candidate: &PendingMergeCheck, probe: &PrLifecycleProbe) -> bool {
    if let Ok(Some(latest)) = work_db.latest_actionable_conflict_resolution(&candidate.work_item_id)
        && latest.pr_url == candidate.pr_url
        && latest.status == "failed"
        && latest.failure_reason.as_deref() == Some(crate::work::REPEATED_DECLARED_BLOCKER_REASON)
        && work_db
            .active_conflict_resolution_for_work_item(&candidate.work_item_id)
            .ok()
            .flatten()
            .is_none()
        && !work_db
            .has_live_conflict_revision_for_pr(&candidate.pr_url)
            .unwrap_or(true)
    {
        let stored_base = work_db
            .conflict_observed_base_sha(&latest.id)
            .ok()
            .flatten()
            .or_else(|| latest.base_sha_at_trigger.clone());
        let head_moved = matches!(
            (probe.head_ref_oid.as_deref(), latest.head_sha_before.as_deref()),
            (Some(cur), Some(prev)) if cur != prev
        );
        let base_moved = matches!(
            (probe.effective_base_oid(), stored_base.as_deref()),
            (Some(cur), Some(prev)) if cur != prev
        );
        let human_waived = work_db
            .is_conflict_attempt_waived_by_human_resume(&latest.id)
            .unwrap_or(false);
        if !(head_moved || base_moved || human_waived) {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %latest.id,
                "conflict_watch: repeated declared blocker still holds on unchanged base and PR head; not retrying",
            );
            return true;
        }
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            attempt_id = %latest.id,
            head_moved,
            base_moved,
            human_waived,
            "conflict_watch: base/head advanced or human retried since repeated declared blocker; freeing slot for fresh attempt",
        );
        if let Err(err) = work_db.release_repeated_blocker_key_for_moved_base(&latest.id) {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %latest.id,
                ?err,
                "conflict_watch: failed to release repeated-blocker UNIQUE key on moved base",
            );
        }
    }
    false
}

/// Test-only resolve-now wrapper around [`resolve_conflict_now`] that
/// **skips [`conflict_deferral::gate`]**.
///
/// Do not call this from production detection paths: it always starts
/// conflict resolution even when no merge has been requested. Production
/// callers go through [`resolve_conflict`] / [`on_conflict_detected_with`].
pub async fn on_conflict_detected(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: Option<&dyn CubeClient>,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> bool {
    let mode = match cube_client {
        Some(cube) => ConflictRemediationMode::Inline {
            cube,
            carry_policy: conflict_ladder::DraftCarryForwardPolicy::default(),
        },
        None => ConflictRemediationMode::Disabled,
    };
    resolve_conflict_now(work_db, publisher, mode, pr_checker, candidate, probe).await
}

/// Outcome of running the existing mechanical rebase rung for a Merge click on
/// a `blocked: ci_failure` / `blocked: ci_failure_exhausted` card whose branch
/// is behind its base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiMergeRebaseOutcome {
    /// Mechanical rebase (rung 1, or rung 0 if lockfile-only conflict)
    /// succeeded, pushed the new head, and passed the deletion tripwire.
    RebasedAndPushed,
    /// The rebase itself hit genuine residual conflicts and was handed off to
    /// the existing conflict ladder (rung 2/3).
    HandedOffToConflictLadder {
        /// Whether a conflict-resolution worker revision was spawned.
        spawned: bool,
    },
    /// Mechanical rebase pushed, but the both-parent deletion tripwire halted
    /// the card in `blocked: deletion_signoff` pending sign-off of the
    /// flagged deletions.
    HaltedForSignoff,
    /// The rebase hit a lockfile-only conflict whose regeneration failed
    /// operationally; the block was moved to `blocked: merge_conflict`.
    LockfileRegenerationFailed,
    /// A worker is currently live on this PR's chain; nothing was leased or
    /// rebased.
    DeferredForLiveWriter,
    /// Workspace leasing failed transiently after retry; nothing was rebased.
    MechanicalRungsUnavailable,
    /// Cube refused workspace preparation.
    WorkspacePreparationFailed,
    /// Operational failure before or without hitting a conflict (repo
    /// resolution, `goto`, rebase command error, or unpushed clean rebase).
    Failed(String),
    /// Another rebase or conflict resolution already owns this PR (a
    /// concurrent Merge click). Nothing was started and the card is left
    /// as the other attempt set it; the string is a complete message.
    Busy(String),
}

/// Insert a fresh `conflict_resolutions` attempt row for a Merge-click CI
/// rebase, freeing a colliding terminal row on the same frozen `(base, head)`
/// key once if needed.
fn insert_ci_merge_rebase_attempt(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> Result<crate::work::ConflictResolution, String> {
    let make_input = || ConflictResolutionInsertInput {
        product_id: candidate.product_id.clone(),
        work_item_id: candidate.work_item_id.clone(),
        pr_url: candidate.pr_url.clone(),
        pr_number: stored_pr_number(&candidate.pr_url).unwrap_or(0),
        head_branch: probe.head_ref_name.as_deref().unwrap_or("").to_owned(),
        base_branch: probe.base_ref_name.as_deref().unwrap_or("").to_owned(),
        base_sha_at_trigger: probe.base_ref_oid.clone(),
        head_sha_before: probe.head_ref_oid.clone(),
    };
    let insert = || {
        work_db.insert_conflict_resolution_with_source(make_input(), crate::work::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE)
    };
    let attempt = match insert() {
        Ok(Some(row)) => row,
        Ok(None) => {
            for prev in [
                work_db
                    .latest_conflict_resolution_for_source(
                        &candidate.work_item_id,
                        crate::work::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
                    )
                    .ok()
                    .flatten(),
                work_db
                    .latest_actionable_conflict_resolution(&candidate.work_item_id)
                    .ok()
                    .flatten(),
            ]
            .into_iter()
            .flatten()
            {
                match prev.status.as_str() {
                    "succeeded" => {
                        let _ =
                            work_db.invalidate_stale_succeeded_conflict_resolution(&prev.id, "ci_merge_rebase_retry");
                    }
                    "abandoned" if !crate::work::is_attempt_limit_reason(prev.failure_reason.as_deref()) => {
                        let _ = work_db.abandon_conflict_resolution_for_supersede(&prev.id, "ci_merge_rebase_retry");
                    }
                    _ => {}
                }
            }
            match insert() {
                Ok(Some(row)) => row,
                Ok(None) => {
                    return Err("a conflict or rebase attempt already exists for this PR head".to_owned());
                }
                Err(err) => return Err(format!("failed to record rebase attempt: {err:#}")),
            }
        }
        Err(err) => return Err(format!("failed to record rebase attempt: {err:#}")),
    };
    if attempt.status == "abandoned" {
        return Err("rebase stopped by repeated-attempt churn guard".to_owned());
    }
    Ok(attempt)
}

/// Why a Merge-click rebase cannot start for this PR right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiMergeRebaseBusy {
    /// An in-flight `ci_merge_rebase` already owns this PR (the first Merge
    /// click's own rebase). The banner reports merge-in-progress.
    MergeInProgress,
    /// A live conflict-resolution revision, or any other active conflict
    /// resolution, owns this PR. That work is not a merge in progress.
    UnrelatedConflictResolution,
}

impl CiMergeRebaseBusy {
    /// Engine-log wording; includes the base branch the click wanted.
    pub fn log_reason(self, base_branch: &str) -> String {
        match self {
            Self::MergeInProgress => format!("a rebase onto {base_branch} is already in progress for this PR"),
            Self::UnrelatedConflictResolution => {
                format!("rebase onto {base_branch} failed: a conflict resolution is already active for this PR")
            }
        }
    }
}

/// Refuse a second Merge-click rebase when this PR already has a live
/// conflict revision or a non-terminal `conflict_resolutions` row.
///
/// A `ci_merge_rebase` row is the first click's own in-flight rebase, not a
/// merge conflict. Other active conflict work is unrelated to preparing a
/// merge.
pub fn ci_merge_rebase_busy_reason(work_db: &WorkDb, work_item_id: &str, pr_url: &str) -> Option<CiMergeRebaseBusy> {
    if work_db.has_live_conflict_revision_for_pr(pr_url).unwrap_or(false) {
        return Some(CiMergeRebaseBusy::UnrelatedConflictResolution);
    }
    match work_db.active_conflict_resolution_for_work_item(work_item_id) {
        Ok(Some(active)) if active.event_source == crate::work::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE => {
            Some(CiMergeRebaseBusy::MergeInProgress)
        }
        Ok(Some(_)) => Some(CiMergeRebaseBusy::UnrelatedConflictResolution),
        _ => None,
    }
}

/// Runtime routing options for a Merge-click rebase.
pub type CiMergeRebaseOptions<'a> = CiMergeRebaseRequest<'a>;

/// Run the existing mechanical rebase rung for a Merge click on a CI-blocked PR.
/// Reuses the exact conflict-watch rebase path and hands off to the existing
/// conflict ladder if the rebase itself hits residual conflicts. An explicit
/// Merge click always requests resolution now rather than deferring.
pub struct CiMergeRebaseRequest<'a> {
    pub blocked_reason: &'a str,
    pub carry_policy: conflict_ladder::DraftCarryForwardPolicy,
    pub feature_flags: Option<&'a boss_feature_flags::FeatureFlagsStore>,
}

pub async fn rebase_for_ci_failure_merge(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    request: CiMergeRebaseRequest<'_>,
) -> CiMergeRebaseOutcome {
    let CiMergeRebaseRequest {
        blocked_reason,
        carry_policy,
        feature_flags,
    } = request;
    rebase_for_merge(
        work_db,
        publisher,
        cube_client,
        pr_checker,
        candidate,
        probe,
        MergeRebaseTerms {
            blocked_reason,
            refusal: conflict_ladder::WorkspaceRefusal::StopRemediation,
            carry_policy,
            feature_flags,
        },
    )
    .await
    .0
}

/// What differs between the callers of [`rebase_for_merge`].
pub(crate) struct MergeRebaseTerms<'a> {
    /// The block a foreign takeover puts on the card.
    pub(crate) blocked_reason: &'a str,
    pub(crate) refusal: conflict_ladder::WorkspaceRefusal,
    /// Draft delivery carry-forward policy for the mechanical rung.
    pub(crate) carry_policy: conflict_ladder::DraftCarryForwardPolicy,
    pub(crate) feature_flags: Option<&'a boss_feature_flags::FeatureFlagsStore>,
}

/// [`rebase_for_ci_failure_merge`] with the caller's choice of what a refused
/// workspace does, also returning the id of the attempt it ran. The attempt
/// may be reclassified on the way, so it is only reliably found by id.
pub(crate) async fn rebase_for_merge(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    terms: MergeRebaseTerms<'_>,
) -> (CiMergeRebaseOutcome, Option<String>) {
    let MergeRebaseTerms {
        blocked_reason,
        refusal,
        carry_policy,
        feature_flags,
    } = terms;
    let base_branch = probe
        .base_ref_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    if let Some(busy) = ci_merge_rebase_busy_reason(work_db, &candidate.work_item_id, &candidate.pr_url) {
        return (CiMergeRebaseOutcome::Busy(busy.log_reason(base_branch)), None);
    }
    let mut attempt = match insert_ci_merge_rebase_attempt(work_db, candidate, probe) {
        Ok(attempt) => attempt,
        Err(reason) => return (CiMergeRebaseOutcome::Failed(reason), None),
    };
    let attempt_id = attempt.id.clone();
    let ladder = conflict_ladder::try_mechanical_rungs_on_refusal(
        work_db,
        publisher,
        cube_client,
        candidate,
        &attempt,
        refusal,
        carry_policy,
    )
    .await;
    let outcome = match ladder {
        conflict_ladder::LadderOutcome::Retired => CiMergeRebaseOutcome::RebasedAndPushed,
        conflict_ladder::LadderOutcome::FellThrough {
            residual_conflict_files: Some(residual_files),
            ..
        } => {
            // The rebase itself conflicted and rung 0 could not resolve every
            // file: promote the row to a real conflict resolution, take over
            // the CI-failure block, and hand off to the existing conflict
            // ladder (rung 2/3).
            let _ = work_db.reclassify_ci_merge_rebase_as_conflict(&attempt.id);
            attempt.event_source = "review_watch".to_owned();
            take_over_foreign_ci_block(work_db, publisher, candidate, blocked_reason).await;
            if let Err(err) = work_db.record_blocked_conflict_attempt(&candidate.work_item_id, &attempt.id) {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %attempt.id,
                    ?err,
                    "conflict_watch: failed to stamp blocked_attempt_id during CI-merge conflict handoff",
                );
            }
            crate::trunk_merge::mark_trunk_intent_superseded_by_conflict(work_db, &candidate.work_item_id);
            let use_small_agent_profile = conflict_ladder::rung2_eligible(Some(residual_files));
            let spawned = spawn_conflict_revision_after_ladder(
                work_db,
                publisher,
                pr_checker,
                candidate,
                probe,
                &attempt,
                ConflictRevisionSpawnOptions {
                    use_small_agent_profile,
                    colliding_pr: None,
                    live_worker_notifier: None,
                    feature_flags,
                },
            )
            .await;
            if !spawned {
                publisher
                    .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "blocked_merge_conflict")
                    .await;
            }
            CiMergeRebaseOutcome::HandedOffToConflictLadder { spawned }
        }
        conflict_ladder::LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason,
        } => {
            let _ = work_db.abandon_conflict_resolution_for_supersede(&attempt.id, "ci_merge_rebase_failed");
            CiMergeRebaseOutcome::Failed(reason.to_owned())
        }
        conflict_ladder::LadderOutcome::HaltedForSignoff { .. } => {
            // The halt, optional conflict reclassification (when rung 0
            // resolved residual conflicts), `ci_failure` -> `deletion_signoff`
            // transition, CI-failure signal clear, and sign-off attention
            // filing already committed in one transaction inside
            // `halt_attempt_for_deletion_signoff`. Only the async cancellation
            // of any live CI-remediation worker remains.
            supersede_stale_ci_remediation(work_db, publisher, candidate).await;
            CiMergeRebaseOutcome::HaltedForSignoff
        }
        conflict_ladder::LadderOutcome::LockfileRegenerationFailed => {
            let _ = work_db.reclassify_ci_merge_rebase_as_conflict(&attempt.id);
            take_over_foreign_ci_block(work_db, publisher, candidate, blocked_reason).await;
            let _ = work_db.record_blocked_conflict_attempt(&candidate.work_item_id, &attempt.id);
            CiMergeRebaseOutcome::LockfileRegenerationFailed
        }
        conflict_ladder::LadderOutcome::DeferredForLiveWriter => {
            let _ =
                work_db.abandon_conflict_resolution_for_supersede(&attempt.id, "ci_merge_rebase_deferred_live_writer");
            CiMergeRebaseOutcome::DeferredForLiveWriter
        }
        conflict_ladder::LadderOutcome::MechanicalRungsUnavailable => {
            let _ = work_db.abandon_conflict_resolution_for_supersede(&attempt.id, "ci_merge_rebase_unavailable");
            CiMergeRebaseOutcome::MechanicalRungsUnavailable
        }
        conflict_ladder::LadderOutcome::WorkspacePreparationFailed => CiMergeRebaseOutcome::WorkspacePreparationFailed,
    };
    (outcome, Some(attempt_id))
}

/// How a caller of [`on_conflict_detected_with`] wants the mechanical
/// escalation ladder run for a freshly-created attempt.
///
/// The distinction that matters is **who awaits the ladder**. It leases a
/// cube workspace, rebases, and pushes — minutes of work. Awaiting that on
/// the merge poller's detection task is what blinded merge/conflict
/// detection for tens of minutes at a time (see [`crate::conflict_remediation`]).
pub enum ConflictRemediationMode<'a> {
    /// The ladder is off (no cube client): spawn the worker revision
    /// directly, i.e. straight to rung 3.
    Disabled,
    /// The mechanical ladder is off, but failed workspaces still recover.
    WorkerOnly(&'a ConflictRemediationQueue),
    /// Run the ladder inline, on the caller's task. The call does not return
    /// until the ladder finishes. Correct for callers that are not the
    /// detection loop (tests, one-shot tools).
    Inline {
        cube: &'a dyn CubeClient,
        carry_policy: conflict_ladder::DraftCarryForwardPolicy,
    },
    /// Hand the ladder to the bounded background remediator and return
    /// immediately, spawning nothing on this tick. The detection path uses
    /// this: `merge_poller::run_one_pass` must stay pure detect-and-publish.
    Deferred(&'a ConflictRemediationQueue),
}

/// Routing context for conflict detection and live-worker notices.
pub(crate) struct ConflictDetectOptions<'a> {
    pub(crate) remediation: ConflictRemediationMode<'a>,
    pub(crate) live_worker_notifier: Option<&'a dyn LiveWorkerNotifier>,
    pub(crate) feature_flags: Option<&'a boss_feature_flags::FeatureFlagsStore>,
}

/// Record an unrequested conflict, or resolve it once a merge is requested.
pub async fn on_conflict_detected_with(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    remediation: ConflictRemediationMode<'_>,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> bool {
    on_conflict_detected_with_options(
        work_db, publisher, pr_checker, candidate, probe,
        ConflictDetectOptions { remediation, live_worker_notifier: None, feature_flags: None },
    ).await
}

pub(crate) async fn on_conflict_detected_with_options(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    options: ConflictDetectOptions<'_>,
) -> bool {
    if !prepare_conflict_resolution(work_db, publisher, candidate, probe).await {
        return false;
    }
    if let conflict_deferral::Gate::Hold { recorded } =
        conflict_deferral::gate(work_db, publisher, candidate, probe).await
    {
        return recorded;
    }
    resolve_prepared_conflict(work_db, publisher, pr_checker, candidate, probe, options).await
}

/// Resolve an explicitly requested conflict through the ordinary escalation ladder.
pub async fn resolve_conflict_now(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    remediation: ConflictRemediationMode<'_>,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> bool {
    if !prepare_conflict_resolution(work_db, publisher, candidate, probe).await {
        return false;
    }
    resolve_prepared_conflict(work_db, publisher, pr_checker, candidate, probe, ConflictDetectOptions { remediation, live_worker_notifier: None, feature_flags: None }).await
}

async fn prepare_conflict_resolution(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> bool {
    // Phase 6 #18 / Q7: the unified opt-out gates the entire flow.
    // Check it first so opted-out products never even probe the
    // rebase-attempt table or touch the parent row.
    if auto_pr_maintenance_disabled(work_db, candidate, &probe.labels) {
        return false;
    }
    if crate::merge_conflict_handoff::start_resolution_for_standing_request(
        work_db,
        &candidate.work_item_id,
        &candidate.pr_url,
        probe.base_ref_name.as_deref(),
    ) {
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                "merge_conflict_resolution_requested",
            )
            .await;
    }
    // Q7: when `auto-rebase-stacked-prs` is already chasing this PR,
    // step aside. Auto-rebase escalation owns the slot until it
    // hits a terminal status; the next conflict-watch sweep will
    // re-evaluate once that resolves.
    match work_db.has_active_rebase_attempt_for_pr(&candidate.pr_url) {
        Ok(true) => {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "conflict_watch: rebase attempt active; deferring conflict flip",
            );
            return false;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "conflict_watch: failed to check rebase attempt; deferring",
            );
            return false;
        }
    }
    true
}

async fn resolve_prepared_conflict(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    options: ConflictDetectOptions<'_>,
) -> bool {
    let ConflictDetectOptions { remediation, live_worker_notifier, feature_flags } = options;
    if let Ok(Some(active)) = work_db.latest_actionable_conflict_resolution(&candidate.work_item_id)
        && active.pr_url == candidate.pr_url
        && !work_db
            .has_live_conflict_revision_for_pr(&candidate.pr_url)
            .unwrap_or(true)
    {
        match work_db.retain_conflict_revision_workspace_failure(&active.id) {
            Ok(true) => {
                publisher
                    .publish_work_item_changed(
                        &candidate.product_id,
                        &candidate.work_item_id,
                        "conflict_workspace_failed",
                    )
                    .await
            }
            Ok(false) => {}
            Err(err) => {
                tracing::error!(attempt_id = %active.id, ?err, "conflict_watch: failed to retain workspace failure");
                return false;
            }
        }
    }
    // A failed or abandoned latest attempt with no live fix vehicle must be
    // explained on the card and in an attention item. This also repairs
    // terminal rows written before the explanation was recorded.
    if let Ok(Some(latest)) = work_db.latest_actionable_conflict_resolution(&candidate.work_item_id)
        && latest.pr_url == candidate.pr_url
        && matches!(latest.status.as_str(), "failed" | "abandoned")
        && !work_db
            .is_conflict_attempt_waived_by_human_resume(&latest.id)
            .unwrap_or(false)
        && !work_db
            .has_live_conflict_revision_for_pr(&candidate.pr_url)
            .unwrap_or(true)
    {
        match work_db.ensure_conflict_stop_visible(&latest.id) {
            Ok(true) => {
                publisher
                    .publish_work_item_changed(
                        &candidate.product_id,
                        &candidate.work_item_id,
                        "conflict_remediation_stopped",
                    )
                    .await
            }
            Ok(false) => {}
            Err(err) => {
                tracing::error!(attempt_id = %latest.id, ?err, "conflict_watch: failed to surface stopped remediation")
            }
        }
    }
    // A failed workspace is not a stale revision. Keep its evidence and
    // recheck preparation through the bounded remediator, without minting
    // another revision or consuming another churn attempt.
    if let Ok(Some(attempt)) = work_db.latest_actionable_conflict_resolution(&candidate.work_item_id)
        && attempt.pr_url == candidate.pr_url
        && crate::work::conflict_workspace_failed(&attempt)
    {
        return match remediation {
            ConflictRemediationMode::Deferred(queue) | ConflictRemediationMode::WorkerOnly(queue) => {
                queue.try_enqueue(candidate, &attempt, probe) == EnqueueOutcome::Enqueued
            }
            ConflictRemediationMode::Inline { cube, .. } => {
                crate::conflict_workspace::recover(work_db, publisher, cube, None, candidate, &attempt, probe).await
            }
            ConflictRemediationMode::Disabled => false,
        };
    }
    if repeated_declared_blocker_holds(work_db, candidate, probe) {
        return false;
    }
    // Pre-flight: when an active revision fix vehicle already exists for this
    // work item, the detection flow is essentially a no-op for an `in_review`
    // parent (signal already armed, revision already in Doing). Skip the
    // upfront flip+unblock cycle to avoid redundant state changes on every
    // sweep. The blocked-parent reconciliation is handled below via the
    // re-arm path; we fall through there when `rearm` says blocked.
    let mut superseded_stale_attempt = retire_dead_superseded_conflict_revisions(work_db, &candidate.work_item_id) > 0;
    match work_db.active_conflict_resolution_for_work_item(&candidate.work_item_id) {
        Ok(Some(ref active_crz)) if active_crz.revision_task_id.is_some() => {
            match work_db.rearm_blocked_merge_conflict_signal(&candidate.work_item_id) {
                Ok(true) => {
                    // Parent is blocked with an active revision in flight — fall
                    // through to the reconciliation path in the re-arm branch,
                    // which applies the same `supersede_if_stale` check before
                    // deciding whether to reconcile or supersede: a dead/stale
                    // attempt must not survive a blind reconcile just because
                    // the parent happened to be `blocked` this pass.
                }
                Ok(false) | Err(_) => {
                    // Parent is in_review (or human-moved). Before treating this
                    // as an idempotent no-op, check whether the active crz is
                    // stale (see `supersede_if_stale`) and, if so, abandon it and
                    // fall through to spawn a fresh resolution against the
                    // current head.
                    match supersede_if_stale(work_db, candidate, probe, active_crz) {
                        SupersedeOutcome::Superseded => {
                            // Fall through: mark_chore_blocked → insert_conflict_resolution
                            // creates a new row → spawn fresh revision.
                            superseded_stale_attempt = true;
                        }
                        SupersedeOutcome::StoppedRepeatedBlocker(updated) => {
                            publish_repeated_declared_blocker_stop(publisher, work_db, &updated).await;
                            return true;
                        }
                        SupersedeOutcome::StillLive => {
                            // Same head SHA and revision is still live — idempotent
                            // no-op: re-arm the signal so maybe_clear_blocked fires
                            // when the PR becomes clean, then return false.
                            let _ = work_db.record_merge_conflict_in_flight(&candidate.work_item_id, &active_crz.id);
                            tracing::debug!(
                                work_item_id = %candidate.work_item_id,
                                attempt_id = %active_crz.id,
                                "conflict_watch: active revision in flight; idempotent probe no-op",
                            );
                            return false;
                        }
                    }
                }
            }
        }
        _ => {}
    }

    // PR#1861 fix: before attempting the normal `in_review` → `blocked`
    // flip below, check whether this row is already stuck in a FOREIGN
    // watcher's bucket with the live probe now reporting CONFLICTING. A row
    // another watcher flipped to `blocked: <reason>` and never returned to
    // `in_review` (e.g. the ci_watch merge-queue-rebounce gap fixed above)
    // is invisible to `mark_chore_blocked_merge_conflict`'s `status='in_review'`
    // WHERE guard — every subsequent sweep would silently no-op forever
    // without this takeover. Design §Q2's priority order (dependency >
    // review_feedback > merge_conflict > ci_failure_exhausted > ci_failure)
    // and §Q1 ("conflict pre-empts CI") both say merge_conflict outranks a
    // `ci_failure` / `ci_failure_exhausted` block, so only those two reasons
    // are eligible for a *scalar* takeover. A higher-priority foreign reason
    // (dependency, review_feedback, …) keeps its scalar block — we do not
    // steal the card — but the PR is still CONFLICTING, so we still mint a
    // conflict-resolution revision. Declining to mint is what left a
    // conflicting PR sitting unnoticed while other revisions were already
    // open on the same chain.
    let mut skip_parent_flip = false;
    match work_db.task_blocked_reason(&candidate.work_item_id) {
        Ok(Some(reason))
            if (reason == "ci_failure" || reason == "ci_failure_exhausted")
                && !work_db
                    .active_blocked_signals(&candidate.work_item_id)
                    .unwrap_or_default()
                    .iter()
                    .any(|s| s.reason == "merge_conflict") =>
        {
            // Guarded on there being no already-active `merge_conflict`
            // side-table signal: when both signals are legitimately active at
            // once (the polymorphic multi-signal model — see
            // `polymorphic_clear_each_signal_independent_when_both_active`),
            // conflict detection is already independently tracked and must
            // not collapse it into a scalar takeover; leave that case to the
            // normal re-arm path below. The genuine PR#1861 orphan has
            // no `merge_conflict` signal at all — only ci_watch ever touched
            // this row — so the takeover applies cleanly there.
            if !take_over_foreign_ci_block(work_db, publisher, candidate, &reason).await {
                return false;
            }
            // Row is now `blocked: merge_conflict`; fall through into the
            // normal flip attempt below, which will hit the WHERE-guard-miss
            // re-arm path and correctly recognise the row as already ours.
        }
        Ok(Some(reason)) if reason != "merge_conflict" => {
            // Keep the scalar reason. Skip the `in_review` → `blocked:
            // merge_conflict` flip (the WHERE guard would miss anyway)
            // and fall through to insert + spawn.
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                owning_reason = %reason,
                "conflict_watch: row parked in another watcher's bucket; keeping that reason, still minting a conflict revision",
            );
            skip_parent_flip = true;
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "conflict_watch: failed to read blocked_reason for foreign-bucket check; continuing",
            );
        }
    }

    // Try to flip the parent from `in_review` → `blocked: merge_conflict`.
    // The WHERE guard (`status = 'in_review'`) is load-bearing: it protects
    // rows a human moved away from `in_review` (return false, leave alone).
    // If the guard misses because the task is already `blocked: merge_conflict`,
    // we fall into the stale-crz re-arm path below.
    //
    // IMPORTANT (post-revision-unification): if `maybe_spawn_conflict_revision`
    // succeeds, we immediately clear this flip back to `in_review` and upsert
    // the signal row — the parent stays in Review while the fix is in flight.
    // The flip is only kept when there is NO active fix vehicle (churn cap,
    // create_revision failure).
    let task_flipped_to_blocked = if skip_parent_flip {
        false
    } else {
        match work_db.mark_chore_blocked_merge_conflict(&candidate.work_item_id, &candidate.pr_url) {
            Ok(Some(_task)) => true,
            Ok(None) => {
                // WHERE guard missed. Two sub-cases:
                // (a) Human moved the row — leave it alone.
                // (b) Task IS blocked:merge_conflict — check for an active revision
                //     fix vehicle and reconcile if found (post-revision-unification
                //     catch-up for rows that were blocked before this model shipped),
                //     or dispatch a fresh attempt for the stale-base scenario.
                let is_blocked = match work_db.rearm_blocked_merge_conflict_signal(&candidate.work_item_id) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            ?err,
                            "conflict_watch: failed to check/rearm blocked signal; skipping",
                        );
                        return false;
                    }
                };
                if !is_blocked {
                    tracing::debug!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        "conflict_watch: WHERE guard missed; row not blocked:merge_conflict (manually moved); skipping",
                    );
                    return false;
                }
                // Task IS blocked:merge_conflict; signal re-armed.
                //
                // Check for an active (pending/running) crz.
                //   - Active crz with revision_task_id: the fix vehicle is in
                //     flight but the parent is erroneously blocked (pre-model-
                //     change rows). Reconcile by clearing the block
                //     so the parent returns to Review.
                //   - Active crz without revision_task_id: old-style bespoke
                //     execution still running — leave blocked, no new dispatch.
                //   - No active crz: check latest terminal status for stale-base
                //     re-arm vs churn-guard terminal.
                match work_db.active_conflict_resolution_for_work_item(&candidate.work_item_id) {
                    Ok(Some(active_crz)) => {
                        if active_crz.revision_task_id.is_some() {
                            // Before blindly reconciling, check whether this attempt
                            // is stale/dead (`supersede_if_stale`) — e.g. the linked
                            // revision died in an engine restart. Reconciling a dead
                            // attempt back to `in_review` would strand the parent
                            // with no live fix vehicle until some *later* pass
                            // happened to observe it via the `in_review` branch
                            // above; superseding here instead means a dead revision
                            // is caught on the very first pass that finds it,
                            // regardless of which state the parent is in.
                            match supersede_if_stale(work_db, candidate, probe, &active_crz) {
                                SupersedeOutcome::Superseded => {
                                    // Fall through (do not reconcile-and-return): the
                                    // shared flip+insert logic below re-affirms the
                                    // (already blocked) parent, inserts a fresh attempt
                                    // at the now-freed UNIQUE key, and spawns a
                                    // replacement revision — which unblocks the parent
                                    // back to in_review once it spawns.
                                    superseded_stale_attempt = true;
                                }
                                SupersedeOutcome::StoppedRepeatedBlocker(updated) => {
                                    publish_repeated_declared_blocker_stop(publisher, work_db, &updated).await;
                                    return true;
                                }
                                SupersedeOutcome::StillLive => {
                                    // Active revision fix vehicle, but parent is blocked.
                                    // This is the reconciliation path for rows that were
                                    // blocked before the revision-unification model shipped.
                                    // Flip parent back to in_review; the revision card in
                                    // Doing is the user-visible "something is happening."
                                    tracing::info!(
                                        work_item_id = %candidate.work_item_id,
                                        pr_url = %candidate.pr_url,
                                        attempt_id = %active_crz.id,
                                        revision_task_id = %active_crz.revision_task_id.as_deref().unwrap_or(""),
                                        "conflict_watch: active revision in flight but parent blocked; reconciling to in_review",
                                    );
                                    let reconciled = match work_db
                                        .clear_chore_blocked_merge_conflict(&candidate.work_item_id, &candidate.pr_url)
                                    {
                                        Ok(Some(_)) => true,
                                        Ok(None) => false,
                                        Err(err) => {
                                            tracing::warn!(
                                                work_item_id = %candidate.work_item_id,
                                                ?err,
                                                "conflict_watch: failed to reconcile block during re-arm",
                                            );
                                            false
                                        }
                                    };
                                    if reconciled {
                                        if let Err(err) = work_db
                                            .record_merge_conflict_in_flight(&candidate.work_item_id, &active_crz.id)
                                        {
                                            tracing::warn!(
                                                work_item_id = %candidate.work_item_id,
                                                ?err,
                                                "conflict_watch: failed to record in-flight signal during reconcile",
                                            );
                                        }
                                        publisher
                                            .publish_work_item_changed(
                                                &candidate.product_id,
                                                &candidate.work_item_id,
                                                "conflict_revision_in_flight",
                                            )
                                            .await;
                                    }
                                    publisher
                                        .publish_frontend_event_on_product(
                                            &candidate.product_id,
                                            FrontendEvent::ConflictResolutionStarted {
                                                attempt: work_db.remediation_entry(active_crz.list_entry()),
                                                product_id: candidate.product_id.clone(),
                                                work_item_id: candidate.work_item_id.clone(),
                                                attempt_id: active_crz.id.clone(),
                                                pr_url: candidate.pr_url.clone(),
                                            },
                                        )
                                        .await;
                                    tracing::info!(
                                        work_item_id = %candidate.work_item_id,
                                        reconciled,
                                        "conflict_watch: re-arm reconciliation complete",
                                    );
                                    return reconciled;
                                }
                            }
                        } else if active_crz.status == "pending" {
                            // A `pending` attempt with no revision is the shape
                            // the ladder path deliberately leaves behind when it
                            // declines to spawn a worker this tick:
                            // `MechanicalRungsUnavailable` (rung-1 lease failure)
                            // and, under `ConflictRemediationMode::Deferred`,
                            // every tick where the background remediator declined
                            // the enqueue. That is explicitly a **retry** state —
                            // "the attempt stays pending with no revision_task_id
                            // so the next tick re-enters the ladder" is the whole
                            // contract — so fall through to the shared
                            // insert/lookup + ladder block below.
                            //
                            // Returning `false` here (as this branch used to)
                            // made that contract a lie and stranded the row: once
                            // the parent is `blocked: merge_conflict` with a
                            // pending attempt, the `in_review` pre-flight above
                            // no longer applies and the flip's WHERE guard always
                            // misses, so every subsequent sweep landed here and
                            // no-opped. Nothing was in flight, nothing was
                            // scheduled, and the only automatic recovery was the
                            // startup-only
                            // `reconcile_orphaned_conflict_ladder_attempts`.
                            //
                            // Falling through creates nothing duplicate: the
                            // INSERT below UNIQUE-collides with this very row and
                            // falls back to it, and the remediation queue's own
                            // dedup declines a second ladder run while one is
                            // genuinely in flight.
                            tracing::debug!(
                                work_item_id = %candidate.work_item_id,
                                pr_url = %candidate.pr_url,
                                attempt_id = %active_crz.id,
                                "conflict_watch: blocked signal re-armed; attempt pending with no fix vehicle; \
                                 re-entering the ladder for it",
                            );
                        } else {
                            // `running` with no revision: the legacy bespoke
                            // dispatch (`mark_conflict_resolution_running`, which
                            // stamps a real lease/workspace/worker onto the row)
                            // genuinely has an actor holding a cube workspace
                            // against this PR. Re-entering would race a mechanical
                            // rebase against it, so this one really is "leave it
                            // alone" rather than "stranded".
                            tracing::debug!(
                                work_item_id = %candidate.work_item_id,
                                pr_url = %candidate.pr_url,
                                attempt_id = %active_crz.id,
                                "conflict_watch: blocked signal re-armed; old-style crz still running; no new dispatch",
                            );
                            return false;
                        }
                    }
                    Ok(None) => {
                        // No active crz. Check the most recent crz to decide
                        // whether to re-arm.
                        let latest = match work_db.latest_actionable_conflict_resolution(&candidate.work_item_id) {
                            Ok(latest) => latest,
                            Err(err) => {
                                tracing::warn!(
                                    work_item_id = %candidate.work_item_id,
                                    ?err,
                                    "conflict_watch: failed to read latest crz during re-arm; skipping dispatch",
                                );
                                return false;
                            }
                        };
                        // No crz at all → a fresh block, not a stale-base scenario;
                        // the insert path handles it (treated as "pending").
                        let latest_status = latest.as_ref().map(|c| c.status.as_str()).unwrap_or("pending");
                        match latest_status {
                            "succeeded" => {
                                // Previous attempt succeeded but the PR is CONFLICTING
                                // again. Fall through to the insert path, which
                                // creates a fresh row keyed on (base, head).
                                tracing::info!(
                                    work_item_id = %candidate.work_item_id,
                                    pr_url = %candidate.pr_url,
                                    base_ref_oid = ?probe.base_ref_oid,
                                    head_ref_oid = ?probe.head_ref_oid,
                                    "conflict_watch: stale-base re-arm: succeeded crz but PR still CONFLICTING; attempting fresh dispatch",
                                );
                                // Wedge fix (mono#1398/#1764): when the succeeded
                                // attempt's UNIQUE key still equals the current
                                // probe's (base + head unchanged since it "succeeded"
                                // — the resolution never advanced the head, yet the
                                // PR is CONFLICTING again), the fall-through INSERT
                                // below would collide and no fresh attempt could ever
                                // land, so `on_conflict_detected` would re-detect this
                                // exact state every ~6s forever. Invalidate the stale
                                // succeeded row (freeing its UNIQUE slot) so exactly
                                // one churn-guarded fresh attempt proceeds; once the
                                // churn guard trips, the parent rests `blocked` for
                                // human attention instead of hot-looping.
                                //
                                // Only when the INSERT would genuinely collide: both
                                // key columns are non-NULL (NULL is distinct in the
                                // UNIQUE index, so a NULL base/head never collides)
                                // and equal to the succeeded row's. When the head has
                                // advanced (the healthy re-arm — see
                                // `rearm_dispatches_fresh_attempt_when_succeeded_crz_has_stale_frozen_base`),
                                // the keys differ and we leave the succeeded row alone.
                                if let Some(succeeded) = latest.as_ref() {
                                    let would_collide = probe.base_ref_oid.is_some()
                                        && probe.head_ref_oid.is_some()
                                        && probe.base_ref_oid.as_deref() == succeeded.base_sha_at_trigger.as_deref()
                                        && probe.head_ref_oid.as_deref() == succeeded.head_sha_before.as_deref();
                                    if would_collide {
                                        tracing::warn!(
                                            work_item_id = %candidate.work_item_id,
                                            pr_url = %candidate.pr_url,
                                            attempt_id = %succeeded.id,
                                            base_ref_oid = ?probe.base_ref_oid,
                                            head_ref_oid = ?probe.head_ref_oid,
                                            "conflict_watch: succeeded crz's UNIQUE key still matches the CONFLICTING probe (head never advanced); \
                                             invalidating the stale success to free the slot for one churn-guarded fresh attempt",
                                        );
                                        if let Err(err) = work_db.invalidate_stale_succeeded_conflict_resolution(
                                            &succeeded.id,
                                            "stale_success_still_conflicting",
                                        ) {
                                            tracing::warn!(
                                                work_item_id = %candidate.work_item_id,
                                                attempt_id = %succeeded.id,
                                                ?err,
                                                "conflict_watch: failed to invalidate stale succeeded crz; fresh insert may still collide",
                                            );
                                        }
                                    }
                                }
                            }
                            "pending" | "deferred" | "superseded" => {
                                // No previous crz (or brand-new pending one) — fall
                                // through to the insert path; it handles idempotency
                                // via the UNIQUE key guard. A deferral record
                                // (`deferred`, or `superseded` once it ended) is
                                // not an attempt either: the conflict it recorded
                                // has never been tried, so it gets a fresh one.
                            }
                            "abandoned"
                                if latest.as_ref().and_then(|c| c.failure_reason.as_deref())
                                    == Some(crate::work::CONFLICT_RESTART_ORPHAN_REASON) =>
                            {
                                // Startup already freed this key. Preserve the durable
                                // reason so repeated restarts never spend the churn budget.
                            }
                            other => {
                                // An attempt-limit stop is the human-attention
                                // terminal — do not retry. Any other abandoned/
                                // failed row (typically `revision_create_failed`)
                                // left the PR CONFLICTING with no live vehicle;
                                // free the UNIQUE key and fall through to one
                                // churn-guarded fresh attempt. Returning false
                                // here is what made conflict minting look like
                                // it worked (in_review parent, first spawn ok)
                                // except when the first spawn had already failed.
                                if let Some(latest_row) = latest.as_ref()
                                    && work_db
                                        .is_conflict_attempt_waived_by_human_resume(&latest_row.id)
                                        .unwrap_or(false)
                                {
                                    tracing::info!(
                                        work_item_id = %candidate.work_item_id,
                                        pr_url = %candidate.pr_url,
                                        attempt_id = %latest_row.id,
                                        terminal_status = other,
                                        "conflict_watch: latest terminal conflict attempt was waived by human resume; freeing slot for fresh attempt",
                                    );
                                    if let Err(err) = work_db.release_conflict_resolution_key(&latest_row.id) {
                                        tracing::warn!(
                                            work_item_id = %candidate.work_item_id,
                                            attempt_id = %latest_row.id,
                                            ?err,
                                            "conflict_watch: failed to release human-waived conflict attempt UNIQUE key",
                                        );
                                    }
                                } else if other == "abandoned"
                                    && !crate::work::is_attempt_limit_reason(
                                        latest.as_ref().and_then(|c| c.failure_reason.as_deref()),
                                    )
                                {
                                    if let Some(abandoned) = latest.as_ref() {
                                        tracing::info!(
                                            work_item_id = %candidate.work_item_id,
                                            attempt_id = %abandoned.id,
                                            failure_reason = ?abandoned.failure_reason,
                                            "conflict_watch: abandoned crz but PR still CONFLICTING; \
                                             freeing the UNIQUE key for one churn-guarded retry",
                                        );
                                        if let Err(err) = work_db.abandon_conflict_resolution_for_supersede(
                                            &abandoned.id,
                                            "retry_abandoned_still_conflicting",
                                        ) {
                                            tracing::warn!(
                                                work_item_id = %candidate.work_item_id,
                                                attempt_id = %abandoned.id,
                                                ?err,
                                                "conflict_watch: failed to free abandoned crz UNIQUE key",
                                            );
                                        }
                                    }
                                } else if other == "failed"
                                    && latest
                                        .as_ref()
                                        .and_then(|c| c.failure_reason.as_deref())
                                        .is_some_and(|reason| reason.starts_with("lockfile_regeneration_failed"))
                                {
                                    // Terminal only for this PR head. The probe's
                                    // base oid mirrors GitHub's `baseRefOid`, which
                                    // does not track `main` moving, so only a head
                                    // push (or a manual retry) re-arms the attempt.
                                    // The failed row is kept.
                                    // A probe with no head oid cannot show the head
                                    // moved, so fail closed: treat it as the same head
                                    // rather than re-arming a failure every tick.
                                    let same_head = latest.as_ref().is_some_and(|failed| {
                                        probe.head_ref_oid.is_none()
                                            || probe.head_ref_oid.as_deref() == failed.head_sha_before.as_deref()
                                    });
                                    if same_head {
                                        tracing::debug!(
                                            work_item_id = %candidate.work_item_id,
                                            attempt_id = ?latest.as_ref().map(|c| c.id.as_str()),
                                            "conflict_watch: lockfile regeneration still failed for this PR head; not retrying",
                                        );
                                        return false;
                                    }
                                    tracing::info!(
                                        work_item_id = %candidate.work_item_id,
                                        pr_url = %candidate.pr_url,
                                        attempt_id = ?latest.as_ref().map(|c| c.id.as_str()),
                                        head_ref_oid = ?probe.head_ref_oid,
                                        "conflict_watch: lockfile regeneration failed on a previous PR head; inserting a fresh attempt",
                                    );
                                } else if other == "failed"
                                    && latest.as_ref().and_then(|c| c.failure_reason.as_deref())
                                        == Some(crate::work::REPEATED_DECLARED_BLOCKER_REASON)
                                {
                                    // Reaching here means the early gate above
                                    // already verified that base or PR head
                                    // moved and released any colliding key;
                                    // fall through to insert a fresh attempt.
                                    tracing::info!(
                                        work_item_id = %candidate.work_item_id,
                                        pr_url = %candidate.pr_url,
                                        attempt_id = ?latest.as_ref().map(|c| c.id.as_str()),
                                        "conflict_watch: base or PR head advanced after repeated declared blocker; inserting a fresh attempt",
                                    );
                                } else {
                                    tracing::debug!(
                                        work_item_id = %candidate.work_item_id,
                                        terminal_status = other,
                                        "conflict_watch: blocked signal re-armed; latest crz terminal ({other}); churn guard owns retry",
                                    );
                                    return false;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            ?err,
                            "conflict_watch: failed to check active crz during re-arm; skipping dispatch",
                        );
                        return false;
                    }
                }
                // task was already blocked (re-arm path), didn't flip here.
                false
            }
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    ?err,
                    "conflict_watch: failed to flip row to blocked: merge_conflict",
                );
                return false;
            }
        }
    };

    // Another row in the revision family can observe this same PR, and an
    // ended attempt can still have a live worker. Do not mint a competitor.
    if work_db
        .has_live_conflict_revision_for_pr(&candidate.pr_url)
        .unwrap_or(true)
    {
        if task_flipped_to_blocked {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "conflict_watch: a conflict revision for this PR is still running or queued; \
                 not minting another",
            );
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "blocked_merge_conflict")
                .await;
        } else {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "conflict_watch: a conflict revision for this PR is still running or queued; \
                 not minting another",
            );
        }
        return false;
    }

    // Trunk merge-queue coordination (design §"Coordination with
    // conflict_watch / ci_watch"): a conflict detected while a Trunk merge
    // intent is still live in the queue is real — Trunk will fail it too —
    // so the conflict resolver takes over the slot. Best-effort and
    // idempotent (a no-op for a non-`trunk_queue` product, or an intent
    // that's already evicted/superseded/awaiting resubmit).
    //
    // Placed here — immediately before the point every remaining code path
    // shares (proceeding to supersede any CI remediation and insert a fresh
    // `conflict_resolutions` attempt row) — so the sentinel is only ever set
    // on a path where conflict_watch is genuinely about to mint an attempt
    // for the slot. A foreign-reason (non-CI, non-merge_conflict) row now
    // reaches this point too (`skip_parent_flip`): it keeps its own scalar
    // block, but conflict_watch still mints an attempt, and `on_resolved`
    // clears the sentinel via `attempt_transitioned` regardless of the
    // scalar reason — so the sentinel is not stranded there. Only
    // auto-rebase-active and the WHERE-guard-miss "row not blocked
    // :merge_conflict, manually moved" skip return early without minting,
    // and it is only those two paths that would strand the intent in the
    // sentinel forever: `on_resolved` only clears it once `conflict_watch`
    // itself observes the PR mergeable again, which never happens for a
    // slot it never took over.
    crate::trunk_merge::mark_trunk_intent_superseded_by_conflict(work_db, &candidate.work_item_id);

    // PR#1861 fix: design §Q1 says conflict pre-empts CI — but only
    // the CI side of that rule was enforced (`on_ci_failure_detected` defers
    // to an active `conflict_resolutions` attempt). Whenever conflict_watch
    // is genuinely proceeding to own this PR (fresh flip, foreign-bucket
    // takeover, or a stale-base re-arm), supersede any active
    // `ci_remediations` attempt too — conflict and CI remediation are never
    // supposed to be concurrently active for the same work item. Without
    // this, a stale attempt from e.g. a merge-queue-rebounce fix would sit
    // `pending` forever (no retire path ever marks it `succeeded` once
    // conflict_watch has taken the PR over), stranding a phantom "ci
    // failing" badge alongside the correct conflict block.
    supersede_stale_ci_remediation(work_db, publisher, candidate).await;

    // Insert the `conflict_resolutions` attempt row. The UNIQUE key is
    // `(work_item_id, base_sha_at_trigger, head_sha_before)`, so a second
    // sweep for the same base+head returns `Ok(None)` — idempotent and
    // safe to call on every conflict-detected event. NOTE:
    // `base_sha_at_trigger` mirrors GitHub's PR `baseRefOid`, which is
    // fixed at PR-open time and does NOT track `main` advancing under an
    // in-review PR — it is not "the current main SHA," and re-arms can't
    // rely on it changing. `head_sha_before` is what actually varies
    // across re-arms: a genuine resolution attempt pushes a new commit,
    // so a re-arm past a stale `succeeded` row sees a different head and
    // gets a fresh key here, while a true repeat probe (nothing has
    // changed since the last attempt) still collides and dedupes. The
    // churn guard pre-abandons the 4th attempt inside a rolling 1h window.
    let attempt = match work_db.insert_conflict_resolution(ConflictResolutionInsertInput {
        product_id: candidate.product_id.clone(),
        work_item_id: candidate.work_item_id.clone(),
        pr_url: candidate.pr_url.clone(),
        pr_number: stored_pr_number(&candidate.pr_url).unwrap_or(0),
        head_branch: probe.head_ref_name.as_deref().unwrap_or("").to_owned(),
        base_branch: probe.base_ref_name.as_deref().unwrap_or("").to_owned(),
        base_sha_at_trigger: probe.base_ref_oid.clone(),
        head_sha_before: probe.head_ref_oid.clone(),
    }) {
        Ok(Some(a)) => {
            if let Some(base_oid) = probe.effective_base_oid()
                && let Err(err) = work_db.record_conflict_observed_base_sha(&a.id, base_oid)
            {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %a.id,
                    base_oid,
                    ?err,
                    "conflict_watch: failed to persist observed_base_sha on new conflict attempt",
                );
            }
            conflict_deferral::label_attempt(work_db, &a);
            Some(a)
        }
        Ok(None) => {
            // UNIQUE collision — a row for this (base, head) key already
            // exists. This used to be silent, which made the preceding
            // "dispatching fresh attempt" log actively misleading (it
            // logged intent to dispatch, then this no-op quietly ate it).
            // Log the colliding row so the fall-through is diagnosable,
            // then fall back to a lookup so the started-event still fires
            // if that row happens to be active.
            let colliding = work_db
                .latest_actionable_conflict_resolution(&candidate.work_item_id)
                .ok()
                .flatten();
            // Only the live attempt that actually holds this probe's
            // `(base, head)` key may be reused. Any other active attempt is
            // stale (it was created for a different head) and adopting it
            // would aim the fix and the retire path at the wrong attempt.
            let active = work_db
                .active_conflict_resolution_for_work_item(&candidate.work_item_id)
                .unwrap_or(None)
                .filter(|a| {
                    let holds_key =
                        a.base_sha_at_trigger == probe.base_ref_oid && a.head_sha_before == probe.head_ref_oid;
                    if !holds_key {
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            attempt_base_sha = ?a.base_sha_at_trigger,
                            attempt_head_sha = ?a.head_sha_before,
                            probe_base_sha = ?probe.base_ref_oid,
                            probe_head_sha = ?probe.head_ref_oid,
                            "conflict_watch: active attempt does not hold the colliding key; not adopting it",
                        );
                    }
                    holds_key
                });
            // Reusing an attempt must leave the same trail as inserting one:
            // the task's `blocked_attempt_id` names it, so the retire path can
            // match the block to the attempt when the PR becomes mergeable.
            if let Some(a) = active.as_ref()
                && let Err(err) = work_db.record_blocked_conflict_attempt(&candidate.work_item_id, &a.id)
            {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %a.id,
                    ?err,
                    "conflict_watch: failed to record adopted attempt as blocked_attempt_id",
                );
            }
            // A `pending` attempt with no revision is the row the blocked
            // re-arm path above deliberately falls through on so the ladder
            // can be retried for it. That collision is the *expected*
            // outcome of a retry tick, not an anomaly — warning on it every
            // sweep for the life of a stuck conflict would bury the genuine
            // "an attempt was silently eaten" signal this line exists for.
            let expected_ladder_reentry = active
                .as_ref()
                .is_some_and(|a| a.status == "pending" && a.revision_task_id.is_none());
            if expected_ladder_reentry {
                tracing::debug!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    attempt_id = ?active.as_ref().map(|a| a.id.as_str()),
                    "conflict_watch: no fresh attempt for this key; re-entering the existing pending attempt",
                );
            } else {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    base_sha_at_trigger = ?probe.base_ref_oid,
                    head_sha_before = ?probe.head_ref_oid,
                    colliding_attempt_id = ?colliding.as_ref().map(|c| c.id.as_str()),
                    colliding_status = ?colliding.as_ref().map(|c| c.status.as_str()),
                    "conflict_watch: insert_conflict_resolution UNIQUE collision; no fresh attempt created for this key",
                );
            }
            active
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "conflict_watch: failed to insert conflict_resolution attempt; continuing without execution request",
            );
            None
        }
    };

    // Phase 3 cutover / post-revision-unification parent-state model:
    //
    // For a genuinely-new live attempt, create an engine-triggered revision.
    // If the revision spawns successfully (or an existing revision is already
    // in flight via a UNIQUE-collision path):
    //   - Clear the task back to `in_review` (undoing the upfront flip).
    //   - Upsert the `task_blocked_signals` row so `maybe_clear_blocked`
    //     dispatches `on_resolved` when the PR later becomes mergeable.
    //   - Parent stays in Review column while the fix is in Doing.
    // If the revision fails (create_revision gate refused) or the churn cap
    // pre-abandoned the attempt:
    //   - Keep the `blocked: merge_conflict` flip (no revision vehicle means
    //     the parent must surface in the Blocked column for human attention).
    // The "clear the upfront flip back to in_review + record the in-flight
    // signal" sequence is the #1007 parent-state model, now written once in
    // [`crate::blocking_signal`] and shared with the CI-failure path.
    let mut task_unblocked_for_revision = false;
    let mut minted_revision = false;

    if let Some(ref a) = attempt {
        if a.status == "pending" && a.revision_task_id.is_none() {
            // Escalation ladder: before spawning a full worker, try
            // the engine-direct mechanical rungs. On a clean rebase (rung 1)
            // the conflict is resolved and pushed with no agent; the harness
            // retires this attempt and clears the parent back to Review, so we
            // return without ever spawning a worker. `cube_client` is `Some`
            // when the host supplied one; `None` takes the worker-only path.
            //
            // A `FellThrough` residue that is bounded (`rung2_eligible`) means
            // the residual conflict is a small, focused fix rather than a
            // large/architectural one — the spawn below uses rung 2's small-
            // agent profile instead of the default full-worker one.
            let mut use_small_agent_profile = false;
            let mut mechanical_rungs_unavailable = false;
            // A running normal revision must learn about the conflict before
            // the ladder defers for its live writer. Absorb through the shared
            // spawn path below, without attempting a rebase under that worker.
            // Without a notifier, retain the ladder's live-writer deferral:
            // an uninformed worker cannot take responsibility for new work.
            let live_absorbing_writer = absorption_enabled(feature_flags)
                && live_worker_notifier.is_some()
                && work_db
                    .absorbable_revision_for_work_item(&candidate.work_item_id)
                    .ok()
                    .flatten()
                    .is_some_and(|id| work_db.live_writer_execution_id(&id).ok().flatten().is_some());
            if live_absorbing_writer {
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %a.id,
                    "conflict_watch: handing conflict to the running revision before mechanical remediation",
                );
            } else if let ConflictRemediationMode::Deferred(queue) = remediation {
                // Detect-and-publish only. The attempt row above is the
                // durable "conflict observed, remediation needed" record;
                // the ladder (and the worker-revision spawn it falls
                // through to) runs on the remediator's own tasks. Nothing
                // is spawned on this tick, exactly as on the
                // `MechanicalRungsUnavailable` path — and for the same
                // reason: the attempt stays `pending` with no
                // `revision_task_id`, so a declined enqueue is retried by a
                // later detection tick rather than lost.
                //
                // That retry is not hypothetical: the blocked re-arm path
                // above (`active_crz.status == "pending"` with no revision)
                // exists precisely to route the next tick back here. Both
                // declines below are therefore recoverable —
                // `AlreadyInFlight` resolves when the running ladder reports
                // its outcome, and `Cooldown` can now only be owed by an
                // outcome that genuinely asked to be retried
                // (`RemediationDisposition::RetryAfterCooldown`), so it
                // lapses within one cooldown window.
                mechanical_rungs_unavailable = true;
                match queue.try_enqueue(candidate, a, probe) {
                    EnqueueOutcome::Enqueued => {
                        tracing::info!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: conflict observed; mechanical rungs handed to the background \
                             remediator (detection path does not wait)",
                        );
                    }
                    EnqueueOutcome::AlreadyInFlight => {
                        tracing::debug!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: remediation already in flight for this PR; not enqueuing again",
                        );
                    }
                    EnqueueOutcome::Cooldown => {
                        tracing::debug!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: remediation for this PR completed recently; deferring re-entry \
                             until the cooldown elapses",
                        );
                    }
                }
            } else if let ConflictRemediationMode::Inline { cube, carry_policy } = remediation {
                match conflict_ladder::try_mechanical_rungs(work_db, publisher, cube, candidate, a, carry_policy).await
                {
                    conflict_ladder::LadderOutcome::Retired => {
                        tracing::info!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: conflict auto-resolved by engine-direct rebase (rung 1); no worker spawned",
                        );
                        return true;
                    }
                    conflict_ladder::LadderOutcome::HaltedForSignoff { .. } => {
                        // A mechanical rung pushed a resolution the
                        // deletion tripwire rejected. The task is already
                        // `blocked: deletion_signoff` pending operator
                        // sign-off — do NOT spawn a worker (no automatic
                        // remediation for a flagged deletion).
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: mechanical rung's resolution rejected by the deletion tripwire; \
                             halted for operator sign-off, no worker spawned",
                        );
                        return true;
                    }
                    conflict_ladder::LadderOutcome::LockfileRegenerationFailed => {
                        // Lockfile regeneration failed in the environment.
                        // The attempt is terminal for this PR head
                        // (`failed`, reason recorded, attention item
                        // filed). A later probe whose head has moved
                        // starts a fresh attempt; a worker would not do
                        // better on the same head.
                        tracing::warn!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: lockfile regeneration failed; attempt failed, no worker spawned",
                        );
                        return true;
                    }
                    conflict_ladder::LadderOutcome::FellThrough {
                        residual_conflict_files,
                        ..
                    } => {
                        use_small_agent_profile = conflict_ladder::rung2_eligible(residual_conflict_files);
                    }
                    conflict_ladder::LadderOutcome::DeferredForLiveWriter => {
                        // A worker is live on this PR's chain, so the engine
                        // must not rebase under it. Like an unavailable
                        // rung: spawn nothing and leave the attempt
                        // `pending`; a later tick re-enters the ladder.
                        mechanical_rungs_unavailable = true;
                        tracing::info!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: a worker is live on this PR's chain; engine rebase deferred, \
                             no worker spawned, ladder will retry on the next tick",
                        );
                    }
                    conflict_ladder::LadderOutcome::MechanicalRungsUnavailable => {
                        // Rung 1's workspace lease failed even after a
                        // retry — an infra hiccup, not evidence of a
                        // large/semantic conflict. Spawning the most
                        // expensive rung (full worker) on that signal
                        // would be strictly worse than trying again
                        // shortly, so this tick spawns nothing at all:
                        // the attempt stays `pending` with no
                        // `revision_task_id`, and the next
                        // `conflict_watch` tick re-enters the ladder
                        // from scratch.
                        mechanical_rungs_unavailable = true;
                        tracing::info!(
                            work_item_id = %candidate.work_item_id,
                            pr_url = %candidate.pr_url,
                            attempt_id = %a.id,
                            "conflict_watch: mechanical rungs unavailable this attempt (rung-1 lease); \
                             no worker spawned, ladder will retry on the next tick",
                        );
                    }
                    conflict_ladder::LadderOutcome::WorkspacePreparationFailed => return true,
                }
            } else {
                // No cube client, so the escalation ladder (rungs 0/1, including
                // the deterministic lockfile resolver) is not attempted this
                // dispatch. This used to be a debug-only line, invisible in the
                // production trace and therefore unfalsifiable from the
                // outside (spinyfin/mono#2032): promote to INFO
                // with the canonical routing-verdict line so "why no rung
                // activity for this PR?" is always answerable.
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    attempt_id = %a.id,
                    "conflict_watch: mechanical rebase ladder disabled (no cube client); spawning worker directly (rung 3)",
                );
                conflict_ladder::record_tier(
                    work_db,
                    a,
                    "engine_rebase",
                    "skipped",
                    "no cube client; mechanical rungs not attempted",
                );
                conflict_ladder::log_routing_verdict(
                    &candidate.work_item_id,
                    stored_pr_number(&candidate.pr_url).map(|n| n as u64),
                    &[],
                    "skip",
                    "no cube client; ladder (rungs 0/1) never attempted",
                );
            }
            // Fresh attempt — try to spawn a revision (or hand off to an
            // existing pending/running revision on the same PR), unless the
            // ladder itself was unavailable this tick (rung-1 lease failure):
            // in that case spawn nothing and leave the attempt `pending` for
            // the next tick's retry (see the match arm above).
            if !mechanical_rungs_unavailable {
                let spawned = maybe_spawn_conflict_revision(
                    work_db,
                    publisher,
                    pr_checker,
                    candidate,
                    probe,
                    a,
                    ConflictRevisionSpawnOptions {
                        use_small_agent_profile,
                        colliding_pr: None,
                        live_worker_notifier,
                        feature_flags,
                    },
                )
                .await
                .has_fix_vehicle();
                if spawned {
                    minted_revision = true;
                    task_unblocked_for_revision =
                        blocking_signal::unblock_for_revision(work_db, SignalKind::MergeConflict, candidate, &a.id);
                }
                // If !spawned: attempt abandoned (revision_create_failed). Parent
                // stays `blocked: merge_conflict`.
            }
        } else if a.revision_task_id.is_some() && task_flipped_to_blocked {
            // UNIQUE collision: existing revision in flight (repeat probe at
            // same base sha). The upfront flip to blocked was premature — clear
            // it back so the parent stays in Review while the fix continues.
            task_unblocked_for_revision =
                blocking_signal::unblock_for_revision(work_db, SignalKind::MergeConflict, candidate, &a.id);
        } else if a.status == "abandoned" {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                attempt_id = %a.id,
                failure_reason = ?a.failure_reason,
                churn_guard_threshold = crate::work::CHURN_GUARD_THRESHOLD,
                churn_guard_window_secs = crate::work::CHURN_GUARD_WINDOW_SECS,
                "conflict_watch: conflict resolution attempt pre-abandoned; stopping automatic remediation for human attention",
            );
        }
        // a.status == "abandoned" (churn guard) with no revision_task_id:
        // parent stays blocked — this is the human-attention terminal.
    }

    let attempt_stopped = attempt
        .as_ref()
        .is_some_and(|a| matches!(a.status.as_str(), "abandoned" | "failed"));

    // Publish parent state-change event.
    // - Flipped to blocked (churn cap, create_revision failure, UNIQUE-collision
    //   with no active revision), or superseded a dead revision / stopped an
    //   attempt on an already-blocked parent: "blocked_merge_conflict"
    // - Fix vehicle spawned (parent is now/stays `in_review` with revision
    //   in Doing): "conflict_revision_in_flight"
    // - Pure no-op (idempotent UNIQUE collision with existing revision): no event
    if task_unblocked_for_revision || minted_revision {
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                "conflict_revision_in_flight",
            )
            .await;
    } else if task_flipped_to_blocked || attempt_stopped || superseded_stale_attempt {
        publisher
            .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "blocked_merge_conflict")
            .await;
    }

    if let Some(ref a) = attempt {
        publisher
            .publish_frontend_event_on_product(
                &candidate.product_id,
                crate::remediation_push::conflict_detected(work_db, a),
            )
            .await;
    }

    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr_url = %candidate.pr_url,
        base_ref_oid = ?probe.base_ref_oid,
        attempt_id = ?attempt.as_ref().map(|a| a.id.as_str()),
        attempt_status = ?attempt.as_ref().map(|a| a.status.as_str()),
        attempt_failure_reason = ?attempt.as_ref().and_then(|a| a.failure_reason.as_deref()),
        task_flipped_to_blocked,
        task_unblocked_for_revision,
        superseded_stale_attempt,
        raw_mergeable = %probe.raw_mergeable,
        raw_merge_state_status = %probe.raw_merge_state_status,
        "conflict_watch: PR conflicts with base; conflict detection ran",
    );
    task_flipped_to_blocked
        || task_unblocked_for_revision
        || minted_revision
        || attempt_stopped
        || superseded_stale_attempt
}

/// Result of inspecting an in-flight conflict-resolution attempt for staleness
/// in [`supersede_if_stale`].
enum SupersedeOutcome {
    /// The linked revision is still running or queued, or neither head SHA nor
    /// revision liveness indicates staleness; keep the active attempt.
    StillLive,
    /// The stale attempt was abandoned (and its moot revision closed) so the
    /// caller can fall through to re-detect and spawn a fresh attempt.
    Superseded,
    /// The dead revision repeated an earlier declared blocker on an unchanged
    /// base and PR head; the attempt was stopped and no replacement should spawn.
    StoppedRepeatedBlocker(Box<crate::work::ConflictResolution>),
}

async fn publish_repeated_declared_blocker_stop(
    publisher: &dyn ExecutionPublisher,
    work_db: &WorkDb,
    updated: &crate::work::ConflictResolution,
) {
    publisher
        .publish_frontend_event_on_product(
            &updated.product_id,
            FrontendEvent::ConflictResolutionFailed {
                attempt: work_db.remediation_entry(updated.list_entry()),
                product_id: updated.product_id.clone(),
                work_item_id: updated.work_item_id.clone(),
                attempt_id: updated.id.clone(),
                pr_url: updated.pr_url.clone(),
                failure_reason: crate::work::REPEATED_DECLARED_BLOCKER_REASON.to_owned(),
            },
        )
        .await;
    publisher
        .publish_work_item_changed(&updated.product_id, &updated.work_item_id, "blocked_merge_conflict")
        .await;
}

/// Is `active_crz` (an in-flight attempt with a linked revision) stale?
/// A linked revision that is still running or queued (see
/// [`WorkDb::is_conflict_revision_running_or_queued`]) is never superseded,
/// even when the PR head has moved: a push can land while the worker is
/// still resolving, and head movement must not replace a live fix vehicle.
/// Otherwise the crz is stale when either:
///   (a) the probe head SHA has moved since the crz was created — the
///       revision pushed a commit but didn't resolve the conflict, then its
///       exec was abandoned by the orphan sweep (not NudgeBreakerParked, so
///       finalize_conflict_resolution_attempt never ran), leaving the crz
///       `pending` with `revision_task_id` set against an old head; or
///   (b) a revision is linked (and, having passed the liveness check above,
///       is dead) — it reached a terminal status (in_review/done/archived)
///       without the crz ever being finalised (same orphan-sweep
///       abandonment scenario, head SHA unchanged), or its execution died
///       outright (e.g. an engine restart) while the task itself never
///       progressed past a live status.
/// Mirrors ci_watch's stale-head supersede logic.
///
/// Returns [`SupersedeOutcome::StillLive`] when the attempt should stay active,
/// [`SupersedeOutcome::StoppedRepeatedBlocker`] when the dead revision repeated
/// an earlier declared blocker on an unchanged base and PR head (stopping
/// remediation immediately instead of superseding), or
/// [`SupersedeOutcome::Superseded`] after abandoning the stale row (nullifying
/// `base_sha_at_trigger` when the base hasn't also moved so the UNIQUE key is
/// freed for a fresh insert) so the caller falls through to re-detect.
///
/// Called from **both** places `on_conflict_detected` discovers an active
/// crz with a linked revision — the `in_review` idempotency check and the
/// `blocked` reconciliation path — so a dead/stale attempt is superseded on
/// the first detection pass that observes it, regardless of which state the
/// parent happens to be in on that pass. Previously only the `in_review`
/// branch ran this check; the `blocked` branch just reconciled blindly,
/// which let a revision killed by an engine restart survive until some
/// later pass happened to find the parent back in `in_review`.
fn supersede_if_stale(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    active_crz: &crate::work::ConflictResolution,
) -> SupersedeOutcome {
    let current_head_sha = probe.head_ref_oid.as_deref();
    // A push can change the head while the existing worker is still
    // resolving it. Head movement must not replace a live fix vehicle.
    if let Some(revision) = active_crz.revision_task_id.as_deref()
        && work_db.is_conflict_revision_running_or_queued(revision).unwrap_or(true)
    {
        return SupersedeOutcome::StillLive;
    }
    let head_sha_stale = match current_head_sha {
        Some(current) => active_crz
            .head_sha_before
            .as_deref()
            .map(|s| s != current)
            .unwrap_or(false),
        None => false, // can't compare — conservative: don't supersede
    };
    // The liveness check above already returned for a live revision, so any
    // linked revision that reaches here is dead.
    let revision_dead = active_crz.revision_task_id.is_some();
    if !(head_sha_stale || revision_dead) {
        return SupersedeOutcome::StillLive;
    }
    if revision_dead && !head_sha_stale {
        match work_db.evaluate_dead_conflict_revision(&active_crz.id, probe.effective_base_oid()) {
            Ok(crate::work::DeadConflictRevisionVerdict::StoppedRepeatedBlocker(updated)) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %updated.id,
                    pr_url = %updated.pr_url,
                    "conflict_watch: conflict revision hit the same declared blocker on an unchanged base; stopping remediation",
                );
                return SupersedeOutcome::StoppedRepeatedBlocker(updated);
            }
            Ok(crate::work::DeadConflictRevisionVerdict::AllowRetry) => {}
            Err(err) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    attempt_id = %active_crz.id,
                    ?err,
                    "conflict_watch: failed to evaluate declared blocker on dead conflict revision",
                );
            }
        }
    }
    // base_sha_changed is true when the PR's base (main) has also advanced
    // since this crz was created — the realistic path for crz rows that sat
    // pending for hours. In that case the stale row's UNIQUE key
    // (work_item_id, base_sha_at_trigger) differs from the fresh row's, so a
    // plain abandon is safe. When base SHA is unchanged (same-base head-move,
    // terminal-revision, or dead-revision-with-no-head-move), we must also
    // nullify base_sha_at_trigger on the abandoned row so the INSERT below can
    // create a fresh row at the same key and the churn guard can count this
    // supersede, matching ci_watch's abandon path.
    let base_sha_changed = head_sha_stale && probe.base_ref_oid.as_deref() != active_crz.base_sha_at_trigger.as_deref();
    tracing::info!(
        work_item_id = %candidate.work_item_id,
        attempt_id = %active_crz.id,
        stale_sha = ?active_crz.head_sha_before,
        current_sha = ?current_head_sha,
        revision_task_id = ?active_crz.revision_task_id,
        head_sha_stale,
        revision_dead,
        base_sha_changed,
        "conflict_watch: active crz is stale; superseding and re-detecting",
    );
    if base_sha_changed {
        // Base SHA advanced: plain abandon suffices; the INSERT below uses a
        // new (work_item_id, base_sha) key and will not collide.
        if let Err(err) = work_db.mark_conflict_resolution_abandoned(&active_crz.id, "superseded_stale_head") {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %active_crz.id,
                ?err,
                "conflict_watch: failed to abandon stale crz (base changed); falling through anyway",
            );
        }
    } else if let Err(err) = work_db.abandon_conflict_resolution_for_supersede(&active_crz.id, "superseded_stale_head")
    {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            attempt_id = %active_crz.id,
            ?err,
            "conflict_watch: failed to abandon stale crz (same base); falling through anyway",
        );
    }
    // The abandoned crz's revision (if it ever spawned one) is superseded by
    // the fresh detection this function's caller falls through to — a stale
    // row left open here is exactly the "N open rows piled up on one PR"
    // bug (mono#… "merge-conflict/CI-fix rows should be tombstoned
    // automatically"): nothing else closes a merely-superseded revision
    // until the parent PR eventually merges, which can be arbitrarily far
    // in the future on a still-conflicting PR.
    close_superseded_moot_revision(
        work_db,
        &candidate.work_item_id,
        active_crz.revision_task_id.as_deref(),
        "superseded by a fresh merge-conflict detection cycle",
    );
    SupersedeOutcome::Superseded
}

/// Close any `merge-conflict:` revision of `work_item_id` whose spawning
/// attempt was already superseded on an earlier pass (for example when its
/// worker was still draining at supersession time) and that no longer has a
/// live or queued execution.
fn retire_dead_superseded_conflict_revisions(work_db: &WorkDb, work_item_id: &str) -> usize {
    let Ok(revision_ids) = work_db.open_superseded_conflict_revisions(work_item_id) else {
        return 0;
    };
    let mut closed = 0;
    for revision_task_id in &revision_ids {
        if work_db
            .is_conflict_revision_running_or_queued(revision_task_id)
            .unwrap_or(true)
        {
            continue;
        }
        let archival_reason = format!(
            "spawning merge-conflict attempt was already superseded and revision is no longer running \
             (work_item_id={work_item_id}, revision_task_id={revision_task_id})"
        );
        if let Ok(Some(_)) = work_db.close_moot_revision_task(
            revision_task_id,
            ArchiveProvenance::new(ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION, &archival_reason),
        ) {
            closed += 1;
            tracing::info!(
                work_item_id,
                revision_task_id,
                "conflict_watch: closed a dead merge-conflict revision of an already-superseded attempt",
            );
        }
    }
    closed
}

/// Close `revision_task_id` (a moot merge-conflict/CI-fix revision) because
/// its spawning attempt was just superseded by a fresh detection cycle for
/// the same PR — the [`is_moot_revision_kind`] discriminator on
/// [`WorkDb::close_moot_revision_task`] already refuses anything else, so
/// this is safe to call unconditionally whenever an attempt is abandoned
/// for supersede. No-op (logged at debug) when there is no revision, it is
/// already terminal, or a worker is still live driving it — closing it out
/// from under that worker is not this function's job.
fn close_superseded_moot_revision(work_db: &WorkDb, work_item_id: &str, revision_task_id: Option<&str>, reason: &str) {
    let Some(revision_task_id) = revision_task_id else {
        return;
    };
    if let Ok(crate::work::WorkItem::Task(rev) | crate::work::WorkItem::Chore(rev)) =
        work_db.get_work_item(revision_task_id)
        && !crate::work::is_moot_revision_kind(&rev.created_via)
    {
        return;
    }
    let archival_reason = format!("{reason} (work_item_id={work_item_id}, revision_task_id={revision_task_id})");
    match work_db.close_moot_revision_task(
        revision_task_id,
        ArchiveProvenance::new(ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION, &archival_reason),
    ) {
        Ok(Some(_)) => {
            tracing::info!(
                work_item_id,
                revision_task_id,
                reason,
                "conflict_watch: closed a superseded revision task",
            );
        }
        Ok(None) => {
            tracing::debug!(
                work_item_id,
                revision_task_id,
                "conflict_watch: superseded revision already terminal/in_review, or a worker is still live",
            );
        }
        Err(err) => {
            tracing::warn!(
                work_item_id,
                revision_task_id,
                ?err,
                "conflict_watch: failed to close superseded revision task",
            );
        }
    }
}

/// Close every engine-created merge-conflict revision of the work item whose
/// spawning `conflict_resolutions` attempt already ended, now that GitHub
/// reports the PR mergeable.
///
/// [`on_resolved`] only reaches the *active* attempt, and the merge poller
/// only dispatches it while the parent still carries a `merge_conflict`
/// signal. A revision whose attempt ended first was parked `blocked` by the
/// revision reconciler and then closed by nothing, so it kept the parent in
/// Review > Blocked on a PR that no longer conflicts. The merge poller calls
/// this on every definitive-clean mergeability probe. Only `merge-conflict:`
/// revisions are touched; a revision with a live worker is left alone by
/// [`WorkDb::close_moot_revision_task`]. Returns the number closed.
pub(crate) fn retire_moot_conflict_revisions(
    work_db: &WorkDb,
    candidate: &PendingMergeCheck,
    labels: &[String],
) -> usize {
    // Ledger cleanup for leftover `pending` attempts: a later attempt that
    // already reached a terminal state, or a pending row sitting on a
    // mergeable PR with no live worker. A pending row whose linked
    // revision is already dead is retired too; only a running/queued
    // revision or an in-flight mechanical rung keeps the row. Runs even
    // when the parent is unblocked (the `maybe_clear_blocked` retire path
    // never sees those rows) and even when the product opted out of
    // auto-maintenance — this is not a new remediation, it is retiring an
    // attempt that is no longer live.
    if let Err(err) = work_db.retire_stale_pending_conflict_attempts(&candidate.work_item_id, true) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            ?err,
            "conflict_watch: failed to retire stale pending conflict attempts on a mergeable PR",
        );
    }
    if auto_pr_maintenance_disabled(work_db, candidate, labels) {
        return 0;
    }
    let revision_ids = match work_db.open_conflict_revisions_of_ended_attempts(&candidate.work_item_id) {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                ?err,
                "conflict_watch: failed to look up open conflict revisions of ended attempts",
            );
            return 0;
        }
    };
    let mut closed = 0;
    for revision_task_id in &revision_ids {
        let archival_reason = format!(
            "PR is mergeable again and the attempt that spawned this merge-conflict revision already ended; \
             revision moot (work_item_id={}, revision_task_id={revision_task_id})",
            candidate.work_item_id,
        );
        match work_db.close_moot_revision_task(
            revision_task_id,
            ArchiveProvenance::new(ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION, &archival_reason),
        ) {
            Ok(Some(_)) => {
                closed += 1;
                tracing::info!(
                    work_item_id = %candidate.work_item_id,
                    revision_task_id,
                    "conflict_watch: closed a stale merge-conflict revision; its attempt ended and the PR is mergeable",
                );
            }
            Ok(None) => {} // a worker is still live on it, or it just settled
            Err(err) => tracing::warn!(
                work_item_id = %candidate.work_item_id,
                revision_task_id,
                ?err,
                "conflict_watch: failed to close stale merge-conflict revision",
            ),
        }
    }
    closed
}

/// Abandon any active `ci_remediations` attempt for this work item and
/// clear its `ci_failure` in-flight signal — best-effort, silent no-op when
/// none exists. Design §Q1 ("conflict pre-empts CI") means conflict and CI
/// remediation are never supposed to be concurrently active for the same
/// work item; `on_ci_failure_detected` already enforces the CI side of that
/// (it defers to an active `conflict_resolutions` attempt), so this is the
/// symmetric enforcement from the conflict side. Called unconditionally by
/// [`on_conflict_detected`] right before it commits to owning the PR.
///
/// This runs on every detection tick that reaches the insert step, not only
/// the first: a conflict attempt that is still `pending` with no revision
/// re-enters here each tick. An explicit start therefore refuses to re-open a
/// CI-fix attempt while a conflict attempt is active for the work item
/// (`conflict_attempt_preempting_ci_reopen` in `boss_work_db`); otherwise the
/// next tick would abandon the re-opened attempt and close its revision
/// before the run the owner asked for could start. The abandon itself is
/// logged by the ledger write.
async fn supersede_stale_ci_remediation(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
) {
    let Ok(Some(stale)) = work_db.active_ci_remediation_for_work_item(&candidate.work_item_id) else {
        return;
    };
    let abandoned = match work_db.mark_ci_remediation_abandoned(&stale.id, "superseded_by_conflict") {
        Ok(row) => row,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                attempt_id = %stale.id,
                ?err,
                "conflict_watch: failed to abandon stale ci_remediation superseded by conflict",
            );
            None
        }
    };
    if let Err(err) = work_db.clear_ci_failure_signal_only(&candidate.work_item_id) {
        tracing::warn!(
            work_item_id = %candidate.work_item_id,
            ?err,
            "conflict_watch: failed to clear stale ci_failure signal superseded by conflict",
        );
    }
    close_superseded_moot_revision(
        work_db,
        &candidate.work_item_id,
        stale.revision_task_id.as_deref(),
        "superseded: merge-conflict resolution pre-empts CI-fix for the same PR",
    );
    // Report the abandoned row, with the signal already cleared, so the app
    // stops showing "ci failing" for an attempt it still holds as running.
    if let Some(attempt) = &abandoned {
        crate::remediation_push::publish_ci_attempt(work_db, publisher, attempt).await;
    }
}

/// Foreign-bucket takeover (PR#1861 fix): re-bucket a row that is
/// currently `blocked: ci_failure` (or `ci_failure_exhausted`) into
/// `blocked: merge_conflict` because the live probe now reports CONFLICTING.
///
/// Also supersedes any active `ci_remediations` attempt for the row —
/// design §Q1 says conflict pre-empts CI, so a CI-fix attempt still "in
/// flight" against a PR now known to conflict is stale. Left alone it would
/// strand a `pending` row forever: no retire path ever marks it
/// `succeeded` for the merge-queue-rebounce case (`on_ci_resolved`
/// deliberately declines to retire a `merge_queue_rebounce` attempt from a
/// clean head-branch probe, and the execution-stop retire path requires
/// per-check names a rebounce attempt never records), which would leave a
/// permanent phantom "ci failing" badge alongside the correct conflict
/// block.
///
/// Returns `true` on a successful re-bucket (WHERE-guard hit); `false` on a
/// guard miss (raced with a concurrent clear) or DB error, both logged. The
/// caller should treat `false` the same as any other "not ours to touch
/// this sweep" outcome.
async fn take_over_foreign_ci_block(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    from_reason: &str,
) -> bool {
    // The caller (`on_conflict_detected`) also unconditionally supersedes
    // any active `ci_remediations` attempt right before it inserts a fresh
    // `conflict_resolutions` row, covering every path that reaches that
    // point (including this takeover, once it falls through). Called here
    // too so the row's ownership signals are consistent immediately after a
    // successful takeover even if a caller inspects them before that point.
    supersede_stale_ci_remediation(work_db, publisher, candidate).await;
    match work_db.retarget_blocked_ci_failure_to_merge_conflict(&candidate.work_item_id, &candidate.pr_url) {
        Ok(Some(_)) => {
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                from_reason,
                "conflict_watch: row parked in ci_watch's bucket but live probe reports CONFLICTING; \
                 re-bucketing into blocked: merge_conflict",
            );
            true
        }
        Ok(None) => {
            tracing::debug!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "conflict_watch: foreign-bucket takeover WHERE guard missed (raced); skipping",
            );
            false
        }
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "conflict_watch: failed to re-bucket foreign ci_failure block",
            );
            false
        }
    }
}

/// The fall-through half of [`on_conflict_detected_with`]'s ladder block,
/// callable on its own so the background remediator
/// ([`crate::conflict_remediation`]) can finish what the detection pass
/// deliberately did not wait for: when the mechanical rungs don't resolve
/// the conflict, spawn the worker revision and clear the parent back to
/// Review so it stays in the Review column while the fix runs in Doing.
///
/// Same sequence as the inline path (`maybe_spawn_conflict_revision` →
/// [`blocking_signal::unblock_for_revision`] → publish
/// `conflict_revision_in_flight`), so a deferred remediation lands the
/// parent in exactly the state an inline one would have.
#[derive(Clone, Copy)]
pub(crate) struct ConflictRevisionSpawnOptions<'a> {
    pub(crate) use_small_agent_profile: bool,
    pub(crate) colliding_pr: Option<u64>,
    pub(crate) live_worker_notifier: Option<&'a dyn LiveWorkerNotifier>,
    pub(crate) feature_flags: Option<&'a boss_feature_flags::FeatureFlagsStore>,
}

pub(crate) async fn spawn_conflict_revision_after_ladder(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    attempt: &crate::work::ConflictResolution,
    options: ConflictRevisionSpawnOptions<'_>,
) -> bool {
    spawn_conflict_revision_inner(work_db, publisher, pr_checker, candidate, probe, attempt, options)
        .await
        .has_fix_vehicle()
}

/// Queue-eviction counterpart of [`spawn_conflict_revision_after_ladder`],
/// preserving the colliding queued PR number when Trunk's bot comment named
/// one.
pub(crate) async fn spawn_conflict_revision_for_queue_eviction(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    attempt: &crate::work::ConflictResolution,
    options: ConflictRevisionSpawnOptions<'_>,
) -> ConflictSpawn {
    spawn_conflict_revision_inner(work_db, publisher, pr_checker, candidate, probe, attempt, options).await
}

/// How an attempt to create a conflict revision ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConflictSpawn {
    /// A dedicated conflict-only revision was created and stamped on the attempt.
    Spawned,
    /// An existing pending or running revision on the same PR absorbed the
    /// conflict resolution; its id was stamped on the attempt.
    Absorbed { revision_task_id: String },
    /// Nothing was created and nothing was refused: the attempt is gone or
    /// finished, or a live conflict revision already covers the PR.
    Deferred,
    /// Creation failed for a reason that can clear on its own (a database
    /// error, a failed PR-state probe). The attempt was abandoned with
    /// [`crate::work::REVISION_CREATE_TRANSIENT_REASON`].
    Transient,
    /// The revision gate refused durably (no PR, merged, closed, or the
    /// chain root is gone). Retrying cannot help; the attempt was abandoned
    /// with [`crate::work::REVISION_CREATE_FAILED_REASON`].
    Refused(String),
}

impl ConflictSpawn {
    fn has_fix_vehicle(&self) -> bool {
        matches!(self, Self::Spawned | Self::Absorbed { .. })
    }
}

/// Whether `create_revision` failed because the parent can never take a
/// revision (as opposed to a failure that a later attempt can get past).
fn is_durable_create_refusal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<crate::work::RevisionGateError>().is_some()
        || err.chain().any(|cause| cause.to_string().starts_with("unknown task:"))
}

async fn spawn_conflict_revision_inner(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    attempt: &crate::work::ConflictResolution,
    options: ConflictRevisionSpawnOptions<'_>,
) -> ConflictSpawn {
    let Ok(Some(attempt)) = work_db.get_conflict_resolution(&attempt.id) else {
        return ConflictSpawn::Deferred;
    };
    if !matches!(attempt.status.as_str(), "pending" | "running") {
        return ConflictSpawn::Deferred;
    }
    let outcome =
        maybe_spawn_conflict_revision(work_db, publisher, pr_checker, candidate, probe, &attempt, options).await;
    if outcome.has_fix_vehicle()
        && blocking_signal::unblock_for_revision(work_db, SignalKind::MergeConflict, candidate, &attempt.id)
    {
        publisher
            .publish_work_item_changed(
                &candidate.product_id,
                &candidate.work_item_id,
                "conflict_revision_in_flight",
            )
            .await;
    }
    outcome
}

/// Create the engine-triggered revision that delivers the conflict fix and
/// stamp the trigger-ledger row's `revision_task_id` back-pointer (design
/// Q1/Q2/Q5).
///
/// `attempt` is the just-inserted, live (`pending`) `conflict_resolutions`
/// row. On success the reconcile loop picks up the new `kind=revision` task
/// and dispatches a `revision_implementation` execution into the chain
/// root's warm workspace. On failure — almost always the create-time gate
/// (`assert_parent_revisable`, R4) refusing a parent whose PR has since
/// merged/closed, occasionally a transient `gh` probe error — the ledger
/// row is marked `abandoned` so it never strands as a `pending` attempt
/// with no fix vehicle (which the dormant backfill/rescue paths would
/// otherwise try to dispatch). The parent stays `blocked: merge_conflict`;
/// the poller's merged/closed handling reconciles it on a later sweep.
///
/// Returns [`ConflictSpawn::Spawned`] when the revision was successfully
/// created and `revision_task_id` was stamped; any other outcome means no
/// revision exists, and a failed create abandoned the attempt with a
/// transient or durable reason. The caller uses this to decide whether to flip the parent
/// back to `in_review` or leave it `blocked: merge_conflict`.
///
/// `use_small_agent_profile` selects rung 2 — a bounded residue rung 1
/// left behind gets `effort_level = trivial` (the escalation ladder's small,
/// cheap, focused-agent profile) instead of the default effort resolution.
/// `trivial` — not `small` — is deliberate: `default_revision_effort_level`
/// already resolves an un-overridden task/chore-rooted revision (rung 3's
/// fallback) to `small`, so pinning rung 2 to `small` would dispatch
/// byte-identical model/effort knobs to rung 3 for the dominant case,
/// defeating the "cheap, bounded-scope agent" goal. `trivial` still floors
/// to the Sonnet model (never Haiku — issue #746) but resolves to
/// `claude --effort low` instead of rung 3's `medium`, so rung 2 is a real,
/// observably cheaper dispatch rather than a telemetry-only distinction.
/// The attempt is stamped `resolved_by_rung = 2` up front so a later
/// default-to-rung-3 stamp is a no-op. `false` preserves today's behaviour
/// (the full-worker rung 3 path) unchanged.
fn format_mid_run_conflict_notice(
    work_db: &WorkDb,
    absorbing_revision_id: &str,
    attempt: &crate::work::ConflictResolution,
) -> String {
    let base_branch = if attempt.base_branch.trim().is_empty() {
        "main"
    } else {
        attempt.base_branch.trim()
    };
    let files = work_db
        .revision_conflicting_files(absorbing_revision_id)
        .unwrap_or_default();
    let files = if files.is_empty() {
        "The engine has no conflicting-file list; obtain it from the rebase.".to_owned()
    } else {
        format!("Previously diagnosed conflicting files: {}.", files.join(", "))
    };
    let pr_flag = if attempt.pr_number > 0 {
        format!("--pr {}", attempt.pr_number)
    } else {
        "--pr <bound-pr-number>".to_owned()
    };
    format!(
        "[merge-conflict] This PR now conflicts with `{base_branch}`, and this revision absorbs resolving \
         that conflict (no separate conflict-only revision will run). {files} Before pushing or declaring \
         done, rebase onto `{base_branch}` via `\"$CUBE_BIN\" workspace local-rebase {pr_flag} --json`, \
         resolve every conflicted commit from the base upward (integrating both sides), re-run validation, \
         push with `\"$CUBE_BIN\" pr update`, and verify GitHub reports `MERGEABLE`. Delivery will fail if \
         the pushed head still conflicts."
    )
}

fn absorption_enabled(flags: Option<&boss_feature_flags::FeatureFlagsStore>) -> bool {
    flags.is_none_or(|flags| flags.is_enabled(boss_feature_flags::CONFLICT_ABSORB_INTO_PENDING_REVISION_FLAG))
}

async fn maybe_spawn_conflict_revision(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    attempt: &crate::work::ConflictResolution,
    options: ConflictRevisionSpawnOptions<'_>,
) -> ConflictSpawn {
    let ConflictRevisionSpawnOptions {
        use_small_agent_profile,
        colliding_pr,
        live_worker_notifier,
        feature_flags,
    } = options;
    let tier = if use_small_agent_profile {
        "small_agent"
    } else {
        "full_agent"
    };
    if work_db
        .has_live_conflict_revision_for_pr(&candidate.pr_url)
        .unwrap_or(true)
    {
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            attempt_id = %attempt.id,
            "conflict_watch: a conflict revision for this PR is still running or queued; \
             not spawning another",
        );
        conflict_ladder::record_tier(
            work_db,
            attempt,
            tier,
            "deferred",
            "a conflict revision is already live, or its absence could not be verified",
        );
        return ConflictSpawn::Deferred;
    }
    match if absorption_enabled(feature_flags) {
        work_db.absorbable_revision_for_work_item(&candidate.work_item_id)
    } else {
        Ok(None)
    } {
        Ok(Some(absorbing_revision_id)) => {
            match work_db.set_conflict_resolution_revision_task_id(&attempt.id, &absorbing_revision_id) {
                Ok(Some(_)) => {
                    // Pending absorbing revisions receive `revision_conflict_notice`
                    // at dispatch prompt composition. If a writer is already running
                    // (`claimed`/`running`/`waiting_human`), deliver a non-interrupting
                    // mid-run `[merge-conflict]` notice through the live-worker probe
                    // channel so the worker can rebase before declaring delivery. If
                    // the worker still finishes without resolving the conflict, the
                    // completion gate (`conflict_delivery_gate.rs`) fails the
                    // execution and a dedicated conflict revision takes over on the
                    // next sweep.
                    if let Some(notifier) = live_worker_notifier
                        && let Ok(Some(running_exec_id)) = work_db.live_writer_execution_id(&absorbing_revision_id)
                    {
                        let notice = format_mid_run_conflict_notice(work_db, &absorbing_revision_id, attempt);
                        notifier.notify_live_worker(&running_exec_id, notice).await;
                    }
                    conflict_ladder::record_tier(
                        work_db,
                        attempt,
                        tier,
                        "deferred",
                        &format!("existing revision {absorbing_revision_id} on this PR absorbs conflict resolution"),
                    );
                    tracing::info!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        attempt_id = %attempt.id,
                        absorbing_revision_id = %absorbing_revision_id,
                        "conflict_watch: existing pending/running revision on PR absorbs merge conflict; \
                         not spawning a separate conflict revision",
                    );
                    return ConflictSpawn::Absorbed {
                        revision_task_id: absorbing_revision_id,
                    };
                }
                Ok(None) => {
                    tracing::warn!(
                        attempt_id = %attempt.id,
                        revision_task_id = %absorbing_revision_id,
                        "conflict_watch: attempt row vanished or became terminal before absorbing \
                         revision_task_id could be stamped",
                    );
                    conflict_ladder::record_tier(
                        work_db,
                        attempt,
                        tier,
                        "deferred",
                        &format!("attempt vanished before absorbing revision {absorbing_revision_id} could be linked"),
                    );
                    return ConflictSpawn::Deferred;
                }
                Err(err) => {
                    tracing::warn!(
                        attempt_id = %attempt.id,
                        revision_task_id = %absorbing_revision_id,
                        ?err,
                        "conflict_watch: failed to stamp absorbing revision_task_id",
                    );
                    conflict_ladder::record_tier(
                        work_db,
                        attempt,
                        tier,
                        "deferred",
                        &format!("failed to stamp absorbing revision {absorbing_revision_id}: {err}"),
                    );
                    return ConflictSpawn::Transient;
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                attempt_id = %attempt.id,
                ?err,
                "conflict_watch: failed to check for an absorbable revision; falling through to spawn",
            );
        }
    }
    let base_branch = probe
        .base_ref_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    // Short, one-line card title (design Q3 / R5): generated from the base
    // branch, never the diagnosis body. The long worker directive
    // (diagnosis tables, step-by-step rebase recipe) is injected at
    // dispatch by `compose_revision_directive`, keyed off `created_via`
    // (Phase 2). It is already scoped to "resolve only these conflicted
    // hunks" (`compose_conflict_resolution_fragment`), so rung 2 reuses it
    // unchanged — the small-agent profile only changes the effort/model
    // knob, not the prompt.
    let description = match colliding_pr {
        Some(pr) => format!("Resolve merge conflict against {base_branch} (conflicted with queued PR #{pr})"),
        None => format!("Resolve merge conflict against {base_branch}"),
    };
    let created_via = format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", attempt.id);

    let trigger = boss_protocol::CreationTrigger::MergeConflict {
        pr: crate::work::trigger_pull_request(&candidate.pr_url),
        conflict_attempt_id: attempt.id.clone(),
    };
    let revision = match work_db.create_revision_for_trigger(
        CreateRevisionInput::builder()
            .parent_task_id(candidate.work_item_id.clone())
            .description(description)
            .created_via(created_via)
            .maybe_effort_level(use_small_agent_profile.then_some(EffortLevel::Trivial))
            // A rebase against a known base branch is a described diff, not a
            // diagnosis — pin `standard` rather than inheriting the chain
            // root's mode (a merge conflict on an investigation's PR is not
            // itself investigation-shaped).
            .reasoning(ReasoningMode::Standard)
            .build(),
        pr_checker,
        trigger,
    ) {
        Ok(rev) => rev,
        Err(err) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                attempt_id = %attempt.id,
                error = %format!("{err:#}"),
                "conflict_watch: create_revision failed (parent likely no longer revisable); abandoning attempt",
            );
            conflict_ladder::record_tier(
                work_db,
                attempt,
                tier,
                "spawn_failed",
                &format!("create revision: {err:#}"),
            );
            let durable = is_durable_create_refusal(&err);
            let reason_prefix = if durable {
                crate::work::REVISION_CREATE_FAILED_REASON
            } else {
                crate::work::REVISION_CREATE_TRANSIENT_REASON
            };
            if let Err(abandon_err) =
                work_db.mark_conflict_resolution_abandoned(&attempt.id, &format!("{reason_prefix}: {err:#}"))
            {
                tracing::warn!(
                    attempt_id = %attempt.id,
                    ?abandon_err,
                    "conflict_watch: failed to abandon attempt after create_revision failure",
                );
            }
            return if durable {
                ConflictSpawn::Refused(format!("{err:#}"))
            } else {
                ConflictSpawn::Transient
            };
        }
    };

    conflict_ladder::record_tier(
        work_db,
        attempt,
        tier,
        "spawned",
        if use_small_agent_profile {
            "one residual file qualifies for the small agent"
        } else {
            "residue is unbounded or mechanical rungs were unavailable"
        },
    );
    // Stamp the reverse link. This is the idempotency latch (repeat probes
    // at the same base sha find it set and skip) and the marker that tells
    // the dormant backfill/rescue paths to leave this row alone.
    match work_db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id) {
        Ok(Some(_)) => {}
        Ok(None) => {
            tracing::warn!(
                attempt_id = %attempt.id,
                revision_task_id = %revision.id,
                "conflict_watch: attempt row vanished before revision_task_id could be stamped",
            );
        }
        Err(err) => {
            tracing::warn!(
                attempt_id = %attempt.id,
                revision_task_id = %revision.id,
                ?err,
                "conflict_watch: failed to stamp revision_task_id; revision will still run",
            );
        }
    }

    // Rung 2: stamp the rung before the revision has actually run, so
    // `mark_conflict_resolution_succeeded`'s default-to-rung-3 `COALESCE`
    // preserves this instead of overwriting it later.
    if use_small_agent_profile
        && let Err(err) =
            work_db.stamp_conflict_resolution_rung(&attempt.id, conflict_ladder::RUNG_SMALL_RESOLUTION_AGENT)
    {
        tracing::warn!(
            attempt_id = %attempt.id,
            ?err,
            "conflict_watch: failed to stamp rung-2 small-agent profile on attempt",
        );
    }

    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr_url = %candidate.pr_url,
        attempt_id = %attempt.id,
        use_small_agent_profile,
        revision_task_id = %revision.id,
        "conflict_watch: spawned engine-triggered revision for merge conflict",
    );

    // Nudge the scheduler so the reconcile loop dispatches the revision's
    // `revision_implementation` execution promptly rather than waiting for
    // the next opportunistic kick.
    publisher.kick_scheduler();
    ConflictSpawn::Spawned
}

/// Symmetric resolution path: retire the active `conflict_resolutions`
/// attempt when the probe says the PR is mergeable again. Returns `true`
/// on any transition (task or attempt row updated).
///
/// **Post-revision-unification:** the parent task may be in either
/// `blocked: merge_conflict` (no-fix-vehicle terminal) OR `in_review`
/// (revision was in flight). Both cases are handled:
///
/// - `blocked: merge_conflict` → flip to `in_review`, retire attempt,
///   publish `merge_conflict_resolved` work-item event (classic path).
/// - `in_review` (parent never left Review) → skip the task flip, clear
///   the `merge_conflict` signal from `task_blocked_signals`, retire
///   attempt, publish `ConflictResolutionSucceeded` typed event. No
///   `merge_conflict_resolved` work-item event (the parent didn't
///   change status).
///
/// The WHERE guard on the strict clear path still protects rows a human
/// moved elsewhere — only engine-owned `blocked: merge_conflict` rows
/// or rows with an active `merge_conflict` signal are touched.
pub async fn on_resolved(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: Option<&dyn CubeClient>,
    candidate: &PendingMergeCheck,
    labels: &[String],
    raw_mergeable: &str,
    raw_merge_state_status: &str,
) -> bool {
    // Phase 6 #18 / Q7: opt-out is symmetric — an opted-out product's
    // retire path is also a no-op so the engine doesn't undo a manual
    // intervention on a row it has stopped auto-managing.
    if auto_pr_maintenance_disabled(work_db, candidate, labels) {
        return false;
    }
    crate::conflict_ladder::clear_lockfile_regeneration_failed_attention(work_db, &candidate.work_item_id);
    if let Err(err) = work_db.resolve_external_tracker_attention(
        &candidate.work_item_id,
        crate::work::CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
    ) {
        tracing::warn!(
            ?err,
            "conflict_watch: could not clear stopped-remediation attention for clean PR"
        );
    }
    // The shared retirement transaction picks the attempt to retire: the
    // live one, or a workspace-failed one that no revision could be
    // prepared for and that a mergeable PR makes moot.
    let result = match work_db.clear_resolved_pr_signal(&candidate.work_item_id, &candidate.pr_url, false) {
        Ok(ClearResolvedSignal::Applied(result)) => *result,
        Ok(ClearResolvedSignal::QueueSideUnresolved { .. } | ClearResolvedSignal::Nothing) => return false,
        Err(err) => {
            tracing::warn!(
                ?err,
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                "conflict_watch: signal retirement failed"
            );
            return false;
        }
    };
    let attempt_id = result.conflict_attempt.as_ref().map(|attempt| attempt.id.clone());
    let task_transitioned = result.task_transitioned;
    crate::ci_watch::apply_retired_signal(work_db, publisher, cube_client, candidate, result).await;
    tracing::info!(
        work_item_id = %candidate.work_item_id,
        pr_url = %candidate.pr_url,
        attempt_id = attempt_id.as_deref(),
        task_transitioned,
        raw_mergeable,
        raw_merge_state_status,
        "conflict_watch: PR mergeable again; retire path ran"
    );
    true
}

/// How long a reported conflict waits for GitHub to read the PR as
/// conflicting too. It usually does within a minute, and the ladder that
/// reading starts can resolve the conflict without an agent.
/// The report time it is measured from is GitHub's event time on the dequeue
/// path and the engine's local time elsewhere.
const GITHUB_AGREEMENT_SECS: i64 = 120;

const MAINTENANCE_OFF_REASON: &str = "automatic PR maintenance is turned off for this PR. \
     Turn it on before you retry, or resolve the conflict on the branch";

/// What says that a PR conflicts.
pub enum ConflictSignal<'a> {
    /// GitHub reads the PR as conflicting with its base branch.
    Mergeability { remediation: ConflictRemediationMode<'a> },
    /// A merge queue or a refused merge. GitHub may still read the PR as
    /// mergeable, so its reading is not consulted.
    Verdict {
        source: ConflictSource,
        /// The queued PR it conflicts with, when the queue named one.
        colliding_pr: Option<u64>,
    },
}

/// What [`resolve_conflict`] did.
#[derive(Debug)]
pub enum ConflictStart {
    /// The ladder ran. `changed` is true when the card changed or an attempt
    /// was opened.
    Ladder {
        changed: bool,
    },
    Verdict(QueueConflictHandoff),
}

impl ConflictStart {
    pub fn changed(&self) -> bool {
        match self {
            Self::Ladder { changed } => *changed,
            Self::Verdict(handoff) => matches!(handoff, QueueConflictHandoff::RevisionSpawned),
        }
    }

    /// The hand-off as a merge queue's caller reads it.
    pub fn into_handoff(self) -> QueueConflictHandoff {
        match self {
            Self::Verdict(handoff) => handoff,
            Self::Ladder { changed: true } => QueueConflictHandoff::RevisionSpawned,
            Self::Ladder { changed: false } => QueueConflictHandoff::AlreadyInFlight,
        }
    }
}

/// Make sure that one resolution is running for the conflict on `candidate`.
/// Safe to call again for the same conflict: a resolution that is running or
/// queued is never duplicated.
pub async fn resolve_conflict(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    signal: ConflictSignal<'_>,
) -> ConflictStart {
    resolve_conflict_with_notifier(work_db, publisher, pr_checker, candidate, probe, signal, ConflictRevisionSpawnOptions { use_small_agent_profile: false, colliding_pr: None, live_worker_notifier: None, feature_flags: None }).await
}

pub(crate) async fn resolve_conflict_with_notifier(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    signal: ConflictSignal<'_>,
    options: ConflictRevisionSpawnOptions<'_>,
) -> ConflictStart {
    let live_worker_notifier = options.live_worker_notifier;
    let feature_flags = options.feature_flags;
    match signal {
        ConflictSignal::Mergeability { remediation } => {
            explain_disabled_maintenance(work_db, publisher, pr_checker, candidate, probe).await;
            let changed =
                on_conflict_detected_with_options(work_db, publisher, pr_checker, candidate, probe, ConflictDetectOptions { remediation, live_worker_notifier, feature_flags }).await;
            ConflictStart::Ladder { changed }
        }
        ConflictSignal::Verdict { source, colliding_pr } => {
            let handoff =
                on_queue_conflict_eviction_with_notifier(work_db, publisher, pr_checker, candidate, probe, ConflictRevisionSpawnOptions { colliding_pr, ..options }).await;
            tracing::info!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                %source,
                ?handoff,
                "conflict_watch: conflict resolution requested",
            );
            ConflictStart::Verdict(handoff)
        }
    }
}

/// Start the resolution owed to the merge request on `candidate`.
///
/// Returns true while the request must not be retried: a conflict was
/// reported on this head and nothing has resolved it yet.
pub async fn resume_owed_resolution(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) -> bool {
    let owed = match work_db.owed_merge_conflict_fix(&candidate.work_item_id) {
        Ok(Some(owed)) => owed,
        Ok(None) => return false,
        Err(err) => {
            tracing::warn!(
                ?err,
                work_item_id = %candidate.work_item_id,
                "conflict_watch: could not read the conflict fix owed to a merge request",
            );
            // Merging a head that may conflict is the one wrong answer.
            return true;
        }
    };
    let PrLifecycleState::Open(open) = &probe.state else {
        return false;
    };
    if branch_moved(&owed, probe) {
        // The report was about an older head. This sweep stores the new one,
        // which settles the owed fix.
        return false;
    }
    if owed.declined_reason.is_some()
        || owed.stopped_attempt_reason.is_some()
        || work_db.is_parked_or_assume_not(&candidate.work_item_id, "owed conflict resolution")
    {
        return true;
    }
    if open.mergeability == OpenPrMergeability::Conflict {
        // GitHub agrees, so this sweep runs the ladder.
        return true;
    }
    if boss_engine_utils::epoch_time::now_epoch_secs() < owed.observed_at + GITHUB_AGREEMENT_SECS {
        return true;
    }
    if repeated_declared_blocker_holds(work_db, candidate, probe) {
        decline(
            work_db,
            publisher,
            candidate,
            probe,
            crate::work::REPEATED_DECLARED_BLOCKER_REASON,
        )
        .await;
        return true;
    }
    let source = ConflictSource::ALL
        .iter()
        .copied()
        .find(|source| source.as_str() == owed.source)
        .unwrap_or(ConflictSource::MergeQueueRejection);
    let start = resolve_conflict(
        work_db,
        publisher,
        &StaticPrStateChecker(PrOpenState::Open),
        candidate,
        probe,
        ConflictSignal::Verdict {
            source,
            colliding_pr: None,
        },
    )
    .await;
    match start.into_handoff() {
        // A retryable failure is tried again on the next sweep. The hand-off
        // gives up with a reason after a fixed number of them.
        QueueConflictHandoff::RevisionSpawned
        | QueueConflictHandoff::AlreadyInFlight
        | QueueConflictHandoff::RetryableFailure { .. } => {}
        QueueConflictHandoff::NotStarted { reason } => decline(work_db, publisher, candidate, probe, &reason).await,
    }
    true
}

fn branch_moved(owed: &OwedConflictFix, probe: &PrLifecycleProbe) -> bool {
    matches!(
        (owed.head_sha.as_deref(), probe.head_ref_oid.as_deref()),
        (Some(reported), Some(current)) if reported != current
    )
}

/// The ladder leaves a PR alone when automatic maintenance is off for it.
/// Someone who asked to merge that PR has to hear why nothing is happening.
async fn explain_disabled_maintenance(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    pr_checker: &dyn PrStateChecker,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
) {
    if !auto_pr_maintenance_disabled(work_db, candidate, &probe.labels)
        || work_db.is_parked_or_assume_not(&candidate.work_item_id, "explain disabled conflict maintenance")
    {
        return;
    }
    match work_db.owed_merge_conflict_fix(&candidate.work_item_id) {
        Ok(Some(owed)) if owed.declined_reason.is_some() => return,
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "conflict_watch: could not read the owed conflict fix");
            return;
        }
    }
    let report = ConflictReport {
        source: ConflictSource::MergeabilityPoll,
        work_item_id: &candidate.work_item_id,
        pr_url: &candidate.pr_url,
        base_branch: probe.base_ref_name.as_deref(),
        head_sha: probe.head_ref_oid.as_deref(),
    };
    if let Err(err) = report_conflict(work_db, &report) {
        tracing::warn!(?err, work_item_id = %candidate.work_item_id, "conflict_watch: could not record a conflict on a merge request");
        return;
    }
    // Acting on the report is what produces the reason.
    if let QueueConflictHandoff::NotStarted { reason } =
        on_queue_conflict_eviction(work_db, publisher, pr_checker, candidate, probe, None).await
    {
        decline(work_db, publisher, candidate, probe, &reason).await;
    }
}

/// Tell the person why the engine cannot resolve the conflict. The merge
/// request stays, so a fixed branch merges without another click.
async fn decline(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    reason: &str,
) {
    // The card offers to retry. With maintenance off a retry alone is refused
    // again, so the reason has to say what comes first.
    let reason = if auto_pr_maintenance_disabled(work_db, candidate, &probe.labels) {
        MAINTENANCE_OFF_REASON
    } else {
        reason
    };
    match work_db.decline_owed_merge_conflict_fix(&candidate.work_item_id, reason) {
        Ok(true) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                reason,
                "conflict_watch: the engine cannot resolve the conflict on a requested merge",
            );
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "merge_conflict_unresolvable",
                )
                .await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(?err, work_item_id = %candidate.work_item_id, "conflict_watch: could not record why a conflict was not resolved");
        }
    }
}

mod queue_eviction;
pub(crate) use queue_eviction::{on_queue_conflict_eviction, on_queue_conflict_eviction_with_notifier};

#[cfg(test)]
mod tests;

/// Narrow fixture access for the independent reconciliation behavior suite.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use crate::merge_poller::PrLifecycleProbe;
    use crate::work::{PendingMergeCheck, WorkDb};

    pub use super::queue_eviction::on_queue_conflict_eviction;

    pub fn retire_moot_conflict_revisions(db: &WorkDb, candidate: &PendingMergeCheck, labels: &[String]) -> usize {
        super::retire_moot_conflict_revisions(db, candidate, labels)
    }

    pub fn merge_requested(
        db: &WorkDb,
        candidate: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
    ) -> Option<&'static str> {
        crate::conflict_deferral::merge_requested(db, candidate, probe)
    }
}
