use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
use boss_protocol::{
    DispatchPauseScope, EngineToAppError, ExecutionKind, ExecutionStatus, LiveWorkerState, PauseReason, TaskKind,
    TaskStatus,
};
use tokio::sync::{Mutex, Semaphore};

use boss_engine_storage_values::Host;
use boss_engine_storage_values::attention_kinds::{
    EXECUTION_BOOKMARK_CREATE_FAILED_ATTENTION_KIND as CREATE_FAILED,
    EXECUTION_BOOKMARK_RECOVERY_FAILED_ATTENTION_KIND as RECOVERY_FAILED, SPOKE_ASSIGNMENT_IN_DOUBT_ATTENTION_KIND,
};
use boss_execution_contracts::{
    ChoreRequirements, Eligibility, FailureEffect, HostSlot, IneligibilityReason, LeaseReleaseOutcome,
    LifecycleServices, LiveWorkerLiveness, PidStatus, PreStartStreakTracker, TeardownReason, TerminalCause,
    WorkerPaneReleaser, driver_capability, select_host,
};

use crate::conflict_diagnosis;
use crate::dispatch_events::{
    DispatchEvent, DispatchEventSink, NoopDispatchEventSink, Outcome as DispatchOutcome, Stage,
};
use crate::dispatch_inflight::InflightDispatches;
use crate::metrics::Registry;
use crate::work::{
    CreateAttentionItemInput, DispatchClaimOutcome, DispatchClass, FinishExecutionRunInput, PreStartFailureOutcome,
    ReviewBatchDispatchFailure, WorkDb, WorkExecution, WorkItem, WorkRun,
};
use boss_execution_contracts::{
    HostAdapter, HostAdapterProvider, LeaseOutcomeUncertain, LocalHostAdapterProvider, LocalSpawnFailure, RunOutcome,
    RunWaitState, SpawnOutcomeUncertain,
};

/// Extra attempts at an unanswered spoke spawn after the first command
/// deadline, before the execution is parked as in doubt. Each sleeps
/// [`SpokeInDoubtTiming::spawn_retry_sleep`]. A spawn that settled as uncertain parks
/// at once, since re-sending it only replays the stored result.
const SPOKE_UNSETTLED_RETRY_LIMIT: u32 = 3;
const SPOKE_UNSETTLED_RETRY_SLEEP: Duration = Duration::from_secs(5);
/// How many in-doubt executions one sweep pass asks about at once.
const IN_DOUBT_SWEEP_CONCURRENCY: usize = 4;

/// Timing of the wait on a spoke host that has not said whether it granted a
/// lease or started a worker. Neither wait holds dispatch capacity, spends the
/// pre-start retry budget, or fails the execution: it keeps asking the host
/// about the stored command until the host answers.
#[derive(Debug, Clone, Copy)]
pub struct SpokeInDoubtTiming {
    /// How long a lease that the host has not answered is parked before the
    /// stored lease command is asked about again.
    pub lease_park_delay: Duration,
    /// How long an unanswered spawn waits between asking the host about the
    /// stored command, while it still holds its pool slot.
    pub spawn_retry_sleep: Duration,
    /// How long an assignment may stay in doubt before an attention item is
    /// raised.
    pub attention_after: Duration,
    /// How often a parked spawn re-asks the host (replaying the stored spawn
    /// and observing the worker's session).
    pub spawn_poll: Duration,
    /// Bound on one in-doubt sweep item so a silent host cannot stall the
    /// rest of the pass. The stored command stays; the next pass asks again.
    pub sweep_item_timeout: Duration,
}

impl Default for SpokeInDoubtTiming {
    fn default() -> Self {
        Self {
            lease_park_delay: Duration::from_secs(15),
            spawn_retry_sleep: SPOKE_UNSETTLED_RETRY_SLEEP,
            attention_after: Duration::from_secs(60),
            spawn_poll: Duration::from_secs(30),
            sweep_item_timeout: Duration::from_secs(5),
        }
    }
}

/// In-flight `run_execution` tasks. Empty after an engine restart, which is
/// how the in-doubt sweep knows it must resume a parked spawn itself.
#[derive(Default)]
struct DrivingRuns {
    ids: HashSet<String>,
    handles: HashMap<String, tokio::task::AbortHandle>,
}

// Phase-3 counter handles for the cube workspace lease boundary.
boss_metrics::register_counter!(
    CUBE_WORKSPACE_LEASE_ATTEMPTS,
    "cube_workspace_lease.attempts",
    "Number of cube workspace lease invocations attempted (each fallback counts separately).",
);
boss_metrics::register_counter!(
    CUBE_WORKSPACE_LEASE_SUCCESS,
    "cube_workspace_lease.success",
    "Number of cube workspace lease invocations that succeeded.",
);
boss_metrics::register_counter!(
    CUBE_WORKSPACE_LEASE_FAILURE,
    "cube_workspace_lease.failure",
    "Number of cube workspace lease sequences that exhausted all attempts and failed.",
);

/// Register all cube-workspace-lease counter handles with `registry`. Called
/// from `boss_engine::metrics_init::init_all` at engine startup.
pub fn register_metrics(registry: &Registry) {
    registry.register_counter(&CUBE_WORKSPACE_LEASE_ATTEMPTS);
    registry.register_counter(&CUBE_WORKSPACE_LEASE_SUCCESS);
    registry.register_counter(&CUBE_WORKSPACE_LEASE_FAILURE);
}

// The contract and host types below are re-exported so the composition root
// and the engine's integration suite can reach them through the coordinator.
pub use boss_execution_contracts::{
    AutomationPreemptor, ExecutionStartedHook, NoopAutomationPreemptor, NoopExecutionStartedHook, PreemptOutcome,
};

/// Result of one preemption attempt by the dispatcher.
///
/// The two axes are deliberately separate: *did we tear a run down* and
/// *did we get a slot out of it*. They usually agree, but a freed slot can
/// be taken by a concurrent out-of-band claimer before the preempting
/// execution claims it. The once-per-pass cascade bound must key off the
/// first axis — a teardown that happened still counts against the pass's
/// single-preemption budget even if it bought this item nothing, or a
/// burst of mainline arrivals racing one unlucky slot could tear down
/// several automation runs in a single drain.
#[derive(Debug)]
enum PreemptionAttempt {
    /// Nothing was torn down: no eligible victim, the victim was
    /// mid-spawn, or teardown failed. No state changed.
    NotPreempted,
    /// A run was torn down and its work requeued. `claimed` is the slot
    /// taken for the preempting execution, or `None` if a concurrent
    /// claimer won the freed slot first.
    Preempted { claimed: Option<String> },
}

pub use boss_execution_contracts::{
    DEFAULT_REVIEW_POOL_SIZE, MAX_AUTOMATION_POOL_SIZE, MAX_PROGRESSION_POOL_SIZE, MAX_REVIEW_POOL_SIZE,
    MAX_WORKER_POOL_SIZE, WORKER_PAGE_SIZE,
};

