//! Skip-the-queue dispatch of one named `ready` execution: the claim, the
//! spawn, and the two explicit start gestures built on them.
//!
//! `bossctl agents launch` and a card moved to Doing are the same request:
//! start this item now. Both create or reuse the item's execution through
//! the work database and hand the execution to forced-dispatch admission,
//! which bypasses the focus set and the interactive concurrency cap and
//! grows the execution's home pool up to its hard cap. They differ in what
//! they wait for and in what they admit past a dispatch pause:
//!
//! - [`ExecutionCoordinator::force_dispatch`] awaits the spawn, so the CLI
//!   learns whether the worker started. It names
//!   [`DispatchAdmission::OperatorForced`], which overrides any pause.
//! - [`ExecutionCoordinator::launch_from_board_move`] answers once the worker
//!   slot and durable execution claim are held and launch intent is persisted.
//!   It runs the same spawn in the background. The frontend
//!   connection handles one client's requests in order, so a board gesture
//!   that awaited a cube lease would stall every request the app sent behind
//!   it. It never overrides a pause the owner has not confirmed: a paused
//!   engine refuses the gesture with the pause's reason.
//!   A pool at its hard cap queues the gesture instead of refusing it: the
//!   execution waits `ready`, marked as an explicit start, for the first
//!   slot that frees.
use boss_engine_storage_values::dispatch_pause::exempts_work;
use boss_protocol::{DispatchAdmissionEntryPoint, RequestExecutionInput};

use super::lease_limiter::LeaseAttemptGuard;
use super::scheduler::DrainDispatchClaim;
use super::*;
use crate::dispatch_inflight::DispatchReservation;

/// Maximum time an accepted board launch waits in the background for transient
/// boot-time gates (startup recovery, local capability discovery) to clear.
const BOARD_LAUNCH_STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Why a forced dispatch could not claim a worker for a `ready` execution.
///
/// Carried in the `anyhow` chain. `Display` is the sentence `bossctl agents
/// launch` prints; [`Self::plain_reason`] is the same refusal for a card on
/// the board, without execution ids.
#[derive(Debug)]
pub enum ForcedDispatchRefusal {
    /// Another dispatch holds an incompatible reservation for this item.
    ReservationConflict { execution_id: String },
    /// The drain already owns the durable claim; this launch lost the race.
    AlreadyStarting,
    /// The execution changed state before the durable claim could be taken.
    ClaimRejected { execution_id: String },
    /// A startup preflight is still blocking local dispatch.
    DispatchUnavailable(String),
    /// A dispatch pause the caller's admission does not override.
    Paused {
        /// Operator-facing sentence naming the pause's origin, scope and reason.
        detail: String,
        /// The reason the pause was raised with.
        reason: String,
    },
    /// The per-repo bound on concurrent cube workspace leases is reached.
    RepoLeaseBound {
        bound: usize,
        repo: String,
        execution_id: String,
    },
    /// Every slot of the execution's home pool is busy and the pool cannot grow.
    PoolAtHardCap {
        pool: &'static str,
        hard_cap: usize,
        execution_id: String,
    },
}

impl ForcedDispatchRefusal {
    /// The refusal as a clause for someone looking at the board.
    pub fn plain_reason(&self) -> String {
        match self {
            Self::ReservationConflict { .. } => {
                "another worker is being set up for this item; try again when setup finishes".to_owned()
            }
            Self::AlreadyStarting => "a worker is already being started for this item".to_owned(),
            Self::ClaimRejected { .. } => {
                "the item is no longer ready to start; try again after its dependencies clear".to_owned()
            }
            Self::DispatchUnavailable(reason) => format!("the engine cannot start workers yet ({reason})"),
            Self::Paused { reason, .. } => format!("dispatch is paused ({reason})"),
            Self::RepoLeaseBound { bound, .. } => {
                format!("{bound} workspaces are already being set up for its repository; try again in a moment")
            }
            Self::PoolAtHardCap { pool, hard_cap, .. } => {
                format!("all {hard_cap} {pool} worker slots are in use; try again when one finishes")
            }
        }
    }
}

impl std::fmt::Display for ForcedDispatchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReservationConflict { execution_id } => write!(
                f,
                "execution {execution_id} (or another execution for its work item) is already being dispatched — cannot force-dispatch"
            ),
            Self::AlreadyStarting => f.write_str("a worker is already being started for this item"),
            Self::ClaimRejected { execution_id } => {
                write!(f, "execution {execution_id} could not be claimed for dispatch")
            }
            Self::DispatchUnavailable(reason) => write!(f, "local dispatch is unavailable: {reason}"),
            Self::Paused { detail, .. } => f.write_str(detail),
            Self::RepoLeaseBound {
                bound,
                repo,
                execution_id,
            } => write!(
                f,
                "{bound} cube workspace leases are already in flight for {repo}; \
                 cannot force-dispatch {execution_id} until one finishes"
            ),
            Self::PoolAtHardCap {
                pool,
                hard_cap,
                execution_id,
            } => f.write_str(&boss_protocol::pool_hard_cap_refusal_message(
                pool,
                *hard_cap,
                execution_id,
            )),
        }
    }
}

impl std::error::Error for ForcedDispatchRefusal {}

fn is_pool_at_hard_cap(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<ForcedDispatchRefusal>(),
        Some(ForcedDispatchRefusal::PoolAtHardCap { .. })
    )
}