/// Default (and compile-time floor) for the interactive-pool concurrency
/// cap on concurrently-live INTERACTIVE ("normal") pool workers — a *row
/// dispatched from* the automation or review pool is never held by this
/// gate; those pools' own sizes govern their own home-pool dispatch. That
/// is NOT the same as saying automation never counts toward the number
/// this cap compares against: `busy_count()` counts claimed `worker_pool`
/// slots whose workspace lease has already succeeded (`working`), and a
/// spilled automation run (one that overflowed its full home pool onto an
/// interactive spill-page slot via `claim_worker_spill`) IS one of those
/// slots once it has a workspace, so it DOES count against this cap. A
/// slot that is only acquiring a workspace is tracked separately as
/// lease-pending and is excluded from this comparison — otherwise a
/// cube-lease timeout storm saturates the cap with zero live workers and
/// starves new mainline work. That is a deliberate policy choice, not an
/// oversight. The price is a bounded overshoot: the cap is compared against
/// `working` at admission, and a claim becomes `working` only when its lease
/// returns, so claims admitted while `working` sat just below the cap can all
/// complete their leases and push the live count above it. Pending claims
/// are bounded by [`MAX_CONCURRENT_LEASE_ATTEMPTS_PER_REPO`] per repo (a
/// claim holds a permit until its lease returns), so the live count can
/// exceed the cap by at most that bound times the number of repos with a
/// lease in flight; further admissions are held until `working` drops back
/// below the cap. Explicit critical/forced launches bypass the cap by design.
/// Counting spilled automation that is actually running keeps
/// the cap's promise (the configured number of live interactive-pool
/// workers, spilled automation included, plus that bounded overshoot) intact,
/// while the once-per-pass automation-preemption fallback in
/// `drain_ready_queue` is what keeps mainline from starving behind spilled
/// automation at the cap — a preemption is a trade (one live worker for
/// another), so it can reclaim a slot from spilled automation without ever
/// pushing the live count past the cap. The interactive pool has
/// [`MAX_WORKER_POOL_SIZE`] slots in pages of [`WORKER_PAGE_SIZE`]; the
/// 2026-07-15 full-fleet saturation experiment (22 live workers, load
/// average ~152) pushed individual task times past an hour and broke pane
/// spawn acks, which is why dispatch defaults to one page's worth (8)
/// even though many more slots exist.
///
/// The live cap is settable at runtime via
/// [`ExecutionCoordinator::set_max_concurrent_interactive_workers`]
/// (`bossctl dispatch concurrency --set N`) and persisted in `state.db`, so
/// it survives an engine restart. This constant is the value the coordinator
/// seeds itself with at construction and the value tests get unless they
/// override it. Any live value is clamped to `[1, MAX_WORKER_POOL_SIZE]` —
/// enforced in `drain_ready_queue`, deliberately NOT in `claim_worker_force`,
/// where an explicit `bossctl agents launch` may exceed the cap.
pub const MAX_CONCURRENT_INTERACTIVE_WORKERS: usize = crate::work::DEFAULT_DISPATCH_CONCURRENCY_LIMIT;

/// Ceiling on concurrent `cube workspace lease` calls against one repo
/// origin. Cube takes a per-repo `RepoLock` for the registry-mutation
/// portion of a lease and then drops it before the local jj probe and
/// setup so one other lease can overlap (`tools/cube/src/app/workspace.rs`).
/// Concurrent leases on one repo therefore queue on that lock rather than
/// run faster, and when a long operation such as `repo gc` holds it every
/// waiter runs into the lease timeout ([`CUBE_LEASE_TIMEOUT`]), so extra
/// attempts only add timeouts. The bound of 2 is derived from that lock
/// design (one lease holding the lock plus one overlapping its post-lock
/// setup); it is not a measured peak of healthy dispatch concurrency.
///
/// The permit covers the lease call only: it is taken before a slot is
/// claimed and released as soon as the lease returns, success or failure.
pub const MAX_CONCURRENT_LEASE_ATTEMPTS_PER_REPO: usize = 2;

pub use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_AUTOMATION_PAUSED, DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION,
    DISPATCH_WAIT_REASON_DISPATCH_PAUSED, DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED, DISPATCH_WAIT_REASON_FOCUS_MODE,
    DISPATCH_WAIT_REASON_POOL_EXHAUSTED, DISPATCH_WAIT_REASON_PROGRESSION_UNAVAILABLE,
    WAITING_FOR_WORKER_STARTS_REASON, WAITING_FOR_WORKSPACE_REASON, interactive_cap_wait_reason,
    is_capacity_wait_reason,
};

use boss_engine_storage_values::pool_policy::{
    AUTOMATION_WORKER_ID_PREFIX, PROGRESSION_WORKER_ID_PREFIX, REVIEW_WORKER_ID_PREFIX,
};

/// Execution kind string for reviewer agent runs. A `pr_review` execution
/// reviews a worker's PR read-only and always routes to the dedicated review
/// pool. Re-exported from `boss_protocol` so routing and the (future)
/// completion handler share one source of truth.
pub use boss_protocol::EXECUTION_KIND_PR_REVIEW;

/// Outer bound on how long the engine waits for a single
/// `cube workspace lease` invocation before declaring the attempt a
/// timeout failure. The value and its history live in
/// [`crate::cube_op_budget::LEASE`], which is also what the SSH transport
/// reads so a remote lease gets the same allowance a local one does.
///
/// This remains a genuine backstop, not a formality: it fires even if a
/// host adapter imposes no bound of its own (the local one does not), and
/// the transport-level bound underneath it is deliberately a little
/// shorter so the better-attributed error wins the race — see
/// [`crate::cube_op_budget::TRANSPORT_GRACE`].
const CUBE_LEASE_TIMEOUT: Duration = crate::cube_op_budget::LEASE;

/// Same, for `cube repo ensure`. See [`crate::cube_op_budget::REPO_ENSURE`].
const CUBE_REPO_ENSURE_TIMEOUT: Duration = crate::cube_op_budget::REPO_ENSURE;

/// Ceiling on how many handed-off dispatches may run their slow tail
/// (`cube repo ensure` → workspace lease → `goto` → `change create`)
/// concurrently.
///
/// `drain_ready_queue` hands each claimed row off to its own task so one slow
/// item can't head-of-line block the backlog behind it (a 2026-07-15
/// incident: a resumed 40-minute backlog drained at ~1/minute against ample
/// free slots, because every row waited out the row before it hitting a 30-60s
/// cube timeout).
///
/// The real bound on concurrent dispatches is the worker pools: a row is only
/// handed off *after* it claims a slot, so the four pools' combined hard caps
/// already cap in-flight dispatches. This constant is deliberately derived from
/// those caps rather than picked independently, so it is a backstop against
/// unbounded task spawning (a future hand-off path that forgets to claim first)
/// and NOT a pacing mechanism. Picking a smaller round number would make the
/// semaphore bind during exactly the workload this change exists to fix —
/// draining a large backlog into a fully free pool — quietly reintroducing the
/// head-of-line blocking one permit-width at a time.
const MAX_INFLIGHT_DISPATCHES: usize =
    MAX_WORKER_POOL_SIZE + MAX_AUTOMATION_POOL_SIZE + MAX_REVIEW_POOL_SIZE + MAX_PROGRESSION_POOL_SIZE;

/// Backoff delays between successive pre-start retry attempts. Element N
/// is the sleep before attempt N+2 (the first retry, the second retry, …).
/// Three entries → up to 3 retries (4 total attempts), ~65s total budget,
/// before a pre-start failure surfaces to the operator.
///
/// This is a genuinely different seam from
/// `boss_engine::automation_scheduler::AUTOMATION_RETRY_HOLD_MAX_SECS` (~3600s
/// budget), not a duplicate: this one is keyed on
/// `work_executions.pre_start_failure_count` / `dispatch_not_before` and
/// requires an execution row to already exist, whereas the scheduler's
/// budget covers the case where `dispatch_triage` itself couldn't create
/// one. The ~55x difference is deliberate — a blocker discovered before an
/// execution row exists (e.g. cube lease/git-remote failures ahead of the
/// automation firing at all) gets the much longer scheduler-side budget
/// because there is nothing else watching that occurrence in the meantime,
/// while a failure after the row exists gets this shorter budget since a
/// human already has a concrete execution to look at.
const PRE_START_RETRY_DELAYS: [Duration; 3] =
    [Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(45)];

/// How often `run_execution`'s [`HeartbeatGuard`] re-stamps the cube
/// lease expiry. Cube's `DEFAULT_LEASE_TTL_SECS` (and the engine's
/// matching `boss_engine::cube_lease_heartbeat::LEASE_TTL_SECS`) is 24 hours,
/// so a 5-minute cadence renews far more often than needed within one
/// TTL window — generous enough that many consecutive failed beats
/// (e.g., a transient cube subprocess failure) don't put the lease at
/// risk. The interval is kept short so pane-worker coverage still
/// matches the periodic sweep's cadence.
const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5 * 60);

pub use boss_engine_storage_values::attention_kinds::CHAIN_SERIALIZED_STALL_ATTENTION_KIND;

/// How long a `ready` execution may sit deferred behind the same live chain
/// sibling before [`CHAIN_SERIALIZED_STALL_ATTENTION_KIND`] fires. Set
/// comfortably below the ~20-minute silent stall observed in the
/// chain-serialization re-defer stall incident so a human is alerted well
/// before that point going forward.
pub const CHAIN_SERIALIZED_STALL_THRESHOLD_SECS: i64 = 900;

/// Short `repo#N` reference for a canonical GitHub PR URL, for embedding in
/// operator-facing text (e.g. the `chain_serialized` wait reason). `None`
/// for anything that isn't a parseable GitHub PR URL.
fn pr_short_reference(pr_url: &str) -> Option<String> {
    let repo_path = boss_github::pr_url::repo_from_pr_url(pr_url)?;
    let number = boss_github::pr_url::pr_number_from_url(pr_url)?;
    let repo_name = repo_path.rsplit('/').next().unwrap_or(repo_path);
    Some(format!("{repo_name}#{number}"))
}

/// Outcome of [`ExecutionCoordinator::resolve_chain_hold`] for one execution.
enum ChainHold {
    /// No other chain member is live; dispatch may proceed normally.
    Clear,
    /// A live sibling genuinely blocks dispatch; the caller must defer
    /// (pre-claim / pre-lease) or refuse (post-lease). `review_held` is
    /// `true` when the blocking sibling is a `pr_review` execution — a
    /// review-vs-something-else hold, as opposed to a writer-vs-writer
    /// hold — purely for trace/UI labeling; the caller still treats both
    /// as equally blocking. `queue_len` is the total count of live chain
    /// siblings found (including `sibling` itself) — used to tell an
    /// operator "N queued ahead" rather than naming only the one
    /// currently live.
    Blocked {
        sibling: WorkExecution,
        review_held: bool,
        queue_len: usize,
    },
    /// A live read-only review sibling was found but bypassed: `execution` is
    /// a revision, and reviews are read-only so cannot
    /// race the shared jj backing store the guard protects (see
    /// `resolve_chain_hold`'s doc comment). The caller may proceed but
    /// should log the bypass so the trace distinguishes it from `Clear`.
    ReviewBypassed(WorkExecution),
}

/// Owns the per-run cube lease heartbeat task. Dropping the guard
/// aborts the heartbeat — used at the end of `run_execution` so the
/// heartbeat cannot outlive its lease.
///
/// Background: cube treats any lease whose `lease_expires_at_epoch_s`
/// has passed as eligible for reclamation. Without periodic
/// heartbeats, every worker that ran longer than the TTL was silently
/// susceptible to having its workspace's `@` reset by the next lease
/// call. The investigation chore for `mono-agent-001` (2026-05-12)
/// traced Worf's "`@` got re-pointed mid-flight" symptom to exactly
/// this.
///
/// ## Coverage split with `cube_lease_heartbeat`
///
/// This guard covers in-process / blocking runners: for any
/// `spawn_worker` implementation that blocks until the run completes
/// (test fakes, ACP-style runners), the guard is alive throughout the
/// run and fires at [`LEASE_HEARTBEAT_INTERVAL`].
///
/// For the production *pane-spawn* path, `spawn_worker` returns as soon
/// as the pane is handed off, and `run_execution` drops this guard
/// immediately afterwards — meaning the guard almost never fires a
/// single beat for a pane worker. That was the accurate root cause of
/// the recurrence: the guard existed but was dropped before it could
/// cover the pane worker's lifetime. The complementary fix is the
/// engine-wide periodic sweep in `boss_engine::cube_lease_heartbeat`, which
/// covers pane workers via the live-worker registry and a DB-fallback
/// path for the post-restart gap.
pub struct HeartbeatGuard {
    handle: tokio::task::JoinHandle<()>,
}

impl HeartbeatGuard {
    pub fn spawn(
        host_adapter: Arc<dyn HostAdapter>,
        lease_id: String,
        execution_id: String,
        run_id: String,
        worker_id: String,
    ) -> Self {
        Self::spawn_with_interval(
            host_adapter,
            lease_id,
            execution_id,
            run_id,
            worker_id,
            LEASE_HEARTBEAT_INTERVAL,
        )
    }

    /// Test seam: lets unit tests drive the heartbeat with a tiny
    /// interval (e.g., 50 ms) so they can exercise multiple beats
    /// without depending on tokio's paused-time API. Production
    /// callers go through [`Self::spawn`].
    pub fn spawn_with_interval(
        host_adapter: Arc<dyn HostAdapter>,
        lease_id: String,
        execution_id: String,
        run_id: String,
        worker_id: String,
        interval: Duration,
    ) -> Self {
        let handle = boss_task_scope::spawn(async move {
            // First tick fires immediately at start; the elapsed
            // interval is the *gap* between subsequent ticks. Skip
            // the first immediate tick so we don't issue a redundant
            // heartbeat the moment the lease was acquired.
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match host_adapter.heartbeat_lease(&lease_id, None).await {
                    Ok(()) => {
                        tracing::debug!(
                            %execution_id,
                            %run_id,
                            %worker_id,
                            %lease_id,
                            "extended cube lease via heartbeat"
                        );
                    }
                    Err(err) => {
                        // A single failed heartbeat is not fatal — the
                        // lease still has up to a TTL of remaining
                        // life before cube will reclaim it. Log
                        // structured at WARN so an operator
                        // investigating a future "`@` moved" report
                        // can grep for failed beats and see the gap.
                        tracing::warn!(
                            %execution_id,
                            %run_id,
                            %worker_id,
                            %lease_id,
                            ?err,
                            "cube lease heartbeat failed; will retry next interval"
                        );
                    }
                }
            }
        });
        Self { handle }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};

pub use boss_execution_contracts::{CubeClient, RebaseOutcome};

pub use boss_execution_contracts::{
    PoolDispatchPolicy, WorkerClaim, WorkerPool, WorkerPoolOccupancy, kind_always_dispatches_on_pool_driver,
    pool_dispatch_policy_for_worker_id, pool_driver_slug_for_execution_kind, slot_id_from_worker_id,
    worker_id_for_slot, worker_page_label, worker_pool_display_label,
};

/// If `err` is (transitively) a `SlotBusy` app-error from the spawn
/// flow, return the run id the app reported as occupying the slot
/// (`None` for apps predating the field, `Some` otherwise). Used by
/// [`ExecutionCoordinator::run_execution`]'s pane-spawn-failure branch
/// to enrich the `dispatch.jsonl` entry with which pane caused the
/// rejection.
///
/// `err` arrives `.with_context(...)`-wrapped by the spawn flow, so
/// the concrete `EngineToAppError` is not the outermost type — this
/// walks the anyhow source chain rather than downcasting `err`
/// directly, which would only ever match the context wrapper.
pub fn slot_busy_occupant(err: &anyhow::Error) -> Option<Option<String>> {
    match err.chain().find_map(|cause| cause.downcast_ref::<EngineToAppError>()) {
        Some(EngineToAppError::SlotBusy { occupying_run_id }) => Some(occupying_run_id.clone()),
        _ => None,
    }
}

pub use boss_execution_contracts::{ExecutionPublisher, NoopExecutionPublisher};

pub use boss_execution_contracts::RevisionSource;

/// Lease-time occupancy guard (defect 3). Given the workspace cube just
/// handed us and a snapshot of the engine's live worker registry, return
/// the `run_id`/execution-id of a **tracked, live** worker that already
/// occupies that workspace — `Some` means we must NOT lease it.
///
/// A workspace is considered occupied iff some live-state entry, other
/// than the execution being dispatched, is (a) not in a terminal activity
/// (the slot is still held), (b) backed by a still-alive OS process
/// (`pid_alive`), and (c) recorded against the same `cube_workspace_id`
/// (resolved from the DB via `workspace_id_of_execution`). Cube's own
/// lease bookkeeping should already make this impossible; the guard is
/// the belt-and-suspenders that downgrades the duplicate-dispatch /
/// shared-workspace incident from data-interleaving to a refused lease.
///
/// Pure (all I/O is injected) so the decision is unit-testable without a
/// running engine. A dead-pid occupant (the worker genuinely gone, which
/// is the normal orphan-resume case) returns `None` — the workspace is
/// re-leasable; only a *live* occupant blocks.
pub(crate) fn occupying_live_worker(
    leased_workspace_id: &str,
    self_execution_id: &str,
    live: &[LiveWorkerState],
    workspace_id_of_execution: impl Fn(&str) -> Option<String>,
    pid_alive: impl Fn(i32) -> bool,
) -> Option<String> {
    live.iter()
        .filter(|s| s.run_id != self_execution_id)
        .filter(|s| !s.activity.is_terminal())
        .filter(|s| s.shell_pid > 0 && pid_alive(s.shell_pid))
        .find(|s| workspace_id_of_execution(&s.run_id).as_deref() == Some(leased_workspace_id))
        .map(|s| s.run_id.clone())
}