/// A claimed execution holding everything a forced dispatch takes before it
/// spawns: the in-flight reservation and a worker slot. CLI launches also hold
/// the per-repo lease permit; board launches wait for it after admission.
/// Dropping this claim releases the permit and the reservation; the slot is
/// returned by [`ExecutionCoordinator::finish_forced_dispatch`].
struct ForcedDispatchClaim {
    execution: WorkExecution,
    worker_id: String,
    // Declared so the permit is released before the reservation.
    lease_attempt: Option<LeaseAttemptGuard>,
    _reservation: DispatchReservation,
}

/// Whether forced-dispatch admission takes the per-repo cube lease permit
/// synchronously or defers it to the background spawn tail.
enum RepoPermitTiming {
    AcquireNow,
    DeferToSpawn,
}

/// Outcome of the spawn half of a forced dispatch.
enum ForcedDispatchFinish {
    Spawned(String),
    CancelledBeforeSpawn { status: ExecutionStatus },
}

/// Owns a board launch's rollback plan until spawn is detached or admission
/// is refused. Drop restores a claimed row or cancels a new unclaimed row,
/// so a panic or dropped future between preparation and the detached spawn
/// cannot leave the row stranded.
struct BoardClaimGuard {
    work_db: Arc<WorkDb>,
    execution_id: String,
    rollback: Option<crate::work::BoardExecutionRollback>,
    armed: bool,
}

impl BoardClaimGuard {
    fn armed(work_db: Arc<WorkDb>, execution_id: String, rollback: crate::work::BoardExecutionRollback) -> Self {
        Self {
            work_db,
            execution_id,
            rollback: Some(rollback),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn rollback_now(&mut self, cancel_reason: &str) {
        if !self.armed {
            return;
        }
        let Some(rollback) = self.rollback.clone() else {
            self.armed = false;
            return;
        };
        match self
            .work_db
            .rollback_board_execution(&self.execution_id, rollback, cancel_reason)
        {
            Ok(_) => self.armed = false,
            Err(err) => tracing::warn!(
                execution_id = %self.execution_id,
                ?err,
                "failed to roll back refused board execution"
            ),
        }
    }
}

impl Drop for BoardClaimGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(rollback) = self.rollback.take() else {
            return;
        };
        if let Err(err) =
            self.work_db
                .rollback_board_execution(&self.execution_id, rollback, "board launch dropped before spawn")
        {
            tracing::warn!(
                execution_id = %self.execution_id,
                ?err,
                "failed to roll back board execution on drop"
            );
        }
    }
}

/// What a card moved to Doing did.
#[derive(Debug)]
pub struct BoardLaunchOutcome {
    /// The execution the request settled on.
    pub execution: WorkExecution,
    /// Whether this request claimed a worker for it. `false` when the item
    /// already had a worker, or one being started, and nothing was launched.
    pub launched: bool,
    /// Whether the start is queued for the next free worker slot because the
    /// execution's pool was at its hard cap.
    pub queued: bool,
}

impl ExecutionCoordinator {
    fn record_live_board_launch(&self, mut input: RequestExecutionInput, execution_id: &str) {
        input.force = true;
        let work_item_id = input.work_item_id.clone();
        if let Err(err) = self.work_db.commit_board_launch(input, execution_id) {
            tracing::warn!(%work_item_id, ?err, "failed to record launch intent for an active worker");
        }
    }