/// Fresh registry with the coordinator's counters pre-registered, including
/// the answer-agent metrics registered through `lifecycle`.
fn default_coordinator_metrics(lifecycle: &dyn LifecycleServices) -> Arc<Registry> {
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);
    crate::dispatch_metrics::register_metrics(&metrics);
    lifecycle.register_answer_agent_metrics(&metrics);
    metrics
}

pub use boss_execution_contracts::{
    DispatchAdmission, DispatchHold, DispatchPause, DispatchPauseOrigin, SetConcurrencyCapOutcome,
};

#[derive(bon::Builder)]
#[builder(on(String, into), finish_fn(name = build_inner, vis = ""))]
pub struct ExecutionCoordinator {
    /// Runtime policy: keep detached workers' run rows open until terminalization.
    #[builder(default = Arc::new(|| true))]
    worker_run_lifetime: Arc<dyn Fn() -> bool + Send + Sync>,
    #[builder(default = Arc::new(|| true))]
    pre_brief_launch_retry: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(crate) work_db: Arc<WorkDb>,
    worker_pool: WorkerPool,
    /// Dedicated pool for automation triage and automation-produced task
    /// executions. Sized independently from the main pool (default 3) so
    /// maintenance work never contends with interactive dispatch.
    #[builder(default = WorkerPool::new_automation(MAX_AUTOMATION_POOL_SIZE))]
    automation_pool: WorkerPool,
    /// Dedicated pool for `pr_review` reviewer executions. Sized
    /// independently (default small — see [`DEFAULT_REVIEW_POOL_SIZE`]) so
    /// review latency and always-Opus review spend stay isolated from both
    /// the main and automation pools.
    #[builder(default = WorkerPool::new_review(DEFAULT_REVIEW_POOL_SIZE))]
    review_pool: WorkerPool,
    /// Dedicated pool for `progression` administrative agents. Its own small
    /// pool (`progression.pool_size`) so a progression run never takes an
    /// interactive slot: it is invisible to the interactive concurrency cap and
    /// to interactive spillover, nothing spills into it, and it honours the
    /// operator and breaker pauses like every other non-review pool.
    #[builder(default = WorkerPool::new_progression(
        boss_engine_storage_values::progression::DEFAULT_POOL_SIZE
    ))]
    progression_pool: WorkerPool,
    /// Production enables progression spawning during server setup. Coordinators
    /// that do not opt in (including tests) hold these rows ready. The separate
    /// default-off `progression_agents` flag controls minting progression rows.
    #[builder(default = false)]
    progression_spawn_enabled: bool,
    /// The local-host adapter. Retained as the `local` special case and
    /// the backing adapter for the default provider; the dispatch loop
    /// resolves the per-execution adapter through `host_adapter_provider`.
    pub(crate) host_adapter: Arc<dyn HostAdapter>,
    /// Builds the right [`HostAdapter`] for the host the scheduler selects
    /// (local vs SSH-remote). Defaults to [`LocalHostAdapterProvider`]
    /// (every host → the local adapter), which preserves the historical
    /// local-only behaviour; production installs an
    /// `boss_engine::host_adapter::SshHostAdapterProvider` via
    /// [`Self::set_host_adapter_provider`].
    host_adapter_provider: Arc<dyn HostAdapterProvider>,
    remote_pane_releaser: Option<Arc<dyn WorkerPaneReleaser>>,
    /// Engine lifecycle operations (lease release, teardown, bookmark
    /// recovery, remote reattach). Required: the caller supplies the
    /// implementation (production composition passes the core adapter).
    lifecycle: Arc<dyn LifecycleServices>,
    #[builder(default = Arc::new(NoopExecutionPublisher))]
    publisher: Arc<dyn ExecutionPublisher>,
    /// Structured stream of dispatch-pipeline events. Defaults to a
    /// no-op so legacy tests and short-lived callers don't need to
    /// stand one up; production wiring should install a
    /// [`crate::dispatch_events::JsonlFileSink`] via
    /// [`ExecutionCoordinator::set_dispatch_events`] before
    /// scheduling starts.
    #[builder(default = Arc::new(NoopDispatchEventSink))]
    dispatch_events: Arc<dyn DispatchEventSink>,
    /// Dispatches handed off by `drain_ready_queue` that have not yet reached
    /// `start_execution_run_on_host` (the point where the DB starts reporting
    /// them `running`).
    ///
    /// The chain single-writer guard and the double-spawn guard both read
    /// liveness from `work_executions.status`, which cannot see a dispatch
    /// that is still resolving its lease. When the drain loop awaited each
    /// dispatch inline, the DB was a complete picture by construction; with
    /// concurrent hand-off it no longer is, and the guards union it with this
    /// registry to stay correct. See [`crate::dispatch_inflight`].
    #[builder(default)]
    pub(crate) inflight_dispatches: InflightDispatches,
    /// Permits bounding concurrent handed-off dispatch tails to
    /// [`MAX_INFLIGHT_DISPATCHES`].
    #[builder(default = Arc::new(Semaphore::new(MAX_INFLIGHT_DISPATCHES)))]
    dispatch_slots: Arc<Semaphore>,
    /// `true` while a `run_scheduler` task is alive. `kick()` returns
    /// without spawning when this is already set; the alive scheduler
    /// is responsible for noticing the wakeup via `scheduling_pending`.
    #[builder(default)]
    pub(crate) scheduling_active: AtomicBool,
    /// Owning-host refresh state, shared by all successors of a predecessor.
    #[builder(skip = Default::default())]
    predecessor_rechecks: std::sync::Mutex<std::collections::HashMap<String, predecessor_hold::Recheck>>,
    #[builder(default)]
    predecessor_recheck_done: tokio::sync::Notify,
    /// Wakeup flag set by every `kick()` (whether or not it spawned a
    /// fresh scheduler). The running scheduler reads + resets this on
    /// each outer iteration so that a kick which arrived during the
    /// drain — i.e. between the last `list_ready_executions()` call
    /// and the scheduler relinquishing `scheduling_active` — re-enters
    /// the drain loop instead of being silently dropped. Closes the
    /// TOCTOU between "queue saw empty" and "active=false" that left
    /// fresh `ready` executions stranded with no scheduler running.
    #[builder(default)]
    pub(crate) scheduling_pending: AtomicBool,
    /// Engine event bus. `kick()` publishes `Event::DispatchReady` onto it
    /// when [`Self::enable_dispatch_ready_bus`] is on; otherwise it goes
    /// unused. Defaults to a fresh, subscriber-less bus so every existing
    /// constructor and test needs no changes — publishing to a bus with no
    /// subscribers is simply a no-op fan-out.
    #[builder(default = Arc::new(EventBus::new()))]
    pub(crate) event_bus: Arc<EventBus>,
    /// Kill-switch for routing `kick()` through [`Self::event_bus`] instead
    /// of latching `scheduling_pending`/`scheduling_active` directly. OFF by
    /// default — see `boss_engine::config::DEFAULT_ENABLE_DISPATCH_READY_BUS`.
    /// Seeded once at construction from `WorkConfig::enable_dispatch_ready_bus`
    /// via [`Self::set_enable_dispatch_ready_bus`] (a boot-time setting, not a
    /// live-toggle — unlike `dispatch_paused`, nothing flips this after
    /// startup); `app.rs` also gates [`Self::spawn_dispatch_ready_subscriber`]
    /// on this same flag so a bus-routed `kick()` always has a live
    /// subscriber whenever it's on.
    #[builder(default)]
    enable_dispatch_ready_bus: bool,
    /// Repo origin URLs the cold-pool probe has already inspected in
    /// this engine's lifetime. The probe runs once per URL on the
    /// first successful `ensure_repo` for that URL; subsequent
    /// dispatches against the same URL skip both the `cube repo list`
    /// round-trip and the attention-item write. Engine restart resets
    /// this; per `multi-repo-work-modeling.md` R4 the deduplication
    /// scope is engine-lifetime, not durable.
    #[builder(default)]
    repo_cold_probe_seen: Mutex<HashSet<String>>,
    /// Backoff delays between successive pre-start retry attempts.
    /// Defaults to [`PRE_START_RETRY_DELAYS`]. Tests may override via
    /// [`Self::with_pre_start_retry_delays`] to avoid real sleeps.
    #[builder(default = PRE_START_RETRY_DELAYS.to_vec())]
    pre_start_retry_delays: Vec<Duration>,
    /// Timing of the wait on a spoke host that has not answered a lease or
    /// spawn. See [`SpokeInDoubtTiming`].
    #[builder(default)]
    spoke_in_doubt_timing: SpokeInDoubtTiming,
    /// Bounded dispatch-stagger window (seconds) for the "later" side of a
    /// high-overlap `merge_order` sibling pair. `0` (the default) disables the
    /// stagger — the non-blocking `merge_order` relation still sequences merges,
    /// but no dispatch offset is applied. Seeded from
    /// `boss_engine::config::WorkConfig::merge_order_stagger_secs` (already clamped
    /// to `boss_engine::config::MAX_MERGE_ORDER_STAGGER_SECS`) at construction.
    #[builder(default)]
    merge_order_stagger_secs: u64,
    /// Engine-wide counter registry. Builder finalization registers the
    /// supplied lifecycle's answer-agent metrics, including for a shared registry.
    metrics: Arc<Registry>,
    /// Hook called when an execution transitions to `running`.
    /// Defaults to [`NoopExecutionStartedHook`]; production installs
    /// the `WorkerCompletionHandler` via
    /// [`Self::set_execution_started_hook`] so the SHA-delta gate
    /// can snapshot the bound chore PR's head SHA at run start.
    #[builder(default = Arc::new(NoopExecutionStartedHook))]
    execution_started_hook: Arc<dyn ExecutionStartedHook>,
    /// Teardown path used to preempt a spilled automation run when a
    /// mainline item is starved of interactive slots. Defaults to
    /// [`NoopAutomationPreemptor`], which disables preemption; production
    /// installs the `WorkerCompletionHandler` via
    /// [`Self::set_automation_preemptor`].
    #[builder(default = Arc::new(NoopAutomationPreemptor))]
    automation_preemptor: Arc<dyn AutomationPreemptor>,
    /// The global dispatch pause, as one value: `None` when dispatch is
    /// running, `Some` while it is held. Every question about the pause —
    /// is it on, who set it, when, why, and does it hold reviews — is
    /// answered from this one snapshot, so no two of those answers can come
    /// from different instants and a resume cannot leave part of an episode
    /// behind. Seeded from the `dispatch_paused*` metadata keys at engine
    /// startup; persisted there on every toggle so the pause survives an
    /// engine restart.
    ///
    /// [`Self::pause_dispatch`] takes a [`PauseReason`] (a validated
    /// non-empty string) rather than an `Option<String>`, so there is no
    /// code path that can set this to `Some` without a recorded reason —
    /// dispatch must never be found paused anonymously.
    ///
    /// A plain `std::sync::Mutex` rather than the `tokio::sync::Mutex` used
    /// elsewhere in this struct: every access is a quick read-or-replace
    /// with no `.await` in between, so a blocking lock avoids forcing every
    /// caller (including the many sync `is_dispatch_paused()`-style call
    /// sites) to become `async`.
    #[builder(default)]
    dispatch_pause: std::sync::Mutex<Option<DispatchPause>>,
    /// The dispatch focus set (see `boss_protocol::DispatchFocus`): while it
    /// is non-empty, `drain_ready_queue` admits only rows whose work is in
    /// scope and holds the rest with the `focus_mode` wait reason. A pure
    /// admission gate, independent of [`Self::dispatch_pause`]: it can only
    /// hold more, never admit what a pause holds. Seeded from the engine
    /// metadata KV at startup and persisted on every change by
    /// `handle_update_dispatch_focus`.
    #[builder(default)]
    dispatch_focus: std::sync::Mutex<boss_protocol::DispatchFocus>,
    /// Why the persisted focus set could not be restored at startup, if it
    /// could not. Surfaced in the focus state until the next focus update.
    #[builder(default)]
    dispatch_focus_restore_error: std::sync::Mutex<Option<String>>,
    /// Execution ids `drain_ready_queue`'s pause gate must let through this
    /// pass even though [`Self::is_dispatch_paused`] is `true` — the
    /// in-memory, never-persisted mechanism behind the pause-only
    /// forced-dispatch override (`RequestExecutionInput::
    /// bypass_dispatch_pause`; see
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`
    /// and `coordinator/dispatch_admission.rs`). An id is inserted only
    /// after `ExecutionCoordinator::evaluate_dispatch_admission` has
    /// confirmed the pause is operator-originated and every other
    /// constraint already clears, and is always removed again (dispatched
    /// or not) by the single drain pass
    /// `dispatch_with_pause_bypass` awaits — so membership never outlives
    /// one request, and the DB row itself never records that an override
    /// happened. This is deliberately NOT a `work_executions` column: the
    /// design's "Persistence" note is explicit that force must leave no
    /// durable badge on the row.
    #[builder(default)]
    dispatch_pause_bypass_execution_ids: std::sync::Mutex<std::collections::HashSet<String>>,
    /// One-dispatch `--host` routes. Kept out of `work_executions` so they
    /// cannot overwrite or clear the durable pin escape hatch.
    ///
    /// Process-local and best-effort, not a durable pin: it does NOT
    /// survive an engine restart. An execution still `ready` (dispatch
    /// paused, no free slot, a restart landing mid-queue, ...) when the
    /// engine comes back up loses its `--host` constraint and is placed
    /// by ordinary (unconstrained) host selection on the next drain, with
    /// no error or notice — this is a known limitation of keeping the
    /// constraint in memory rather than on the execution row. Entries are
    /// removed on the paths internal to dispatch that can fire while a
    /// request-scoped host is still pinned: successful dispatch
    /// (`schedule_execution`'s `start_execution_run_on_host` success arm),
    /// the ineligible-requested-host cancel, any pre-start-failure cancel
    /// (host adapter build, `cube repo ensure`, workspace lease, cube
    /// change create, `start_execution_run`), and the pause-override
    /// no-residue refusal — and only when the clearing cancel itself
    /// succeeds; a failed cancel deliberately leaves the entry in place so
    /// a retry cannot land unpinned. It is only ever read (never
    /// destructively taken) during selection itself
    /// (`select_host_for_execution`), so a mid-dispatch failure cannot
    /// silently lose the constraint before the retry decision is made.
    /// An execution cancelled through an external path instead (e.g.
    /// `bossctl executions cancel` / `work cancel`) is NOT cleared here:
    /// the entry is left behind for the process lifetime. That leak is
    /// harmless — execution ids are unique, so a stale entry can never
    /// bind to another execution — but it does mean this map is not
    /// guaranteed empty for every terminal execution.
    #[builder(default)]
    pub(crate) requested_host_ids: std::sync::Mutex<HashMap<String, String>>,
    /// Startup capability gate for the local tmux runtime. Unlike the
    /// operator/breaker pause state this is not user-resumable: a worker
    /// cannot be dispatched until the engine has recorded a passing probe.
    #[builder(default)]
    dispatch_preflight_block_reason: std::sync::Mutex<Option<String>>,
    /// `true` from engine startup until the local host's capability probe
    /// has written its result. Startup clears the local host's stale `auto`
    /// capability rows and then probes in the background so the frontend
    /// socket can bind first; while this is set, `drain_ready_queue` holds
    /// every execution instead of failing it with "driver discovery has
    /// not run". Distinct from `dispatch_preflight_block_reason` so lifting
    /// this hold can never lift a failed tmux preflight. See
    /// `boss_engine::host_registry::discover_local_capabilities` and the
    /// app crate's startup path in `engine/app/src/app/server.rs`.
    #[builder(default)]
    local_capability_discovery_pending: AtomicBool,
    /// `true` from engine startup until tmux adoption and the boot-only
    /// reconcile have finished. Independent of
    /// `local_capability_discovery_pending` so a completed capability probe
    /// cannot `kick()` the scheduler into claiming a ready row that
    /// `release_stale_claimed_executions` would then revert. See
    /// [`ExecutionCoordinator::set_startup_recovery_pending`].
    #[builder(default)]
    startup_recovery_pending: AtomicBool,
    /// Global automation-pause flag — independent of `dispatch_paused`. When
    /// `true`: `drain_ready_queue` holds every execution bound for the
    /// automation pool (see [`Self::execution_targets_automation_pool`]),
    /// and `boss_engine::automation_triage::EngineTriageDispatcher::fire` refuses
    /// to start a new triage pass (both the scheduler's and `boss automation
    /// run`'s fire path go through that one seam). Already-claimed automation
    /// workers are unaffected. Seeded from the `automation_paused` metadata
    /// key at engine startup; persisted there on every toggle so the pause
    /// survives an engine restart. See [`FrontendRequest::SetAutomationPaused`]
    /// (`boss_protocol`) for why this is deliberately a separate switch from
    /// `dispatch_paused` rather than folded into it.
    #[builder(default)]
    automation_paused: AtomicBool,
    /// Epoch seconds when automation was last paused. Zero means "not
    /// paused". Seeded at startup from `automation_paused_since_epoch_s` in
    /// `state.db`.
    #[builder(default)]
    automation_paused_since_epoch_s: AtomicU64,
    /// Why automation is currently paused. Same non-anonymity guarantee as
    /// [`Self::dispatch_paused_reason`]: `None` iff `automation_paused` is
    /// `false`, `Some` iff it is `true` — [`Self::pause_automation`] takes
    /// a required [`PauseReason`], and [`Self::resume_automation`] always
    /// clears it.
    #[builder(default)]
    automation_paused_reason: std::sync::Mutex<Option<String>>,
    /// Live per-slot worker registry, used by the lease-time occupancy
    /// guard to refuse leasing a workspace that is still the cwd of a
    /// tracked, live worker process (defect 3 — belt-and-suspenders
    /// against the duplicate-dispatch shared-workspace incident). `None`
    /// in tests that don't wire it; production installs it via
    /// [`Self::set_live_worker_states`]. When absent the guard fails open
    /// (the historical no-check behaviour).
    live_worker_states: Option<Arc<dyn LiveWorkerLiveness>>,
    /// Workspace IDs refused by the occupancy guard, keyed by execution id.
    /// When cube hands us a workspace that the engine's live-worker registry
    /// knows is still occupied, we release the lease and record the workspace
    /// here so the *next* `cube workspace lease` call passes `--exclude` and
    /// skips it — breaking the livelock where the same occupied-but-"free"
    /// workspace is re-offered on every retry. Lives in memory only (no DB
    /// schema change needed); clears on engine restart, which is acceptable
    /// because at worst we refuse once more and re-populate the set.
    #[builder(default = Mutex::new(HashMap::new()))]
    refused_workspaces: Mutex<HashMap<String, Vec<String>>>,
    /// Ceiling used by the interactive-pool concurrency cap in
    /// `drain_ready_queue`. Defaults to [`MAX_CONCURRENT_INTERACTIVE_WORKERS`].
    /// Live-settable via [`Self::set_max_concurrent_interactive_workers`]
    /// (an `AtomicUsize` so it can change on a shared `&self`, mirroring
    /// `dispatch_paused`); `app.rs` seeds it from `state.db` at startup and
    /// `bossctl dispatch concurrency --set N` changes it at runtime. Tests
    /// that exercise automation spillover/preemption at small pool sizes
    /// raise it via [`Self::with_max_concurrent_interactive_workers`] so the
    /// cap doesn't collide with the path under test.
    #[builder(default = AtomicUsize::new(MAX_CONCURRENT_INTERACTIVE_WORKERS))]
    max_concurrent_interactive_workers: AtomicUsize,
    /// Change notifier for the four pause flags above (`dispatch_paused` /
    /// `automation_paused` and their since/origin/reason companions). Every
    /// state-changing [`Self::pause_dispatch`] / [`Self::resume_dispatch`] /
    /// [`Self::pause_automation`] / [`Self::resume_automation`] call bumps
    /// the generation counter; [`Self::subscribe_pause_state`] hands out
    /// receivers.
    ///
    /// This is keyed to the **state transition**, deliberately not to any
    /// caller: every pauser — the `Set*Paused` RPC handlers, the
    /// spawn-capability circuit breaker
    /// (`boss_engine::spawn_health::trip_spawn_capability_circuit`), or any
    /// future programmatic one — is observed by construction and none of
    /// them needs to fire a notification itself. See
    /// `ServerState::spawn_pause_state_health_broadcaster`.
    ///
    /// A `watch` (not the engine [`EventBus`]) because this is
    /// latest-state-wins with no payload to lose: a subscriber that misses
    /// two rapid toggles still re-reads current state and pushes one
    /// correct snapshot, and the channel needs no opt-in flag or filter
    /// wiring to be live in every build.
    #[builder(default = tokio::sync::watch::channel(0).0)]
    pause_state_changed: tokio::sync::watch::Sender<u64>,
    /// Consecutive pre-start spawn failures per (driver, worker kind), fed
    /// by both arms of [`Self::run_execution`]'s spawn outcome and read by
    /// the engine health report. Visibility only — nothing in dispatch
    /// consults it. See `boss_engine::pre_start_streak`.
    #[builder(default)]
    pre_start_streaks: Arc<PreStartStreakTracker>,
    /// Per-repo bound on concurrent cube workspace-lease attempts. Drain
    /// takes a permit before claiming a slot so a lease storm cannot fill
    /// the interactive pool. Defaults to
    /// [`MAX_CONCURRENT_LEASE_ATTEMPTS_PER_REPO`]. Skipped on the builder
    /// because [`lease_limiter::RepoLeaseLimiter`] is crate-private; tests
    /// override via [`Self::with_max_concurrent_leases_per_repo`].
    #[builder(skip = lease_limiter::RepoLeaseLimiter::new(MAX_CONCURRENT_LEASE_ATTEMPTS_PER_REPO))]
    pub(crate) repo_lease_limiter: lease_limiter::RepoLeaseLimiter,
    /// Bound on workers starting through the drain or explicit launches when
    /// `worker_start_pacing` is on. Freed when the runner reports the worker up;
    /// main starts leave headroom for the other pools.
    #[builder(skip = start_pacer::StartPacer::new(
        start_pacer::MAX_CONCURRENT_WORKER_STARTS,
        start_pacer::MAX_WORKER_START_HOLD
    ))]
    pub(crate) start_pacer: start_pacer::StartPacer,
    /// Outer bound on a single `cube workspace lease` invocation. Defaults
    /// to [`CUBE_LEASE_TIMEOUT`]. Tests override via
    /// [`Self::with_cube_lease_timeout`] so a hang can fire without waiting
    /// 90s.
    #[builder(default = CUBE_LEASE_TIMEOUT)]
    cube_lease_timeout: Duration,
    /// Executions whose `run_execution` task is currently driving a spawn.
    /// After a restart this is empty even if the rows are still `running`.
    #[builder(skip = std::sync::Mutex::new(DrivingRuns::default()))]
    driving_runs: std::sync::Mutex<DrivingRuns>,
    /// Single-flight latch for the in-doubt spoke sweep so the heartbeat can
    /// kick without waiting on a silent host.
    #[builder(default)]
    in_doubt_sweep_active: AtomicBool,
    /// Read-only connection the heartbeat's queued-display pass reads
    /// through, opened on first use. See [`Self::queued_display_db`].
    #[builder(skip)]
    queued_display_reader: std::sync::OnceLock<Arc<WorkDb>>,
    /// Per-execution in-doubt retry/dispatch pass starts, including local
    /// failures that never send a host command. Tests wait on these so a
    /// no-budget-spend assertion cannot pass without a real pass.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(skip = Default::default())]
    spoke_pass_starts: std::sync::Mutex<HashMap<String, u64>>,
    /// Matching completions (parking, result update, or local-error return).
    #[cfg(any(test, feature = "test-support"))]
    #[builder(skip = Default::default())]
    spoke_pass_completions: std::sync::Mutex<HashMap<String, u64>>,
    /// Heartbeat loop iterations that have started (after the opening sleep).
    /// Tests wait on this so virtual-time advances cannot race the first beat.
    #[cfg(any(test, feature = "test-support"))]
    #[builder(default)]
    heartbeat_beats: AtomicU64,
    /// Consumed by the next claimed-status lookup in a forced-dispatch wait.
    /// Tests inject a read failure while the row is still `claimed`.
    #[builder(skip = Default::default())]
    forced_execution_lookup_error: std::sync::Mutex<Option<String>>,
}

/// Narrow, test-only control handle over an [`ExecutionCoordinator`].
///
/// Production callers must never construct or use this handle; repository
/// boundary checks restrict access to `testonly` fixture adapters.
#[doc(hidden)]
pub struct CoordinatorFixtureControl<'a> {
    coordinator: &'a Arc<ExecutionCoordinator>,
}

impl CoordinatorFixtureControl<'_> {
    /// Run one pass over the ready queue.
    pub async fn drain_ready_queue(&self) -> DrainOutcome {
        self.coordinator.drain_ready_queue().await
    }

    /// Hold a dispatch at the handoff boundary until the reservation is dropped.
    pub fn reserve_board_dispatch(&self, execution: &WorkExecution) -> crate::dispatch_inflight::DispatchReservation {
        self.coordinator
            .inflight_dispatches
            .try_reserve(execution, &self.coordinator.work_db)
            .expect("reserve fixture dispatch")
    }

    /// Enter forced dispatch at the claim step, after caller preparation.
    pub async fn force_dispatch_at_claim(
        &self,
        execution_id: &str,
        input: boss_protocol::RequestExecutionInput,
        admission: DispatchAdmission,
    ) -> Result<()> {
        self.coordinator
            .force_dispatch_at_claim(execution_id, input, admission)
            .await
    }

    /// Make the next claimed-status lookup in a forced-dispatch wait fail with
    /// `error` while the execution row is still `claimed`.
    pub fn fail_next_claimed_status_lookup(&self, error: impl Into<String>) {
        *self
            .coordinator
            .forced_execution_lookup_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(error.into());
    }
}