    /// Hold a dispatch at the handoff boundary in integration fixtures.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reserve_board_dispatch_for_test(&self, execution: &WorkExecution) -> DispatchReservation {
        self.inflight_dispatches
            .try_reserve(execution, &self.work_db)
            .expect("reserve fixture dispatch")
    }

    /// Skip-the-queue dispatch for `bossctl agents launch` and the
    /// spawn-capability breaker's half-open recovery probe
    /// (`spawn_health::maybe_admit_recovery_probe`). Looks the execution up
    /// directly, classifies which pool it belongs to exactly as
    /// `drain_ready_queue` does (via [`Self::pool_for_execution`]), claims a
    /// worker from THAT pool via `WorkerPool::claim_worker_force` (which
    /// grows the pool by one slot up to ITS OWN hard cap when every
    /// configured slot is busy), and runs the same `schedule_execution` path
    /// the auto-dispatcher uses. Returns the worker id we landed on so
    /// callers can echo it back to the human.
    ///
    /// "Force" bypasses the interactive-pool concurrency cap outright, and
    /// the dispatch pause only as far as the caller's [`DispatchAdmission`]
    /// allows — it is NOT a blanket pause bypass. `bossctl agents launch`
    /// passes [`DispatchAdmission::OperatorForced`] and does override the
    /// pause; the breaker's recovery canary passes
    /// [`DispatchAdmission::BreakerRecoveryProbe`], which
    /// [`Self::dispatch_hold_for`] admits only under a Breaker-origin pause
    /// and never for a `pr_review` row. Passing the admission down rather
    /// than assuming one is what stopped this function from being a hole in
    /// the pause. It never bypasses *pool
    /// correctness*: a `pr_review` still claims a `review-` worker id (so it
    /// resolves the pinned Opus reviewer policy via
    /// [`pool_dispatch_policy_for_worker_id`] and never counts against the
    /// interactive pool's `busy_count`), and an automation-sourced row still
    /// claims an `auto-worker-` id, exactly as the normal path would.
    ///
    /// When the execution's home pool has no free slot, force-dispatch grows
    /// THAT pool by one slot (bounded by its own hard cap) rather than
    /// falling back to a different pool — the same policy the main pool
    /// already used for `bossctl agents launch`, now applied uniformly so
    /// the forced worker always keeps its pool's dispatch policy.
    ///
    /// Errors when the execution is not in `ready` (already claimed by
    /// the auto-dispatcher in a race, terminal, or unknown), when the
    /// active pause does not admit `admission`, or when the target pool is
    /// already at its hard cap with no idle slot.
    /// On admission, `try_reserve` precedes the first `.await` (`claim_worker_force`);
    /// the operator-answer first poll of [`Self::launch_answered_work`] depends on it.
    pub async fn force_dispatch(self: &Arc<Self>, execution_id: &str, admission: DispatchAdmission) -> Result<String> {
        self.force_dispatch_with_overflow(execution_id, admission, false).await
    }

    /// Explicit launch only: overflow is not inherited by recovery or queued starts.
    pub async fn force_dispatch_with_overflow(
        self: &Arc<Self>,
        execution_id: &str,
        admission: DispatchAdmission,
        allow_overflow: bool,
    ) -> Result<String> {
        let claim = self
            .claim_forced_dispatch_for_cli(execution_id, admission, allow_overflow)
            .await?;
        match self.finish_forced_dispatch(claim, admission).await? {
            ForcedDispatchFinish::Spawned(worker_id) => Ok(worker_id),
            ForcedDispatchFinish::CancelledBeforeSpawn { status } => Err(anyhow!(
                "execution {execution_id} left claimed status ({status:?}) before spawn"
            )),
        }
    }

    /// Admit a CLI forced dispatch: enforce all preflight gates, verify the row
    /// is `ready`, acquire its durable claim, and synchronously acquire the
    /// per-repo lease permit, reservation, and worker slot.
    async fn claim_forced_dispatch_for_cli(
        self: &Arc<Self>,
        execution_id: &str,
        admission: DispatchAdmission,
        allow_overflow: bool,
    ) -> Result<ForcedDispatchClaim> {
        if let Some(reason) = self.dispatch_preflight_block_reason() {
            return Err(ForcedDispatchRefusal::DispatchUnavailable(reason).into());
        }
        let execution = self
            .work_db
            .get_execution(execution_id)
            .with_context(|| format!("failed to look up execution {execution_id}"))?;
        if execution.status != ExecutionStatus::Ready {
            return Err(anyhow!(
                "execution {execution_id} is in status {status:?}, not ready — cannot force-dispatch",
                status = execution.status,
            ));
        }
        // Refuse before claiming a slot, so a held force-dispatch never has
        // to hand a worker back. `schedule_execution` re-checks — it is the
        // chokepoint and owns the guarantee — but answering here keeps the
        // error the caller sees precise and costs nothing.
        if let Some(hold) = self.dispatch_hold_for(&execution, admission) {
            return Err(ForcedDispatchRefusal::Paused {
                detail: hold.to_string(),
                reason: hold.pause.reason.to_string(),
            }
            .into());
        }
        // Take the durable claim (and explicit-start stamp when operator-forced)
        // in one transaction before the reservation. If the claim is rejected
        // or the reservation fails, restore the prior stamp so a refused launch
        // never leaves a durable admission grant behind.
        let (claim_result, forced_stamp_snapshot) = if matches!(admission, DispatchAdmission::OperatorForced) {
            match self.work_db.claim_execution_for_forced_dispatch(&execution.id) {
                Ok((outcome, snapshot)) => (Ok(outcome), snapshot),
                Err(err) => (Err(err), None),
            }
        } else {
            (self.work_db.claim_execution_for_dispatch(&execution.id), None)
        };
        match claim_result {
            Ok(DispatchClaimOutcome::Won) => {}
            Ok(DispatchClaimOutcome::AlreadyHeld) => return Err(ForcedDispatchRefusal::AlreadyStarting.into()),
            Ok(DispatchClaimOutcome::Rejected) => {
                return Err(ForcedDispatchRefusal::ClaimRejected {
                    execution_id: execution_id.to_owned(),
                }
                .into());
            }
            Err(err) => {
                self.fail_execution_if_allocation_refused(&execution, &err).await;
                return Err(err);
            }
        }
        let mut durable_claim = DrainDispatchClaim::already_held(Arc::clone(&self.work_db), execution.id.clone());
        let claim = match self
            .reserve_and_claim_worker(execution, RepoPermitTiming::AcquireNow, allow_overflow)
            .await
        {
            Ok(claim) => {
                durable_claim.disarm();
                claim
            }
            Err(err) => {
                durable_claim.disarm();
                if let Some(snapshot) = forced_stamp_snapshot {
                    if let Err(unclaim_err) = self.work_db.release_forced_dispatch_claim(execution_id, &snapshot) {
                        tracing::warn!(
                            execution_id = %execution_id,
                            ?unclaim_err,
                            "forced dispatch failed to restore claim and explicit-start stamp",
                        );
                    }
                } else if let Err(unclaim_err) = self.work_db.release_dispatch_claim(execution_id) {
                    tracing::warn!(
                        execution_id = %execution_id,
                        ?unclaim_err,
                        "forced dispatch failed to release claim",
                    );
                }
                return Err(err);
            }
        };
        Ok(claim)
    }

    /// Admit an already-claimed board launch: refuse on a persistent runtime
    /// preflight block (such as unavailable tmux), verify the row is still
    /// `claimed`, check the pause gate, and take the in-flight reservation and
    /// worker slot. Transient startup waits and the per-repo lease permit are
    /// deferred to the detached spawn tail.
    ///
    /// The caller (`launch_from_board_move`) remains the single owner of the
    /// durable claim until the detached spawn takes over: it arms a
    /// [`BoardClaimGuard`] at preparation and disarms it once this method
    /// hands the claim to `finish_forced_dispatch`. This method does not arm
    /// a `DrainDispatchClaim`.
    async fn claim_forced_dispatch_for_board(
        self: &Arc<Self>,
        execution_id: &str,
        admission: DispatchAdmission,
    ) -> Result<ForcedDispatchClaim> {
        if let Some(reason) = self.runtime_dispatch_preflight_block_reason() {
            return Err(ForcedDispatchRefusal::DispatchUnavailable(reason).into());
        }
        let execution = self
            .work_db
            .get_execution(execution_id)
            .with_context(|| format!("failed to look up execution {execution_id}"))?;
        if execution.status != ExecutionStatus::Claimed {
            return Err(ForcedDispatchRefusal::ClaimRejected {
                execution_id: execution_id.to_owned(),
            }
            .into());
        }
        if let Some(hold) = self.dispatch_hold_for(&execution, admission) {
            return Err(ForcedDispatchRefusal::Paused {
                detail: hold.to_string(),
                reason: hold.pause.reason.to_string(),
            }
            .into());
        }
        self.reserve_and_claim_worker(execution, RepoPermitTiming::DeferToSpawn, false)
            .await
    }

    /// Shared admission tail once the execution's durable claim is held:
    /// reserve the work item in-flight, optionally acquire the per-repo lease
    /// permit, and claim a worker slot from the execution's home pool.
    async fn reserve_and_claim_worker(
        self: &Arc<Self>,
        execution: WorkExecution,
        repo_permit: RepoPermitTiming,
        allow_overflow: bool,
    ) -> Result<ForcedDispatchClaim> {
        let Some(reservation) = self.inflight_dispatches.try_reserve(&execution, &self.work_db) else {
            return Err(ForcedDispatchRefusal::ReservationConflict {
                execution_id: execution.id.clone(),
            }
            .into());
        };
        // A forced launch overrides the interactive cap, not the per-repo
        // lease bound: extra concurrent leases on one repo only queue on
        // cube's per-repo lock, so a forced launch during a lease storm
        // would add timeouts rather than start sooner. A spoke lease the
        // host has not answered is a retry of a stored command, not a new
        // cube lease, and must not occupy that bound.
        let lease_attempt = match repo_permit {
            RepoPermitTiming::DeferToSpawn => None,
            RepoPermitTiming::AcquireNow if self.spoke_lease_retry_skips_repo_bound(&execution) => None,
            RepoPermitTiming::AcquireNow => {
                let Some(guard) = self
                    .repo_lease_limiter
                    .try_begin(&execution.repo_remote_url, &execution.id)
                    .map(|guard| guard.with_kick(Arc::clone(self)))
                else {
                    return Err(ForcedDispatchRefusal::RepoLeaseBound {
                        bound: self.repo_lease_limiter_bound(),
                        repo: execution.repo_remote_url.clone(),
                        execution_id: execution.id.clone(),
                    }
                    .into());
                };
                Some(guard)
            }
        };
        let pool = self.pool_for_execution(&execution);
        let overflow = allow_overflow && self.attributed_pool_label(&execution) == "main";
        let worker_id = pool
            .claim_worker_force_with_overflow(&execution.id, execution.preferred_workspace_id.as_deref(), overflow)
            .await
            .ok_or_else(|| {
                if overflow {
                    anyhow!(
                        "main worker overflow limit ({}) reached; cannot launch {} until a slot is released",
                        boss_protocol::worker_identity::MAX_WORKER_OVERFLOW,
                        execution.id
                    )
                } else {
                    ForcedDispatchRefusal::PoolAtHardCap {
                        pool: self.attributed_pool_label(&execution),
                        hard_cap: pool.hard_cap(),
                        execution_id: execution.id.clone(),
                    }
                    .into()
                }
            })?;
        Ok(ForcedDispatchClaim {
            execution,
            worker_id,
            lease_attempt,
            _reservation: reservation,
        })
    }

    /// Returns `Ok(Some(status))` if `execution_id` is absent or no longer
    /// `claimed` (for example because the card was dragged back to Backlog
    /// while waiting). A database read failure is `Err`, not cancellation.
    fn execution_left_claimed_status(&self, execution_id: &str) -> Result<Option<ExecutionStatus>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(error) = self
            .forced_execution_lookup_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            return Err(anyhow!(error));
        }
        Ok(match self.work_db.find_execution(execution_id)? {
            Some(current) if current.status == ExecutionStatus::Claimed => None,
            Some(current) => Some(current.status),
            None => Some(ExecutionStatus::Cancelled),
        })
    }

    /// Hands the worker back and recovers the durable claim when a lookup
    /// fails. Disarms and reports cancellation only after the row is confirmed
    /// absent or no longer `claimed`.
    async fn abort_if_no_longer_claimed(
        self: &Arc<Self>,
        execution: &WorkExecution,
        worker_id: &str,
        spawn_claim: &mut DrainDispatchClaim,
    ) -> Result<Option<ForcedDispatchFinish>> {
        match self.execution_left_claimed_status(&execution.id) {
            Ok(None) => Ok(None),
            Ok(Some(status)) => {
                spawn_claim.disarm();
                self.pool_for_execution(execution)
                    .release_worker_if_execution(worker_id, &execution.id, execution.preferred_workspace_id.as_deref())
                    .await;
                Ok(Some(ForcedDispatchFinish::CancelledBeforeSpawn { status }))
            }
            Err(err) => {
                self.pool_for_execution(execution)
                    .release_worker_if_execution(worker_id, &execution.id, execution.preferred_workspace_id.as_deref())
                    .await;
                self.recover_failed_dispatch(execution, worker_id, &err).await;
                Err(err)
            }
        }
    }

    /// The spawn half of a forced dispatch: wait out any transient startup
    /// gates and deferred repo lease permit, then take the claimed execution to
    /// a running worker, or hand the slot back and record the failed start.
    async fn finish_forced_dispatch(
        self: &Arc<Self>,
        mut claim: ForcedDispatchClaim,
        admission: DispatchAdmission,
    ) -> Result<ForcedDispatchFinish> {
        let execution = &claim.execution;
        let worker_id = &claim.worker_id;
        let mut spawn_claim = DrainDispatchClaim::already_held(Arc::clone(&self.work_db), execution.id.clone());

        let startup_deadline = tokio::time::Instant::now() + BOARD_LAUNCH_STARTUP_WAIT_TIMEOUT;
        while self.transient_startup_preflight_block_reason().is_some() {
            if let Some(finish) = self
                .abort_if_no_longer_claimed(execution, worker_id, &mut spawn_claim)
                .await?
            {
                return Ok(finish);
            }
            if let Some(reason) = self.runtime_dispatch_preflight_block_reason() {
                let err: anyhow::Error = ForcedDispatchRefusal::DispatchUnavailable(reason).into();
                self.pool_for_execution(execution)
                    .release_worker_if_execution(worker_id, &execution.id, execution.preferred_workspace_id.as_deref())
                    .await;
                self.recover_failed_dispatch(execution, worker_id, &err).await;
                return Err(err);
            }
            if tokio::time::Instant::now() >= startup_deadline {
                let reason = self
                    .transient_startup_preflight_block_reason()
                    .unwrap_or_else(|| "startup preflight did not complete in time".to_owned());
                let err: anyhow::Error = ForcedDispatchRefusal::DispatchUnavailable(reason).into();
                self.pool_for_execution(execution)
                    .release_worker_if_execution(worker_id, &execution.id, execution.preferred_workspace_id.as_deref())
                    .await;
                self.recover_failed_dispatch(execution, worker_id, &err).await;
                return Err(err);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(finish) = self
            .abort_if_no_longer_claimed(execution, worker_id, &mut spawn_claim)
            .await?
        {
            return Ok(finish);
        }
        if let Some(reason) = self.runtime_dispatch_preflight_block_reason() {
            let err: anyhow::Error = ForcedDispatchRefusal::DispatchUnavailable(reason).into();
            self.pool_for_execution(execution)
                .release_worker_if_execution(worker_id, &execution.id, execution.preferred_workspace_id.as_deref())
                .await;
            self.recover_failed_dispatch(execution, worker_id, &err).await;
            return Err(err);
        }
        if claim.lease_attempt.is_none() && !self.spoke_lease_retry_skips_repo_bound(execution) {
            if let Some(guard) = self
                .repo_lease_limiter
                .try_begin(&execution.repo_remote_url, &execution.id)
            {
                claim.lease_attempt = Some(guard.with_kick(Arc::clone(self)));
            } else {
                if let Some(updated) = self.record_dispatch_wait_reason(execution, WAITING_FOR_WORKSPACE_REASON, None) {
                    self.publish_dispatch_runtime_changed(&[updated], "board_launch_repo_lease_wait")
                        .await;
                }
                let begin_fut = self.repo_lease_limiter.begin(&execution.repo_remote_url, &execution.id);
                tokio::pin!(begin_fut);
                let mut cancel_poll = tokio::time::interval(Duration::from_millis(100));
                cancel_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // We just checked `abort_if_no_longer_claimed` above; wait one tick before re-checking.
                cancel_poll.tick().await;
                let guard = loop {
                    tokio::select! {
                        guard = &mut begin_fut => break guard,
                        _ = cancel_poll.tick() => {
                            if let Some(finish) = self
                                .abort_if_no_longer_claimed(execution, worker_id, &mut spawn_claim)
                                .await?
                            {
                                return Ok(finish);
                            }
                        }
                    }
                };
                claim.lease_attempt = Some(guard.with_kick(Arc::clone(self)));
            }
            if let Some(finish) = self
                .abort_if_no_longer_claimed(execution, worker_id, &mut spawn_claim)
                .await?
            {
                return Ok(finish);
            }
        }
        if let Err(err) = self.schedule_execution(execution, worker_id, admission).await {
            self.pool_for_execution(execution)
                .release_worker_if_execution(worker_id, &execution.id, execution.preferred_workspace_id.as_deref())
                .await;
            self.recover_failed_dispatch(execution, worker_id, &err).await;
            return Err(err);
        }
        spawn_claim.disarm();
        self.consume_operator_forced_if_admitted(&execution.id, admission);
        Ok(ForcedDispatchFinish::Spawned(worker_id.clone()))
    }

    /// [`Self::force_dispatch`] that answers once the worker slot, durable
    /// execution claim and explicit launch intent are held.
    /// The spawn runs in the background with the same failure handling: a
    /// start that then fails is retried or reported by the ordinary pre-start
    /// machinery, exactly as it is for a claim the drain made.
    ///
    /// On error before spawn is detached, releases the worker slot (if taken)
    /// and leaves the durable claim owned by the caller's [`BoardClaimGuard`]
    /// so refusal cleanup or Drop rolls it back from `claimed`.
    async fn force_dispatch_at_claim(
        self: &Arc<Self>,
        execution_id: &str,
        mut input: RequestExecutionInput,
        admission: DispatchAdmission,
    ) -> Result<()> {
        let claim = self.claim_forced_dispatch_for_board(execution_id, admission).await?;
        // Persistence is part of admission, before the spawn is detached.
        input.force = true;
        if let Err(err) = self.work_db.commit_board_launch(input, &claim.execution.id) {
            self.pool_for_execution(&claim.execution)
                .release_worker_if_execution(
                    &claim.worker_id,
                    &claim.execution.id,
                    claim.execution.preferred_workspace_id.as_deref(),
                )
                .await;
            return Err(err.context("failed to record board launch intent"));
        }
        let coordinator = Arc::clone(self);
        boss_task_scope::spawn(async move {
            let execution_id = claim.execution.id.clone();
            let work_item_id = claim.execution.work_item_id.clone();
            let worker_id = claim.worker_id.clone();
            match coordinator.finish_forced_dispatch(claim, admission).await {
                Ok(ForcedDispatchFinish::Spawned(_)) => tracing::info!(
                    %execution_id,
                    %work_item_id,
                    %worker_id,
                    "spawn_attempt status=ready -> spawned (launched from the board)"
                ),
                Ok(ForcedDispatchFinish::CancelledBeforeSpawn { status }) => tracing::info!(
                    %execution_id,
                    %work_item_id,
                    %worker_id,
                    ?status,
                    "spawn_attempt cancelled before spawn while waiting (launched from the board)"
                ),
                Err(err) => tracing::error!(
                    ?err,
                    %execution_id,
                    %work_item_id,
                    %worker_id,
                    "spawn_attempt status=ready -> failed reason=schedule_execution_error (launched from the board)"
                ),
            }
        });
        Ok(())
    }

    /// Queue a board launch whose pool has no slot to give: the move and its
    /// explicit-start effects commit as they do for an admitted launch, and
    /// the claimed execution returns to `ready` for the drain to start in
    /// the first slot that frees.
    async fn queue_board_launch(
        self: &Arc<Self>,
        execution: &WorkExecution,
        mut input: RequestExecutionInput,
    ) -> Result<WorkExecution> {
        input.force = true;
        let queued =
            self.work_db
                .queue_board_launch(input, &execution.id, DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED)?;
        tracing::info!(
            execution_id = %queued.id,
            work_item_id = %queued.work_item_id,
            "spawn_attempt status=claimed -> ready reason=explicit_start_queued (queued from the board)"
        );
        self.publish_dispatch_runtime_changed(std::slice::from_ref(&queued), "board_launch_queued")
            .await;
        self.kick();
        Ok(queued)
    }

    /// Test-only entry point into [`Self::force_dispatch_at_claim`] so
    /// integration tests can verify single-owner claim rollback under
    /// concurrent drains.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn force_dispatch_at_claim_for_test(
        self: &Arc<Self>,
        execution_id: &str,
        input: RequestExecutionInput,
        admission: DispatchAdmission,
    ) -> Result<()> {
        self.force_dispatch_at_claim(execution_id, input, admission).await
    }

    /// Start `input.work_item_id` now for a card the owner moved to Doing,
    /// the way `bossctl agents launch` starts it: the item's execution is
    /// prepared without clearing holds, claimed past the focus set and
    /// the interactive concurrency cap (growing its pool up to the hard cap),
    /// and the launch is recorded on the item so the review, CI-fix and
    /// merge-conflict work the engine mints for it stays admitted while focus
    /// mode excludes it.
    ///
    /// Without confirmation the gesture never overrides a pause; a confirmed
    /// override admits only the observed operator-pause generation. A
    /// `critical` item keeps the exemption the drain gives it from a
    /// default-scope operator pause.
    ///
    /// A pool at its hard cap does not refuse an unpaused gesture: the start
    /// is committed exactly as an admitted one is, and its execution is
    /// queued `ready` with the explicit-start marker so the drain gives it
    /// the first free slot past the interactive cap. A confirmed pause
    /// override at a full pool is still refused, because a queued row cannot
    /// carry the override to a later spawn.
    ///
    /// Refusal happens before any task status write and records no launch
    /// intent. On acceptance, `commit_board_launch` commits the move to
    /// `active`, the explicit-start effects and launch intent together. A
    /// newly created execution is cancelled on refusal unless allocation
    /// refusal already failed it visibly; a reused queued or stale
    /// CI-remediation execution retains its prior state. For an
    /// already-active worker, an intent-write failure is logged without
    /// refusing the move.
    pub async fn launch_from_board_move(
        self: &Arc<Self>,
        mut input: RequestExecutionInput,
        live_states: Arc<dyn LiveWorkerLiveness>,
    ) -> Result<BoardLaunchOutcome> {
        let entry_point = input.entry_point.unwrap_or(DispatchAdmissionEntryPoint::AppDrag);
        if let Some(reason) = self.runtime_dispatch_preflight_block_reason() {
            if input.bypass_dispatch_pause {
                let pause = self.dispatch_pause_snapshot();
                if pause.active {
                    let work_item_id = self
                        .work_db
                        .resolve_work_item_ref(&input.work_item_id)
                        .unwrap_or_else(|_| input.work_item_id.clone());
                    self.emit_pause_override_refused(&work_item_id, entry_point, &pause, &reason)
                        .await;
                }
            }
            return Err(ForcedDispatchRefusal::DispatchUnavailable(reason).into());
        }
        let confirmed_pause = if input.bypass_dispatch_pause {
            let preview = self.evaluate_board_dispatch_admission(&input.work_item_id).await?;
            match pause_bypass_decision(&preview, input.observed_pause_since_epoch_s) {
                Ok(true) => Some(preview.pause),
                Ok(false) => None,
                Err(reason) => {
                    self.emit_pause_override_refused(&preview.work_item_id, entry_point, &preview.pause, &reason)
                        .await;
                    return Err(anyhow::Error::msg(reason));
                }
            }
        } else {
            None
        };
        let confirmed_since = confirmed_pause.as_ref().and_then(|pause| pause.paused_since_epoch_s);
        let facts = self.work_db.dispatch_admission_facts(&input.work_item_id)?;
        let work_item_id = facts.resolved_work_item_id.clone();
        input.work_item_id = work_item_id.clone();
        let critical_main = facts.targets_main_pool && facts.is_critical;
        if let Some(pause) = self.dispatch_pause()
            && confirmed_since != Some(pause.since_epoch_s)
            && !exempts_work(
                pause.accepts_pause_bypass(),
                facts.exempt_from_operator_pause,
                critical_main,
            )
        {
            let detail = format!(
                "dispatch is paused ({origin}, scope {scope}): {reason}",
                origin = pause.origin.as_metadata_str(),
                scope = pause.scope.as_str(),
                reason = pause.reason,
            );
            if input.bypass_dispatch_pause {
                let snapshot = self.dispatch_pause_snapshot();
                self.emit_pause_override_refused(&work_item_id, entry_point, &snapshot, &detail)
                    .await;
            }
            return Err(ForcedDispatchRefusal::Paused {
                detail,
                reason: pause.reason.to_string(),
            }
            .into());
        }
        let admission = if let Some(since_epoch_s) = confirmed_since {
            DispatchAdmission::BoardPauseOverride { since_epoch_s }
        } else if critical_main {
            DispatchAdmission::Critical
        } else {
            DispatchAdmission::Queued
        };

        let has_worker = self.live_worker_predicate(live_states);
        let mut stale = None;
        input.restore_review = self.work_db.board_launch_restores_review(&work_item_id)?;
        let prepared = match self.work_db.prepare_board_execution(input.clone(), |id| {
            let live = has_worker(id);
            if !live {
                stale = Some(id.to_owned());
            }
            live
        }) {
            Ok(prepared) => prepared,
            Err(err) => {
                if let Some(pause) = confirmed_pause.as_ref() {
                    self.emit_pause_override_refused(&work_item_id, entry_point, pause, &format!("{err:#}"))
                        .await;
                }
                return Err(err);
            }
        };
        let execution = prepared.execution;
        let claimed = prepared.claimed;
        // A rollback plan exists for a claimed row and for a newly created row
        // that lost the claim (`CancelUnclaimedNew`); both need cleanup on refusal.
        let mut board_claim = prepared
            .rollback
            .map(|plan| BoardClaimGuard::armed(Arc::clone(&self.work_db), execution.id.clone(), plan));
        if let Some(stale) = stale {
            self.release_abandoned_run(&stale);
        }
        if let Some(refusal) = prepared.allocation_refusal {
            let err = anyhow::Error::new(refusal);
            self.fail_execution_if_allocation_refused(&execution, &err).await;
            if let Some(pause) = confirmed_pause.as_ref() {
                self.emit_pause_override_refused(&work_item_id, entry_point, pause, &format!("{err:#}"))
                    .await;
            }
            return Err(err);
        }
        if !claimed
            && matches!(
                execution.status,
                ExecutionStatus::Claimed | ExecutionStatus::Running | ExecutionStatus::WaitingHuman
            )
        {
            // The item already has a worker, or one being started: there is
            // no second worker to launch. The owner still asked for it by
            // name, so the launch is recorded.
            self.record_live_board_launch(input, &execution.id);
            return Ok(BoardLaunchOutcome {
                execution,
                launched: false,
                queued: false,
            });
        }
        let queue_input = input.clone();
        match self.force_dispatch_at_claim(&execution.id, input, admission).await {
            Ok(()) => {
                if let Some(guard) = board_claim.as_mut() {
                    guard.disarm();
                }
                if let Some(pause) = confirmed_pause.as_ref() {
                    self.emit_pause_override(&execution.id, &work_item_id, entry_point, pause)
                        .await;
                }
                Ok(BoardLaunchOutcome {
                    execution: self.work_db.get_execution(&execution.id).unwrap_or(execution),
                    launched: true,
                    queued: false,
                })
            }
            // No slot to take is not a refusal: the owner asked for this item
            // by name, so it waits for the next slot. A confirmed pause
            // override is still refused, because the queue would hold the
            // row behind the very pause the owner confirmed past.
            Err(err) if confirmed_pause.is_none() && is_pool_at_hard_cap(&err) => {
                match self.queue_board_launch(&execution, queue_input).await {
                    Ok(queued) => {
                        if let Some(guard) = board_claim.as_mut() {
                            guard.disarm();
                        }
                        Ok(BoardLaunchOutcome {
                            execution: queued,
                            launched: false,
                            queued: true,
                        })
                    }
                    Err(queue_err) => {
                        tracing::warn!(
                            execution_id = %execution.id,
                            %work_item_id,
                            ?queue_err,
                            "failed to queue a board launch for the next free worker slot"
                        );
                        if let Some(guard) = board_claim.as_mut() {
                            guard.rollback_now(&format!("start from the board refused: {err:#}"));
                        }
                        Err(err)
                    }
                }
            }
            Err(err) => {
                if let Some(guard) = board_claim.as_mut() {
                    guard.rollback_now(&format!("start from the board refused: {err:#}"));
                }
                if let Some(pause) = confirmed_pause.as_ref() {
                    let current_pause = self.dispatch_pause_snapshot();
                    let snapshot = if current_pause.active { &current_pause } else { pause };
                    self.emit_pause_override_refused(&work_item_id, entry_point, snapshot, &format!("{err:#}"))
                        .await;
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod board_claim_guard_tests {
    use super::*;
    use crate::work::test_support::{create_product, create_test_chore_manual, open_db};

    #[test]
    fn dropping_an_armed_board_claim_guard_rolls_back_the_claimed_row() {
        let (_dir, db) = open_db();
        let db = Arc::new(db);
        let product_id = create_product(&db);
        let chore = create_test_chore_manual(&db, product_id, "guard drop");
        let prepared = db
            .prepare_board_execution(
                RequestExecutionInput::builder()
                    .work_item_id(chore.id)
                    .explicit_start(true)
                    .build(),
                |_| true,
            )
            .expect("prepare board execution");
        assert!(prepared.claimed);
        let execution_id = prepared.execution.id.clone();
        assert_eq!(prepared.execution.status, ExecutionStatus::Claimed);
        {
            let _guard = BoardClaimGuard::armed(
                Arc::clone(&db),
                execution_id.clone(),
                prepared.rollback.expect("claimed rows have a rollback plan"),
            );
        }
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Cancelled
        );
    }

    #[test]
    fn dropping_an_unclaimed_new_board_guard_cancels_the_queued_row() {
        let (_dir, db) = open_db();
        let db = Arc::new(db);
        let product_id = create_product(&db);
        let chore = create_test_chore_manual(&db, product_id, "unclaimed guard drop");
        db.connect()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER repark_before_claim BEFORE UPDATE OF status ON work_executions
                 WHEN NEW.status = 'claimed'
                 BEGIN
                     UPDATE work_executions SET status = 'waiting_dependency' WHERE id = OLD.id;
                     SELECT RAISE(IGNORE);
                 END;",
            )
            .unwrap();
        let prepared = db
            .prepare_board_execution(
                RequestExecutionInput::builder()
                    .work_item_id(chore.id)
                    .explicit_start(true)
                    .build(),
                |_| true,
            )
            .expect("prepare board execution");
        assert!(!prepared.claimed);
        assert_eq!(prepared.execution.status, ExecutionStatus::WaitingDependency);
        let rollback = prepared.rollback.expect("new unclaimed rows have a rollback plan");
        assert!(matches!(
            rollback,
            crate::work::BoardExecutionRollback::CancelUnclaimedNew
        ));
        let execution_id = prepared.execution.id;
        {
            let _guard = BoardClaimGuard::armed(Arc::clone(&db), execution_id.clone(), rollback);
        }
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Cancelled
        );
    }

    #[test]
    fn disarming_the_board_claim_guard_leaves_the_claim() {
        let (_dir, db) = open_db();
        let db = Arc::new(db);
        let product_id = create_product(&db);
        let chore = create_test_chore_manual(&db, product_id, "guard disarm");
        let prepared = db
            .prepare_board_execution(
                RequestExecutionInput::builder()
                    .work_item_id(chore.id)
                    .explicit_start(true)
                    .build(),
                |_| true,
            )
            .expect("prepare board execution");
        let execution_id = prepared.execution.id.clone();
        let mut guard = BoardClaimGuard::armed(
            Arc::clone(&db),
            execution_id.clone(),
            prepared.rollback.expect("claimed rows have a rollback plan"),
        );
        guard.disarm();
        drop(guard);
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Claimed
        );
    }

    #[test]
    fn prepare_board_execution_checks_repo_resolvable_and_files_attention() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = create_test_chore_manual(&db, product_id.clone(), "missing repo");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET repo_remote_url = NULL WHERE id = ?1",
                [&product_id],
            )
            .unwrap();
        let err = db
            .prepare_board_execution(
                RequestExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .explicit_start(true)
                    .build(),
                |_| true,
            )
            .expect_err("missing repo must refuse prepare_board_execution");
        assert!(err.to_string().contains("no repo resolution"), "{err:#}");
        let open_repo_attention: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_attention_items WHERE work_item_id = ?1 AND kind = 'repo_unresolved' AND status = 'open'",
                [&chore.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            open_repo_attention, 1,
            "prepare_board_execution must file the sticky repo-unresolved attention item"
        );
    }
}