impl ExecutionCoordinator {
    /// Narrow, test-only control handle over this coordinator.
    ///
    /// Production callers must never call this; repository boundary checks
    /// restrict access to `testonly` fixture adapters.
    #[doc(hidden)]
    pub fn __fixture_control(self: &Arc<Self>) -> CoordinatorFixtureControl<'_> {
        CoordinatorFixtureControl { coordinator: self }
    }
}

/// Build the `pane_spawned.details.spawn_config` object for one resolved
/// launch. Both the leased run path (`run.rs`) and the leaseless progression
/// path (`progression_spawn.rs`) emit this exact shape. The startup effort
/// backfill parses these keys, so the two writers must not drift.
fn spawn_config_event_json(spawn: &boss_engine_effort::SpawnConfig) -> serde_json::Value {
    serde_json::json!({
        "effort_level": spawn.effort_level.map(|level| level.as_str()),
        "effort_value": spawn.persisted_effort_value(),
        "effort_source": spawn.effort_source.as_str(),
        // The capability signal is what actually picked the model for any
        // classified row, so the dispatch stream has to carry it to answer
        // *why* this model — without it, an Opus spawn on a `small` row
        // looks like a bug. `null` means the row was unclassified and the
        // legacy kind-floor / effort-table path chose instead.
        "reasoning": spawn.reasoning.map(|mode| mode.as_str()),
        "model": spawn.model,
        "model_source": spawn.model_source.as_str(),
        "driver": spawn.driver,
        "driver_source": spawn.driver_source.as_str(),
        "prompt_addendum_applied": spawn.prompt_addendum.is_some(),
        // Which arm of each running experiment this launch's family was in;
        // `{}` when none was running and null when the runner does not run
        // experiments.
        "experiment_arms": spawn
            .experiment_arms
            .as_deref()
            .and_then(|arms| serde_json::from_str::<serde_json::Value>(arms).ok()),
    })
}

/// Build the durable launch record for `execution_id` from a resolved spawn.
/// Shared by the leased and progression spawn paths so the persisted tuple
/// stays identical to the `spawn_config` event payload.
fn launch_record<'a>(
    execution_id: &'a str,
    spawn: &'a boss_engine_effort::SpawnConfig,
) -> crate::work::ExecutionLaunchRecord<'a> {
    crate::work::ExecutionLaunchRecord::builder()
        .execution_id(execution_id)
        .driver(&spawn.driver)
        .model(&spawn.model)
        .maybe_effort_level(spawn.effort_level)
        .maybe_effort_value(spawn.persisted_effort_value())
        .effort_source(spawn.effort_source.as_str())
        .maybe_experiment_arms(spawn.experiment_arms.as_deref())
        .build()
}

mod allocation_refusal;
mod blocked_workspace;
mod config;
mod dispatch_admission;
mod dispatch_permits;
mod execution;
mod launch;
mod lease_limiter;
mod permanent_start_failure;
mod predecessor_hold;
mod preserved_work;
mod progression_spawn;
mod queued_display_refresh;
mod run;
mod scheduler;
mod spoke_in_doubt;
mod start_pacer;
pub use start_pacer::{MAX_CONCURRENT_WORKER_STARTS, RESERVED_NON_MAIN_STARTS};
mod unexplained_wait;
use unexplained_wait::UnexplainedWaitWatch;

pub use config::{LOCAL_CAPABILITY_DISCOVERY_PENDING_REASON, STARTUP_RECOVERY_PENDING_REASON};
pub use dispatch_admission::{PauseBypassOutcome, pause_bypass_decision};
pub use launch::{BoardLaunchOutcome, ForcedDispatchRefusal};
pub use run::PANE_SPAWN_FAILED_ATTENTION_KIND;
pub use scheduler::ANSWER_AGENT_READY_AGE_ATTENTION_KIND;

/// Copy a [`crate::cube_commands::CubeCliError`]'s structured exit code +
/// stderr into a dispatch-event `details` object when the failure was a
/// non-zero cube CLI exit (the anaplian failure-mode A: cube granted the
/// lease then a setup step exited non-zero). No-op for any other error —
/// a local timeout, a plain `anyhow!` from a test fake — so the field set
/// stays additive. Walks the error chain so a future `.context(…)` wrap
/// doesn't hide the typed cause.
fn augment_details_with_cube_cli_error(details: &mut serde_json::Value, err: &anyhow::Error) {
    let Some(cube_err) = err
        .chain()
        .find_map(|source| source.downcast_ref::<crate::cube_commands::CubeCliError>())
    else {
        return;
    };
    let Some(obj) = details.as_object_mut() else {
        return;
    };
    obj.insert(
        "cube_exit_code".to_owned(),
        match cube_err.exit_code {
            Some(code) => serde_json::json!(code),
            None => serde_json::Value::Null,
        },
    );
    // Clip so a step that dumps a large trace can't bloat the JSONL line.
    obj.insert(
        "cube_stderr".to_owned(),
        serde_json::json!(cube_err.clipped_stderr(2000)),
    );
    obj.insert("cube_host".to_owned(), serde_json::json!(cube_err.host));
}

/// The owning project id for capability-requirement lookup, if any. A
/// project is its own subject; a product has none.
fn work_item_project_id(item: &WorkItem) -> Option<String> {
    match item {
        WorkItem::Project(p) => Some(p.id.clone()),
        WorkItem::Task(t) | WorkItem::Chore(t) => t.project_id.clone(),
        WorkItem::Product(_) => None,
    }
}

/// Render a one-line, human-readable summary of why no host was eligible,
/// for the no-eligible-host pre-start failure / attention item.
///
/// When every considered host is missing the same required driver, lead
/// with an explicit "no enabled host has driver X" so an operator reading
/// the queue never has to decode per-host capability lists to see the
/// hold reason.
fn summarize_ineligibility(report: &[boss_execution_contracts::Eligibility], required_driver: Option<&str>) -> String {
    use IneligibilityReason as R;
    if report.is_empty() {
        return "no hosts are registered".to_owned();
    }
    let driver_cap = required_driver.map(driver_capability);
    let per_host: Vec<String> = report
        .iter()
        .map(|h| {
            let disabled = h.reasons.iter().any(|r| matches!(r, R::Disabled));
            let reasons: Vec<String> = h
                .reasons
                .iter()
                .filter_map(|r| match r {
                    R::Disabled => Some("disabled".to_owned()),
                    R::NoFreeSlots => Some("no free slots".to_owned()),
                    R::NotSelectedHost => Some("not the requested/pinned host".to_owned()),
                    R::DriverRequiresLocalHost => Some(match required_driver {
                        Some(driver) => format!("driver {driver} requires a local host"),
                        None => "the driver requires a local host".to_owned(),
                    }),
                    R::DriverProbeNotRun => {
                        if disabled {
                            return None;
                        }
                        if h.host_id == "local" {
                            Some("driver discovery has not run; restart Boss".to_owned())
                        } else {
                            Some(format!(
                                "driver discovery has not run; run `bossctl hosts probe {}`",
                                h.host_id
                            ))
                        }
                    }
                    R::MissingCapabilities(missing) => {
                        // Prefer a driver-specific phrase when the only
                        // missing cap is the required driver so the hold
                        // names the binary an operator must install.
                        if let (Some(cap), Some(driver)) = (driver_cap.as_deref(), required_driver)
                            && missing.len() == 1
                            && missing.iter().any(|m| m == cap)
                        {
                            return Some(format!("missing driver {driver}"));
                        }
                        Some(format!("missing capabilities [{}]", missing.join(", ")))
                    }
                })
                .collect();
            format!("{}: {}", h.host_id, reasons.join(", "))
        })
        .collect();
    let detail = per_host.join("; ");
    // When the driver is the distinguishing constraint and no host is
    // eligible, put the operator-facing hold reason first.
    if let Some(driver) = required_driver {
        let all_miss_driver = report.iter().all(|h| {
            !h.eligible
                && !h.reasons.iter().any(|r| matches!(r, R::DriverProbeNotRun))
                && h.reasons.iter().any(|r| match r {
                    R::MissingCapabilities(missing) => missing.iter().any(|m| m == &driver_capability(driver)),
                    _ => false,
                })
        });
        let any_enabled = report
            .iter()
            .any(|h| !h.reasons.iter().any(|r| matches!(r, R::Disabled | R::NotSelectedHost)));
        if all_miss_driver && any_enabled {
            return format!("no enabled host has driver {driver}; {detail}");
        }
    }
    detail
}

/// One failing-check record after parsing `ci_remediations.failed_checks`
/// back from JSON. Mirrors `ci_watch::FailedCheckRecord` on the read side;
/// kept here as a separate owned type so the coordinator doesn't depend
/// on ci_watch's private serialization shape.
#[cfg(test)]
#[derive(Debug, serde::Deserialize)]
struct FailedCheckJson {
    conclusion: String,
    provider: String,
    #[serde(default)]
    provider_job_id: Option<String>,
}

/// Pick the worst-failing entry from a JSON-encoded `failed_checks`
/// list. Worst-first ordering per design §"pre-spawn fetch": FAILURE >
/// TIMED_OUT > CANCELLED > everything else. Returns `None` when the
/// JSON is empty / malformed / has no entry with an identifiable
/// provider job id at all.
#[cfg(test)]
fn pick_worst_failing_check(failed_checks_json: &str) -> Option<FailedCheckJson> {
    let parsed: Vec<FailedCheckJson> = serde_json::from_str(failed_checks_json).ok()?;
    if parsed.is_empty() {
        return None;
    }
    parsed.into_iter().min_by_key(|c| match c.conclusion.as_str() {
        "FAILURE" => 0,
        "TIMED_OUT" => 1,
        "CANCELLED" => 2,
        "STARTUP_FAILURE" => 3,
        _ => 4,
    })
}

/// Why `drain_ready_queue` returned. Re-entering the outer scheduler
/// loop immediately is fine for `QueueEmpty` (the post-drain wakeup
/// check decides whether to actually re-loop); `PoolExhausted` is
/// also fine because the post-`release_worker` `kick()` will spawn a
/// fresh scheduler anyway, and we only re-loop here when
/// `scheduling_pending` was raised after we started this drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// No more `ready` rows in the database.
    QueueEmpty,
    /// Found a `ready` row but the worker pool had no idle slot;
    /// deferred to whoever releases a worker next.
    PoolExhausted,
}

fn execution_task_summary(execution: &WorkExecution, work_item: &WorkItem) -> String {
    let summary = match work_item {
        WorkItem::Product(product) => format!("{} {}", execution.kind, product.name),
        WorkItem::Project(project) => format!("{} {}", execution.kind, project.name),
        WorkItem::Task(task) | WorkItem::Chore(task) => format!("{} {}", execution.kind, task.name),
    };
    // Cube persists this identity as last_task on release. Names alone cannot
    // establish that a later dirty lease still contains this execution's work.
    format!("{} {summary}", execution.id)
}

fn execution_change_title(execution: &WorkExecution, work_item: &WorkItem) -> String {
    match work_item {
        WorkItem::Product(product) => format!("{}: {}", execution.kind, product.name),
        WorkItem::Project(project) => format!("{}: {}", execution.kind, project.name),
        WorkItem::Task(task) | WorkItem::Chore(task) => {
            format!("{}: {}", execution.kind, task.name)
        }
    }
}

/// Does `repo`'s cube pool config look like the auto-provisioned
/// defaults that `cube repo ensure` writes when a brand-new origin
/// turns up — i.e. nothing the operator has customised?
///
/// The check is conservative: every field has to look default. If any
/// of `main_branch`, `workspace_root`, `workspace_prefix`, or `source`
/// has been touched, we trust the operator and stay silent. The
/// advisory exists to nudge users who never noticed cube auto-cloned
/// into `~/.local/share/cube/workspaces`; once they run
/// `cube repo add` the next probe sees customised fields and the item
/// no longer surfaces.
pub fn repo_has_default_pool_config(repo: &CubeRepoSummary) -> bool {
    if repo.main_branch != "main" {
        return false;
    }
    if repo.source.is_some() {
        return false;
    }
    let expected_prefix = format!("{}-agent-", repo.repo_id);
    if repo.workspace_prefix != expected_prefix {
        return false;
    }
    workspace_root_is_cube_default(&repo.workspace_root)
}

/// Heuristic for "cube auto-provisioned this `workspace_root`". The
/// engine can't directly ask cube what its data dir is, so we compare
/// against cube's documented defaults: `$CUBE_DATA_DIR/workspaces`,
/// `$XDG_DATA_HOME/cube/workspaces`, or `~/.local/share/cube/workspaces`.
/// Anything else — including the `~/Documents/dev/workspaces` layout
/// the workspace rules recommend — is treated as customised.
fn workspace_root_is_cube_default(workspace_root: &Path) -> bool {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("CUBE_DATA_DIR") {
        candidates.push(PathBuf::from(path).join("workspaces"));
    }
    if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
        candidates.push(PathBuf::from(path).join("cube/workspaces"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/share/cube/workspaces"));
    }
    candidates.iter().any(|candidate| candidate == workspace_root)
}

/// Body for the `repo_cold_pool` advisory. Mirrors the design doc Q6
/// recommendation block so the user gets the exact `cube repo ensure`
/// invocation, pre-filled with this repo's origin.
fn cold_repo_attention_body(repo: &CubeRepoSummary) -> String {
    format!(
        "First dispatch against `{repo_id}` ({origin}).\n\
         Cube auto-provisioned a pool at `{workspace_root}` with prefix `{prefix}`.\n\n\
         To re-register with a non-default origin, run:\n\n\
         ```\n\
         cube repo ensure --origin {origin}\n\
         ```\n\n\
         Each pool has a configurable workspace count (concurrent workers per repo). \
         For multi-repo products this matters — see \
         `tools/boss/docs/designs/multi-repo-work-modeling.md` Q6. This item is \
         advisory; dispatch is proceeding with cube defaults.",
        repo_id = repo.repo_id,
        origin = repo.origin,
        workspace_root = repo.workspace_root.display(),
        prefix = repo.workspace_prefix,
    )
}

#[cfg(test)]
mod unit_tests;

impl<S: execution_coordinator_builder::IsComplete> ExecutionCoordinatorBuilder<S> {
    /// Register lifecycle metrics before exposing the completed coordinator.
    pub fn build(self) -> ExecutionCoordinator {
        let coordinator = self.build_inner();
        coordinator
            .lifecycle
            .register_answer_agent_metrics(&coordinator.metrics);
        coordinator
    }
}
