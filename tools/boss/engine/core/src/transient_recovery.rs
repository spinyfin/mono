//! Engine-owned reconciler that auto-recovers workers wedged by a
//! *transient* Claude API error.
//!
//! ## The failure this closes
//!
//! Boss launches each worker as an **interactive** `claude` session in
//! a tmux pane (`runner.rs`: a PTY launcher that delivers the brief over stdin
//! with no `--print`). When claude exhausts its own internal retries on
//! a transient API error — "API Error: The socket connection was closed
//! unexpectedly", `overloaded_error`, a 5xx, a 429, a request timeout —
//! it prints the error, ends the turn, and returns to its REPL. The
//! events socket reports the turn-ending `Stop` as parked — `WaitingForInput`
//! for an awaiting-input-capable worker with no declared wait, otherwise
//! `Idle` — so the worker *looks done* while actually being wedged mid-chore. The
//! dead-PID sweep can't see it (the process is alive); the completion
//! path can't see it (no PR, no clean finish). Recovery detects the
//! trailing error and resumes the stalled work.
//!
//! ## Design: nudge-first, orphan+respawn as fallback
//!
//! On a transient API error the worker's `claude` process stays alive
//! at its REPL — it printed the error, ended the turn, and returned to
//! its prompt. For this alive-but-idle case the cheap first recovery is
//! a runtime nudge ("your previous turn ended on a transient API error;
//! please retry the last step") injected via the same channel as
//! `bossctl agents send`. Full orphan+respawn (a fresh `claude` process
//! that continues the work from what the stalled run left unpublished) is
//! reserved for cases where the worker is actually dead, the nudge did not
//! clear the error by the next sweep, or the error is permanent.
//!
//! Each pass, for every non-actively-working worker slot whose backing
//! execution is old enough ([`RECOVERY_GRACE_SECS`]):
//!
//!   1. Read the worker's transcript tail — the authoritative signal.
//!      The execution's driver normalises the native dialect and
//!      [`crate::driver::AgentDriver::extract_error_from_transcript`]
//!      returns the halting API-error text **only if it is the last
//!      meaningful entry** (if the worker did any work after the error it
//!      recovered on its own and we leave it alone). Drivers that do not
//!      recognise a halting error (Codex, Grok) return `None` even when
//!      normalised assistant prose would match the shared extractor.
//!      We never trust the `Idle` hook alone — it can't distinguish
//!      "finished cleanly" from "wedged on an error."
//!   2. Classify the error through the resolved driver's
//!      [`crate::driver::AgentDriver::classify_error`] and apply
//!      the bounded-retry policy
//!      ([`crate::transient_error::RecoveryPolicy`]).
//!   3. **Nudge** (transient, under cap, worker alive and idle, not
//!      already nudged this session): send a runtime message into the
//!      existing `claude` REPL asking it to retry. If the nudge fails
//!      (send error, unknown slot, etc.) fall through to orphan+respawn.
//!      On the next sweep if the error is still the last entry,
//!      increment the attempt counter and proceed to orphan+respawn.
//!   4. **Resume** (transient, under the cap, not nudgeable): confirm pane
//!      teardown, then preserve unpublished work and release the cube lease
//!      through [`crate::workspace_lease_release::release_lease_after_inferred_death`].
//!      An unconfirmed teardown leaves the execution live for reconciliation
//!      and retry. Once teardown is confirmed, one transaction orphans the
//!      execution and inserts a `ready` successor with the incremented retry
//!      count and backoff (reusing any successor a concurrent reconciler has
//!      inserted), whether or not the release completed. A release that
//!      completes lets the successor restore the `preserved/<execution>` tip
//!      onto any free workspace at once. A release that is kept or refused
//!      leaves the now-terminal predecessor holding its lease, and dispatch
//!      holds the successor until the responsible reconciler finishes the
//!      release: the leftover-lease sweep for local runs, and
//!      `remote_lease_reconcile` for runs on a remote host (the host's adapter
//!      is passed here too, so an unoccupied remote workspace is released
//!      immediately). A remote run with no recorded worker pid cannot be
//!      probed by that reconciler, so a release that does not complete raises
//!      an inspection attention item instead of holding silently. If the
//!      predecessor was settled some other way (cancelled, completed) while
//!      its work was being preserved, no successor is created. Preservation
//!      failure raises an inspection attention item before releasing the
//!      lease, so missing work is explicit.
//!   5. **Escalate** (permanent / unrecognised / retry cap reached):
//!      raise a `WorkAttentionItem` and stop. The orphan-active sweep
//!      excludes work items with an open recovery attention item
//!      (`list_orphan_active_candidates`), so a non-retryable failure is
//!      not blindly re-dispatched. Same confirmed-teardown gate as
//!      resume: the slot is not advertised free while the app may still
//!      host the pane.
//!
//! ## Verifying continuation, not just dispatch
//!
//! A nudge or an orphan+respawn is a bare resume: the CLI comes up (or a
//! runtime message is injected) but that alone is not proof the worker
//! is actually doing anything — a resumed session can itself park with
//! no activity (e.g. it hits a permission/notification prompt before
//! ever processing a turn). Left undetected, that reads as `{resumed:
//! 1}` "success" forever, because
//! [`crate::transient_error::extract_worker_error`] only recognises a
//! *trailing API error*; an empty, inert transcript matches neither
//! "errored" nor "recovered," so the old logic just skipped it
//! (`no_error_skipped`) on every later pass too.
//!
//! Every pass, executions with `transient_failure_count > 0` (i.e. this
//! execution is itself the product of an earlier auto-resume) are also
//! checked with [`crate::transient_error::transcript_shows_no_activity`].
//! If the transcript is still empty of any progress or error entry past
//! the grace period, the sweep treats that exactly like a fresh
//! transient error: it re-runs the same nudge → orphan+respawn →
//! escalate decision using the execution's *existing*
//! `transient_failure_count` as `prior_attempts`. This closes two gaps
//! at once: the attempt counter is consumed by a verified-failed
//! recovery instead of being abandoned after one optimistic pass, and a
//! resume that never actually continued eventually escalates for human
//! attention instead of sitting `waiting_for_input` until an unrelated
//! sweep reaps it.
//!
//! ## No infinite loop
//!
//! The retry cap and exponential backoff live in
//! [`crate::transient_error::RecoveryPolicy`]; after the cap the sweep
//! escalates instead of resuming. The incremented
//! `transient_failure_count` is carried across resume executions, so the
//! cap holds across the whole chain, not per-execution. A nudge does NOT
//! consume a retry slot — the orphan+respawn cap stays at 3 — but each
//! execution only gets one nudge attempt per engine session before the
//! sweep falls back to orphan+respawn.

mod kiro_credit_recovery;
mod provider_requeue;

pub use kiro_credit_recovery::CreditRecoveryThrottle;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use boss_event_bus::Event;
use serde_json::Value;

use boss_execution_contracts::{CubeClient, PaneReleaseOutcome};
use boss_protocol::{LiveWorkerState, WorkExecution, WorkerActivity};

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use crate::driver::{AgentDriver, WorkerErrorClass};
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::transient_error::{
    ErrorClass, EscalateReason, RecoveryDecision, RecoveryPolicy, extract_worker_error, transcript_shows_no_activity,
};
use crate::work::{ATTENTION_KIND_RECOVERY_EXHAUSTED, ATTENTION_KIND_RECOVERY_PERMANENT, ProviderLimitRequeue, WorkDb};
use crate::workspace_lease_release::{
    LeaseReleaseOutcome, PaneStatus, WorkspaceOccupancy, release_lease_after_inferred_death_with,
};
use boss_execution_contracts::HostAdapterProvider;

/// How often the sweep runs.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

/// Skip executions whose `started_at` is within this many seconds (or
/// not yet recorded). Guards against acting on a worker that just
/// spawned or just hit a blip claude may still be retrying internally —
/// the transcript only carries the *final* API error after claude gives
/// up, but the grace keeps us from racing a fresh dispatch.
pub const RECOVERY_GRACE_SECS: i64 = 60;

/// Only the tail of the transcript matters (we want the last entry).
/// Reading a bounded suffix keeps the sweep cheap even for multi-MB
/// transcripts. `pub(crate)` so `events_socket`'s hook-ingress publisher
/// can apply the same bound when checking for a trailing API error at
/// `Stop`-hook time (see [`crate::events_socket::publish_hook_derived_events`]).
pub(crate) const TRANSCRIPT_TAIL_MAX_BYTES: u64 = 256 * 1024;

/// Clip error strings to this many bytes before putting them on a
/// dispatch event or attention item.
const ERROR_CLIP_BYTES: usize = 240;

/// Inject text into a live worker's REPL without tearing it down.
/// The recovery sweep uses this to nudge an idle-but-wedged worker
/// before falling back to the heavier orphan+respawn path.
#[async_trait]
pub trait WorkerNudger: Send + Sync {
    async fn nudge_worker(&self, run_id: &str, text: String) -> Result<(), String>;

    /// Resume a corroborated turn failure through the driver's admission control.
    /// Skip interruption when cancellation was already sent or the failure must
    /// only be retried at its observed idle prompt.
    async fn resume_failed_turn_worker(&self, run_id: &str, text: String, _skip_interrupt: bool) -> Result<(), String> {
        self.nudge_worker(run_id, text).await
    }

    /// End a still-looping native turn so an in-place credit resume can admit.
    async fn interrupt_credit_worker(&self, _run_id: &str) -> Result<(), String> {
        Ok(())
    }

    /// Read the current visible pane for drivers whose interactive failures
    /// are not always written to their native transcript.
    async fn capture_worker(&self, _run_id: &str) -> Result<String, String> {
        Err("pane capture unavailable".into())
    }

    /// Push the current `LiveWorkerState` snapshot to UI subscribers
    /// (the macOS app's Agents tab, `bossctl agents list --json` topic
    /// subscribers, …). Called after a direct registry write — e.g.
    /// [`LiveWorkerStateRegistry::set_recovery_status`] — that bypasses
    /// the normal hook-driven `apply_event` + broadcast path, so the
    /// recovery banner shows up promptly instead of waiting for the
    /// next unrelated broadcast. Default no-op keeps
    /// [`NoopWorkerNudger`] and other test doubles trivial.
    async fn broadcast_live_states(&self) {}
}

/// Tears down a recovered worker's tmux pane and hands the pool slot back
/// only when that teardown is confirmed.
///
/// Production wires this to `boss_engine::app::ServerState::release_worker_pane`,
/// the same confirmed-teardown path completion / stale-worker / spawn-ack
/// already use. Callers must **not** also
/// [`ExecutionCoordinator::release_worker_and_kick`]: that is how this
/// sweep used to advertise a slot free while the tmux pane was still live,
/// poisoning it `SlotBusy` until restart. Confirmed release (or an
/// already-released reply) frees the slot; a deadline expiry, transport
/// error, unexpected response, or absent app session is unconfirmed and
/// the claim stays held.
#[async_trait]
pub trait TransientRecoveryReaper: Send + Sync {
    /// Tear down the worker's tmux pane (if any) for `execution_id` and
    /// release resources only once that teardown is confirmed. Idempotent:
    /// a slot with no pane is a no-op.
    ///
    /// Reports whether the worker is confirmed gone. Only
    /// [`PaneReleaseOutcome::Reaped`] lets the caller preserve the run's
    /// work and return its cube workspace lease; on
    /// [`PaneReleaseOutcome::NoLiveWorker`] (nothing was mapped to reap, which
    /// includes a worker still mid-spawn) the lease must stay put.
    async fn reap_worker(&self, execution_id: &str) -> PaneReleaseOutcome;
}

/// Collaborators of the transient-recovery loop that reach live workers and
/// the cube workspaces they hold.
pub struct RecoveryWorkers {
    pub nudger: Arc<dyn WorkerNudger>,
    pub reaper: Arc<dyn TransientRecoveryReaper>,
    /// Cube registry and lease operations, used to preserve a resumed run's
    /// work and return its workspace lease once its pane is gone.
    pub cube_client: Arc<dyn CubeClient>,
    /// Resolves the owning host's adapter, so a remote run's workspace can be
    /// probed and its lease released from here.
    pub host_adapters: Arc<dyn HostAdapterProvider>,
}

/// No-op nudger used in tests and contexts without an app session.
/// Always returns `Err`, which causes the sweep to fall through to
/// the orphan+respawn path — preserving pre-nudge test behaviour.
pub struct NoopWorkerNudger;

#[async_trait]
impl WorkerNudger for NoopWorkerNudger {
    async fn nudge_worker(&self, _run_id: &str, _text: String) -> Result<(), String> {
        Err("no nudger configured".into())
    }
}

/// Counts from one pass; logged at `info` when anything happened.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TransientRecoveryOutcome {
    /// Workers sent a runtime nudge (alive-idle path).
    pub nudged: usize,
    /// Workers orphaned and re-queued via the full orphan+respawn path.
    pub resumed: usize,
    pub escalated: usize,
    pub grace_skipped: usize,
    pub no_error_skipped: usize,
}

impl TransientRecoveryOutcome {
    fn has_activity(&self) -> bool {
        self.nudged > 0 || self.resumed > 0 || self.escalated > 0
    }
}

/// Collaborators and policy shared across a transient-recovery sweep,
/// bundled so [`run_one_pass`] stays under clippy's argument-count
/// threshold. The mutable `nudged_executions` set and the injected clock
/// remain explicit parameters of [`run_one_pass`] since they are per-call
/// state rather than shared dependencies.
#[derive(bon::Builder)]
pub struct RecoveryContext<'a> {
    pub work_db: &'a WorkDb,
    pub live_states: &'a LiveWorkerStateRegistry,
    pub coordinator: Arc<ExecutionCoordinator>,
    pub dispatch_events: &'a dyn DispatchEventSink,
    pub policy: &'a RecoveryPolicy,
    pub nudger: &'a dyn WorkerNudger,
    pub reaper: &'a dyn TransientRecoveryReaper,
    pub cube_client: &'a dyn CubeClient,
    pub host_adapters: &'a dyn HostAdapterProvider,
    pub throttle: &'a std::sync::Mutex<CreditRecoveryThrottle>,
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`,
/// firing immediately on spawn. Between sweeps, `transient_error_idle` —
/// a subscription to the [`Event::TransientErrorIdle`] topic — reconciles
/// just the named execution immediately via [`run_for_execution`], so a
/// worker wedged on a transient API error gets nudged/resumed the moment
/// the hook-ingress path in `events_socket.rs` observes the trailing
/// error, instead of waiting for the next `interval` tick. The periodic
/// sweep remains the correctness backstop for any event the best-effort
/// bus drops or that predates this subscription (e.g. a worker that
/// stalled while the engine was offline).
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    live_states: Arc<LiveWorkerStateRegistry>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    workers: RecoveryWorkers,
    interval: Duration,
    mut transient_error_idle: boss_event_bus::Subscription,
) -> tokio::task::JoinHandle<()> {
    let policy = RecoveryPolicy::default();
    boss_task_scope::spawn(async move {
        // Execution IDs that received a runtime nudge this engine session.
        // On the next sweep pass, if the error is still present, we skip
        // the nudge and fall through to orphan+respawn. Keyed by the
        // original execution ID (not the replacement), so stale entries
        // from completed/orphaned executions are harmless.
        let mut nudged_executions: HashSet<String> = HashSet::new();
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let mut subscription_closed = false;
        loop {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            let cx = RecoveryContext {
                work_db: work_db.as_ref(),
                live_states: live_states.as_ref(),
                coordinator: coordinator.clone(),
                dispatch_events: dispatch_events.as_ref(),
                policy: &policy,
                nudger: workers.nudger.as_ref(),
                reaper: workers.reaper.as_ref(),
                cube_client: workers.cube_client.as_ref(),
                host_adapters: workers.host_adapters.as_ref(),
                throttle: &throttle,
            };
            let outcome = run_one_pass(&cx, &mut nudged_executions, now).await;
            if outcome.has_activity() {
                tracing::info!(
                    nudged = outcome.nudged,
                    resumed = outcome.resumed,
                    escalated = outcome.escalated,
                    "transient-recovery sweep: pass complete",
                );
            }

            // Wait for either the next full-sweep tick or a
            // TransientErrorIdle event naming one execution to reconcile
            // immediately. The event arm never resets the sweep timer —
            // a targeted reconcile is not a full pass.
            'wait: loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {
                        break 'wait;
                    }
                    event = transient_error_idle.recv(), if !subscription_closed => {
                        match event {
                            Some(Event::TransientErrorIdle { execution_id }) => {
                                let now = boss_engine_utils::epoch_time::now_epoch_secs();
                                let cx = RecoveryContext {
                                    work_db: work_db.as_ref(),
                                    live_states: live_states.as_ref(),
                                    coordinator: coordinator.clone(),
                                    dispatch_events: dispatch_events.as_ref(),
                                    policy: &policy,
                                    nudger: workers.nudger.as_ref(),
                                    reaper: workers.reaper.as_ref(),
                                    cube_client: workers.cube_client.as_ref(),
                                    host_adapters: workers.host_adapters.as_ref(),
                                    throttle: &throttle,
                                };
                                let outcome = run_for_execution(&cx, &mut nudged_executions, now, &execution_id).await;
                                if outcome.has_activity() {
                                    tracing::info!(
                                        execution_id,
                                        nudged = outcome.nudged,
                                        resumed = outcome.resumed,
                                        escalated = outcome.escalated,
                                        "transient-recovery: TransientErrorIdle event reconciled",
                                    );
                                }
                            }
                            Some(_) => {
                                tracing::warn!(
                                    "transient-recovery: transient_error_idle subscription received an \
                                     unexpected event kind (the subscribing filter should have excluded it)",
                                );
                            }
                            None => {
                                subscription_closed = true;
                                tracing::warn!(
                                    "transient-recovery: transient_error_idle subscription closed \
                                     (event bus dropped) — the periodic sweep remains the backstop",
                                );
                            }
                        }
                        // continue listening; an event reconcile is not a full sweep
                    }
                }
            }
        }
    })
}

/// Run a single recovery pass over every live worker slot. `now_epoch_secs`
/// is injected so tests can pin the clock for the grace guard.
///
/// `nudger` is used to send a runtime message into a live idle worker's
/// REPL instead of tearing it down. `nudged_executions` persists across
/// calls (owned by the spawn loop) so the sweep knows which executions
/// have already been nudged and should proceed to orphan+respawn.
pub async fn run_one_pass(
    cx: &RecoveryContext<'_>,
    nudged_executions: &mut HashSet<String>,
    now_epoch_secs: i64,
) -> TransientRecoveryOutcome {
    run_one_pass_with_occupancy(cx, nudged_executions, now_epoch_secs, None).await
}

/// Run recovery with a deterministic occupancy probe, or scan the host when absent.
pub(crate) async fn run_one_pass_with_occupancy(
    cx: &RecoveryContext<'_>,
    nudged_executions: &mut HashSet<String>,
    now_epoch_secs: i64,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) -> TransientRecoveryOutcome {
    let mut outcome = TransientRecoveryOutcome::default();
    for state in cx.live_states.snapshot() {
        process_state(cx, nudged_executions, now_epoch_secs, state, &mut outcome, occupancy).await;
    }
    outcome
}

/// Reconcile the single execution named by a `TransientErrorIdle` event,
/// bypassing the full live-worker snapshot scan. Mirrors exactly one
/// iteration of [`run_one_pass`]'s loop: same grace guard, same nudge →
/// orphan+respawn → escalate decision, and the same re-read of
/// authoritative DB state that makes duplicate or re-delivered events
/// safe — an execution the sweep or an earlier event already settled is
/// terminal by the time this runs, so [`process_state`] no-ops on it.
/// Returns an all-zero outcome if `execution_id` has no live slot (e.g.
/// the worker already tore down between the event firing and this call).
pub async fn run_for_execution(
    cx: &RecoveryContext<'_>,
    nudged_executions: &mut HashSet<String>,
    now_epoch_secs: i64,
    execution_id: &str,
) -> TransientRecoveryOutcome {
    let mut outcome = TransientRecoveryOutcome::default();
    let Some(state) = cx.live_states.snapshot().into_iter().find(|s| s.run_id == execution_id) else {
        return outcome;
    };
    process_state(cx, nudged_executions, now_epoch_secs, state, &mut outcome, None).await;
    outcome
}

/// Inspect and, if warranted, act on a single live worker slot — the
/// shared body behind both the full sweep ([`run_one_pass`]) and the
/// per-execution event reconcile ([`run_for_execution`]).
async fn process_state(
    cx: &RecoveryContext<'_>,
    nudged_executions: &mut HashSet<String>,
    now_epoch_secs: i64,
    state: LiveWorkerState,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) {
    let &RecoveryContext {
        work_db,
        live_states,
        dispatch_events,
        policy,
        nudger,
        reaper,
        cube_client,
        host_adapters,
        ..
    } = cx;
    let coordinator = cx.coordinator.clone();

    let grace_cutoff = now_epoch_secs - RECOVERY_GRACE_SECS;

    let execution_id = state.run_id.clone();
    // Working workers on other drivers retain the original early-return and
    // grace accounting. Resolve only the small driver binding first.
    if !should_inspect(state.activity)
        && work_db
            .launched_driver_slug(&execution_id)
            .ok()
            .flatten()
            .or_else(|| work_db.get_execution_driver_slug(&execution_id).ok().flatten())
            .as_deref()
            != Some("kiro")
    {
        return;
    }
    let execution = match work_db.get_execution(&execution_id) {
        Ok(e) => e,
        Err(err) => {
            tracing::warn!(execution_id, ?err, "transient-recovery: execution lookup failed");
            return;
        }
    };
    // Terminal executions are settled (completion path / dead-PID
    // sweep / a prior recovery pass handled them).
    if execution.status.is_terminal() {
        if let Err(error) = work_db.delete_metadata(&format!("kiro_credit_recovery.{execution_id}")) {
            tracing::warn!(execution_id, %error, "could not clean settled Kiro recovery");
        }
        return;
    }

    // Grace guard: don't act on a worker that only just started.
    let started_epoch = execution.started_epoch();
    match started_epoch {
        Some(t) if t < grace_cutoff => {}
        _ => {
            outcome.grace_skipped += 1;
            return;
        }
    }

    // Kiro's interactive turn failures may not emit a native Stop. Inspect
    // its specific idle-prompt evidence even if the last hook says Working.
    let network_failure =
        match kiro_credit_recovery::recover(cx, &execution, &state, now_epoch_secs, outcome, occupancy).await {
            Ok(kiro_credit_recovery::RecoveryResult::Handled) => return,
            Ok(kiro_credit_recovery::RecoveryResult::Unhandled) => None,
            Ok(kiro_credit_recovery::RecoveryResult::RetryableFailure(error)) => {
                // In-place retries are exhausted. Use the normal bounded transient
                // requeue policy, without another nudge or a provider quota hold.
                nudged_executions.insert(execution_id.clone());
                Some(error)
            }
            Err(error) => {
                tracing::warn!(execution_id, %error, "Kiro turn recovery failed; retrying next sweep");
                return;
            }
        };
    if network_failure.is_none() && !should_inspect(state.activity) {
        return;
    }

    // Ground truth: the transcript. No path → no signal → leave it
    // for the other reconcilers.
    let inspection = if let Some(error) = network_failure {
        NormalizedTranscriptInspection {
            lines: vec![],
            trailing_error: Some(error),
            driver: crate::driver_transcript::driver_for_spawned_execution(work_db, &execution_id),
        }
    } else {
        let Some(transcript_path) = work_db.latest_transcript_path(&execution_id).ok().flatten() else {
            outcome.no_error_skipped += 1;
            return;
        };
        inspect_normalized_transcript_tail(work_db, &execution_id, &transcript_path).await
    };
    let lines = inspection.lines;
    let prior_attempts = execution.transient_failure_count.max(0) as u32;

    // Two shapes of "this worker is stalled" are worth acting on:
    //
    //  1. A trailing API-error transcript entry — the classic case
    //     this module was built for.
    //  2. Verification failure: `prior_attempts > 0` means this
    //     execution IS ITSELF the product of an earlier auto-resume
    //     (nudge or orphan+respawn), and its transcript shows no
    //     activity whatsoever. A bare resume is not, by itself,
    //     proof of continuation — the CLI parks at its prompt by
    //     design, so a resumed session that never produced a single
    //     hook-visible event never actually got the continuation
    //     prompt into the model. Gating on `prior_attempts > 0` (and
    //     not just "empty transcript") keeps this from misfiring on
    //     an ordinary fresh execution that simply hasn't started
    //     yet — the grace guard above already covers that case for
    //     the common short delay, but a resume chain deserves this
    //     extra check even past grace because leaving it silently
    //     parked is exactly the bug this closes.
    let (error_text, class, worker_class, stall_reason) = match inspection.trailing_error {
        Some(text) => {
            // Route through the driver already resolved for this
            // transcript — never call a provider-specific helper
            // directly, and do not look the slug up a second time.
            // An unresolvable driver fails closed to Indeterminate
            // (bounded retry, then escalate) rather than inventing
            // Claude's table for every backend.
            let (class, worker_class) = classify_error_for_driver(inspection.driver.as_deref(), &text);
            (text, class, worker_class, "api_error")
        }
        None if prior_attempts > 0 && transcript_shows_no_activity(&lines) => (
            "auto-resume produced no worker activity: no continuation prompt reached the session".to_owned(),
            ErrorClass::Transient,
            None,
            "no_activity",
        ),
        None => {
            // No trailing API error, and either this isn't a resume
            // chain or the transcript shows real activity: worker
            // either finished cleanly or recovered on its own. Not
            // ours to touch.
            outcome.no_error_skipped += 1;
            return;
        }
    };

    if let Some(driver) = inspection.driver.as_deref()
        && let Some(signal) = driver.extract_provider_limit(&error_text, now_epoch_secs)
        && signal.worker_error_class(now_epoch_secs) == WorkerErrorClass::QuotaExhausted
    {
        provider_requeue::requeue(
            cx,
            &execution,
            driver.descriptor().name,
            &signal,
            now_epoch_secs,
            outcome,
            occupancy,
        )
        .await;
        return;
    }

    if execution.kind == boss_protocol::ExecutionKind::PrReview
        && let Some(driver) = inspection.driver.as_deref()
        && let Some(refusal) =
            crate::driver::classify_hard_driver_refusal(driver.descriptor().name, &error_text, now_epoch_secs)
    {
        let driver_name = driver.descriptor().name;
        if work_db
            .review_batch_member_for_execution(&execution_id)
            .ok()
            .flatten()
            .is_some()
        {
            let pane_outcome = release_slot(reaper, &execution_id).await;
            if pane_outcome != PaneReleaseOutcome::Reaped {
                tracing::info!(
                    execution_id,
                    ?pane_outcome,
                    "hard-refused review worker was not parked this tick: pane release did not reap"
                );
                return;
            }
            release_predecessor_lease(work_db, cube_client, host_adapters, &execution, occupancy).await;
            match work_db.record_review_driver_refusal_and_park(&execution_id, driver_name, &refusal, now_epoch_secs) {
                Ok(reconciled) => {
                    tracing::warn!(
                        execution_id,
                        driver = driver_name,
                        parked = reconciled.parked,
                        reason = %refusal.reason,
                        "transient-recovery: review member hit a hard driver refusal; parked batch and released pool reservation",
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        ?err,
                        "could not park review batch after hard driver refusal"
                    );
                }
            }
            return;
        }
    }

    let decision = policy.decide(class, prior_attempts);
    let clipped = clip(&error_text, ERROR_CLIP_BYTES);
    let work_item_id = state
        .work_item_id
        .clone()
        .unwrap_or_else(|| execution.work_item_id.clone());

    match decision {
        RecoveryDecision::Resume { attempt, backoff } => {
            // Prefer a cheap runtime nudge when the worker is alive
            // and idle. Only nudge once per execution per engine
            // session: if it didn't clear the error by the next
            // sweep, fall through to orphan+respawn.
            let already_nudged = nudged_executions.remove(&execution_id);
            let try_nudge = !already_nudged && can_nudge(live_states, &state);

            if try_nudge {
                let msg = if stall_reason == "no_activity" {
                    "Your previous auto-resume did not reach the model: no continuation \
                         prompt took effect and the session parked with no activity. Please \
                         check for any in-progress work (e.g. `jj diff`) and continue the task \
                         from where it left off.\n"
                        .to_owned()
                } else {
                    format!(
                        "Your previous turn ended on a transient API error. \
                             Please retry the last step.\n\nError: {clipped}\n"
                    )
                };
                match nudger.nudge_worker(&execution_id, msg).await {
                    Ok(()) => {
                        nudged_executions.insert(execution_id.clone());
                        // Visibility (not just the transcript-tail signal):
                        // write a recovery banner directly onto the live
                        // slot so `bossctl agents list` / the Agents-tab
                        // subtitle read "recovering from API error
                        // (attempt N/M)" instead of a bare `idle` that
                        // reads as "worker finished, waiting on nothing in
                        // particular". apply_event clears this the moment
                        // the worker's next hook event proves it resumed.
                        if live_states.set_recovery_status(
                            state.slot_id,
                            Some(format!(
                                "recovering from API error (attempt {attempt}/{max})",
                                max = policy.max_attempts(),
                            )),
                        ) {
                            nudger.broadcast_live_states().await;
                        }
                        tracing::info!(
                            execution_id,
                            work_item_id = %work_item_id,
                            error = %clipped,
                            "transient-recovery: nudged live idle worker; will re-check next sweep",
                        );
                        dispatch_events
                            .emit(
                                DispatchEvent::new(Stage::TransientRecoveryNudge, Outcome::Ok, &execution_id)
                                    .with_work_item(&work_item_id)
                                    .with_details(serde_json::json!({
                                        "error": clipped,
                                        "class": stall_reason,
                                    })),
                            )
                            .await;
                        outcome.nudged += 1;
                        return; // leave slot and execution intact
                    }
                    Err(nudge_err) => {
                        tracing::info!(
                            execution_id,
                            work_item_id = %work_item_id,
                            nudge_err,
                            "transient-recovery: nudge not available; falling back to orphan+respawn",
                        );
                        // Fall through to the orphan+respawn path below.
                    }
                }
            }

            // --- Orphan+respawn path ---
            //
            // Confirm teardown and preserve the predecessor before inserting
            // a successor. Until then its live DB row prevents orphan sweeps
            // from creating another run; the insertion transaction reuses a
            // successor if a concurrent reconciler has already created one.
            if release_slot(reaper, &execution_id).await != PaneReleaseOutcome::Reaped {
                tracing::warn!(execution_id, "transient-recovery: teardown unconfirmed; resume waits");
                return;
            }
            let predecessor_lease =
                release_predecessor_lease(work_db, cube_client, host_adapters, &execution, occupancy).await;
            // A kept or failed release does not stop the resume. The pane is
            // gone, so this execution is no longer in the live states and no
            // later pass would revisit it; orphaning it here makes it
            // terminal, which its reconciler (the leftover-lease sweep, or
            // `remote_lease_reconcile` for a remote host) retries, and the
            // resume row (carrying the incremented retry count and backoff) is
            // held by dispatch until that release completes.
            let dispatch_not_before = now_epoch_secs + backoff.as_secs() as i64;
            let reason = format!(
                "{stall_reason} (auto-resume attempt {attempt}/{max}): {clipped}",
                max = policy.max_attempts(),
            );
            match work_db.request_resume_execution(&execution_id, attempt as i64, dispatch_not_before, &reason) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    // Settled during teardown, or owned by batch recovery:
                    // neither case permits a generic resume execution.
                    tracing::info!(
                        execution_id,
                        work_item_id = %work_item_id,
                        "transient-recovery: execution settled or batch recovery owns its retry; \
                         no resume execution created",
                    );
                    return;
                }
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        ?err,
                        "transient-recovery: failed to create resume execution; skipping",
                    );
                    return;
                }
            }
            tracing::info!(
                execution_id,
                work_item_id = %work_item_id,
                attempt,
                max_attempts = policy.max_attempts(),
                backoff_secs = backoff.as_secs(),
                error = %clipped,
                stall_reason,
                "transient-recovery: worker stalled; resuming in a new execution on any free workspace \
                 (the stalled run's unpublished work is preserved and restored)",
            );
            crate::reconcile_audit::append_reconcile_audit_best_effort(
                work_db,
                &work_item_id,
                now_epoch_secs,
                &format!(
                    "{stall_reason}; auto-resuming attempt {attempt}/{max} after {secs}s backoff",
                    max = policy.max_attempts(),
                    secs = backoff.as_secs(),
                ),
            );
            dispatch_events
                .emit(
                    DispatchEvent::new(Stage::TransientRecovery, Outcome::Ok, &execution_id)
                        .with_work_item(&work_item_id)
                        .with_details(serde_json::json!({
                            "attempt": attempt,
                            "max_attempts": policy.max_attempts(),
                            "backoff_secs": backoff.as_secs(),
                            "class": stall_reason,
                            "error": clipped,
                            "predecessor_lease": predecessor_lease.label(),
                        })),
                )
                .await;

            // Immediate kick so other idle slots can pick up work.
            // This slot itself is free only once the pane teardown
            // above confirmed; an unconfirmed teardown holds the
            // claim so a later dispatch cannot land `SlotBusy`.
            // A deferred kick still fires when the resume's backoff
            // window expires.
            coordinator.kick();
            let coordinator = coordinator.clone();
            boss_task_scope::spawn(async move {
                tokio::time::sleep(backoff).await;
                coordinator.kick();
            });
            outcome.resumed += 1;
        }
        RecoveryDecision::Escalate { reason } => {
            let kind = match reason {
                EscalateReason::Permanent => ATTENTION_KIND_RECOVERY_PERMANENT,
                EscalateReason::RetriesExhausted => ATTENTION_KIND_RECOVERY_EXHAUSTED,
            };
            // The driver's class when it is more specific than the
            // policy bucket (quota / eligibility), otherwise the policy
            // class. Independent of *why* the policy stopped retrying:
            // `RetriesExhausted` covers both a confirmed-transient error
            // that never cleared and an indeterminate one that got the
            // same bounded chances.
            let class_label = recovery_class_label(worker_class, class);
            // Settle the execution so it isn't re-inspected; ignore a
            // race where another reconciler already marked it terminal.
            match work_db.mark_execution_orphaned(
                &execution_id,
                &format!("transient-recovery escalation ({}): {clipped}", reason.as_str()),
            ) {
                Ok(orphaned) => {
                    // Reap termination path: tear down any driver-owned
                    // state outside the workspace.
                    crate::driver_teardown::teardown_driver_workspace(
                        work_db,
                        &execution_id,
                        orphaned.workspace_path.as_deref().map(std::path::Path::new),
                        crate::driver_teardown::TeardownReason::TransientRecoveryReap,
                    )
                    .await;
                }
                Err(err) => {
                    tracing::debug!(
                        execution_id,
                        ?err,
                        "transient-recovery: execution already terminal at escalation (benign)",
                    );
                }
            }
            let title = match (reason, worker_class) {
                (_, Some(WorkerErrorClass::QuotaExhausted)) => {
                    "Worker's model quota is exhausted; resolve after the quota resets".to_owned()
                }
                (EscalateReason::RetriesExhausted, _) => "Worker auto-recovery exhausted retries".to_owned(),
                _ => "Worker hit a non-retryable API error".to_owned(),
            };
            let resolve_guidance = if worker_class == Some(WorkerErrorClass::QuotaExhausted) {
                "Resolve this attention item after the quota resets to \
                     allow the work item to be re-dispatched."
            } else {
                "Resolve this attention item once the underlying problem is fixed to \
                     allow the work item to be re-dispatched."
            };
            let quota_reset_line = if worker_class == Some(WorkerErrorClass::QuotaExhausted) {
                quota_reset_line(inspection.driver.as_deref(), &error_text, now_epoch_secs)
            } else {
                String::new()
            };
            let body = format!(
                "The engine stopped auto-resuming this work item.\n\n\
                     **Reason:** {reason}\n\n\
                     **Error class:** {class_label}\n\n\
                     **Last worker error:** {clipped}{quota_reset_line}\n\n\
                     **Transient resume attempts already made:** {prior_attempts} / {max}\n\n\
                     {resolve_guidance}",
                reason = reason.as_str(),
                max = policy.max_attempts(),
            );
            if let Err(err) = work_db.upsert_work_item_attention(&work_item_id, kind, &title, &body) {
                tracing::warn!(
                    execution_id,
                    work_item_id = %work_item_id,
                    ?err,
                    "transient-recovery: failed to raise attention item",
                );
            }
            tracing::warn!(
                execution_id,
                work_item_id = %work_item_id,
                reason = reason.as_str(),
                class = class_label,
                error = %clipped,
                "transient-recovery: escalating worker for human attention (not auto-retried)",
            );
            release_slot(reaper, &execution_id).await;
            dispatch_events
                .emit(
                    DispatchEvent::new(Stage::TransientRecoveryExhausted, Outcome::Error, &execution_id)
                        .with_work_item(&work_item_id)
                        .with_details(serde_json::json!({
                            "reason": reason.as_str(),
                            "class": class_label,
                            "prior_attempts": prior_attempts,
                            "max_attempts": policy.max_attempts(),
                            "error": clipped,
                        })),
                )
                .await;
            coordinator.kick();
            outcome.escalated += 1;
        }
    }
}

/// Classify `text` through an already-resolved driver. Falls closed to
/// [`ErrorClass::Indeterminate`] when the driver could not be resolved —
/// never invents a provider-specific table. Returns the driver's class
/// alongside the policy bucket so quota / eligibility stay visible.
fn classify_error_for_driver(driver: Option<&dyn AgentDriver>, text: &str) -> (ErrorClass, Option<WorkerErrorClass>) {
    match driver {
        Some(driver) => {
            let worker_class = driver.classify_error(text);
            (worker_error_class_to_policy(worker_class), Some(worker_class))
        }
        None => (ErrorClass::Indeterminate, None),
    }
}

/// Bounded transcript tail after the execution's driver has reshaped it,
/// plus the trailing error that driver reports (if any) and the driver
/// used to read the native dialect.
pub(crate) struct NormalizedTranscriptInspection {
    pub lines: Vec<Value>,
    pub trailing_error: Option<String>,
    pub driver: Option<Arc<dyn AgentDriver>>,
}

/// Read the bounded transcript tail, reshape it through the execution's
/// launched driver, and obtain any trailing error through
/// [`AgentDriver::extract_error_from_transcript`].
///
/// Driver resolution uses [`crate::driver_transcript::driver_for_spawned_execution`]
/// (the launch stamp) so a pin changed mid-run cannot switch the dialect
/// used to read a running worker's native transcript. Normalisation is
/// [`crate::live_status_loop::normalize_lines`], the same two-tier
/// `transcript_session()` vs per-row selection the live-status tail uses.
/// A driver whose native rows differ from Claude's (agy's `ERROR_MESSAGE`)
/// is otherwise invisible to the shared extractors. Codex and Grok
/// explicitly return `None` from the extractor, so ordinary normalised
/// prose beginning "API Error" does not become a recovery signal. An
/// unresolvable driver leaves the rows as read and falls back to
/// [`extract_worker_error`].
pub(crate) async fn inspect_normalized_transcript_tail(
    work_db: &WorkDb,
    execution_id: &str,
    path: &str,
) -> NormalizedTranscriptInspection {
    let lines = read_transcript_tail(path, TRANSCRIPT_TAIL_MAX_BYTES).await;
    let Some(driver) = crate::driver_transcript::driver_for_spawned_execution(work_db, execution_id) else {
        return NormalizedTranscriptInspection {
            trailing_error: extract_worker_error(&lines),
            lines,
            driver: None,
        };
    };
    let mut session = driver.transcript_session();
    let lines = crate::live_status_loop::normalize_lines(driver.as_ref(), &mut session, lines);
    let trailing_error = driver.extract_error_from_transcript(&lines);
    NormalizedTranscriptInspection {
        lines,
        trailing_error,
        driver: Some(driver),
    }
}

fn recovery_class_label(worker_class: Option<WorkerErrorClass>, policy_class: ErrorClass) -> &'static str {
    worker_class
        .map(WorkerErrorClass::as_str)
        .unwrap_or(policy_class.as_str())
}

fn worker_error_class_to_policy(class: WorkerErrorClass) -> ErrorClass {
    match class {
        WorkerErrorClass::Transient | WorkerErrorClass::EligibilityServiceFailure => ErrorClass::Transient,
        WorkerErrorClass::Permanent | WorkerErrorClass::QuotaExhausted => ErrorClass::Permanent,
        WorkerErrorClass::Indeterminate => ErrorClass::Indeterminate,
    }
}

fn can_nudge(live_states: &LiveWorkerStateRegistry, state: &LiveWorkerState) -> bool {
    match state.activity {
        WorkerActivity::Idle | WorkerActivity::WaitingOnWork | WorkerActivity::WaitOverdue => true,
        WorkerActivity::WaitingForInput => !live_states.has_blocking_prompt(state.slot_id),
        _ => false,
    }
}

fn should_inspect(activity: WorkerActivity) -> bool {
    match activity {
        WorkerActivity::Idle
        | WorkerActivity::WaitingForInput
        | WorkerActivity::WaitingOnWork
        | WorkerActivity::WaitOverdue
        | WorkerActivity::Errored
        | WorkerActivity::Terminated => true,
        WorkerActivity::Spawning | WorkerActivity::Working => false,
    }
}

/// Tear the recovered worker's pane down through
/// [`TransientRecoveryReaper`]. Production routes this to
/// `boss_engine::app::ServerState::release_worker_pane`, which drops the
/// live-state entry and hands the pool claim back **only** when the app
/// confirms the pane is gone.
///
/// Do not also call [`ExecutionCoordinator::release_worker_and_kick`]
/// here. That is the fabricated-free signal that lets a later dispatch
/// re-claim a slot the app still hosts and die `SlotBusy` seconds after
/// start — the slot then stays poisoned until the engine restarts.
/// `pool_claim_sweep` cannot rescue an already-released claim; holding
/// it on unconfirmed teardown is the only way the next dispatch stays
/// off the still-hosted pane.
async fn release_slot(reaper: &dyn TransientRecoveryReaper, execution_id: &str) -> PaneReleaseOutcome {
    reaper.reap_worker(execution_id).await
}

/// What the resume path did with the stalled run's cube workspace lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PredecessorLease {
    /// Nothing to do: the run held no lease, or another sweep had already
    /// released it (preserving its work first).
    None,
    /// The run's work was preserved and its lease returned to cube.
    Released,
    /// The release gates kept the lease (a process still in the workspace,
    /// or occupancy that could not be confirmed).
    Kept,
    /// The gates passed but the cube release itself failed.
    CubeFailed,
}

impl PredecessorLease {
    fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Released => "released",
            Self::Kept => "kept",
            Self::CubeFailed => "cube_failed",
        }
    }
}

/// Preserve the stalled run's unpublished work and return its cube workspace
/// lease, through the same inferred-death release every other reaping sweep
/// uses ([`release_lease_after_inferred_death_with`]): it records the work as the
/// run's `preserved/<execution>` tip before it lets go of the lease. When the
/// work cannot be preserved the lease is still returned, and an inspection
/// attention item carries the error. The pane is already confirmed gone, so
/// what remains for the gates to decide is whether a stray process still
/// occupies the workspace.
///
/// A run on a remote host is released through that host's adapter (resolved
/// from the registry), which probes the remote workspace for occupancy and
/// preserves over the same connection. Without an adapter the release cannot
/// confirm the workspace is free, so the lease is kept.
///
/// Never retries or waits for the outcome: a lease that is kept stays
/// recorded, and the caller still orphans the run and inserts the resume row,
/// which dispatch holds until the responsible reconciler completes the release
/// (the leftover-lease sweep for a local run, `remote_lease_reconcile` for a
/// remote one that recorded a worker pid). A remote run with no recorded pid
/// is beyond that reconciler's reach, so it raises an inspection attention
/// item instead of leaving the successor held without anyone owning it.
async fn release_predecessor_lease(
    work_db: &WorkDb,
    cube_client: &dyn CubeClient,
    host_adapters: &dyn HostAdapterProvider,
    execution: &WorkExecution,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) -> PredecessorLease {
    let Some(lease_id) = execution.cube_lease_id.as_deref() else {
        return PredecessorLease::None;
    };
    let host_id = work_db
        .execution_host_id(&execution.id)
        .ok()
        .flatten()
        .filter(|host| host != "local");
    let adapter = match host_id.as_deref() {
        Some(host_id) => match crate::host_adapter::resolve_host_adapter(work_db, host_adapters, host_id).await {
            Ok(adapter) => Some(adapter),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    host_id,
                    error = %format!("{err:#}"),
                    "transient-recovery: could not resolve the owning host's adapter; the lease will be kept",
                );
                None
            }
        },
        None => None,
    };
    const REASON: Option<&str> = Some("transient-recovery: stalled worker auto-resumed");
    let release = async {
        match adapter.as_deref() {
            Some(adapter) => adapter.force_release_lease(lease_id, REASON).await,
            None => cube_client.force_release_lease(lease_id, REASON).await,
        }
    };
    let outcome = release_lease_after_inferred_death_with(
        work_db,
        execution,
        PaneStatus::Gone,
        adapter.as_deref(),
        occupancy,
        Some(cube_client),
        release,
    )
    .await;
    match outcome {
        LeaseReleaseOutcome::Released => {
            tracing::info!(
                execution_id = %execution.id,
                lease_id,
                "transient-recovery: preserved the stalled run's work and released its cube lease",
            );
            PredecessorLease::Released
        }
        LeaseReleaseOutcome::NoLease => PredecessorLease::None,
        LeaseReleaseOutcome::Kept { reason } => {
            tracing::warn!(
                execution_id = %execution.id,
                lease_id,
                keep_reason = reason.label(),
                "transient-recovery: the stalled run's cube lease was kept; the resume execution \
                 is held by dispatch until the lease reconciler releases it",
            );
            flag_unowned_hold(work_db, execution, host_id.as_deref(), lease_id, reason.label());
            PredecessorLease::Kept
        }
        LeaseReleaseOutcome::CubeFailed { error } => {
            tracing::warn!(
                execution_id = %execution.id,
                lease_id,
                error = %error,
                "transient-recovery: cube refused to release the stalled run's lease; the resume \
                 execution is held by dispatch until the lease reconciler releases it",
            );
            flag_unowned_hold(
                work_db,
                execution,
                host_id.as_deref(),
                lease_id,
                "cube refused the release",
            );
            PredecessorLease::CubeFailed
        }
    }
}

/// Raise an inspection attention item when a remote run's lease was not
/// released and no reconciler can pick it up later. `remote_lease_reconcile`
/// finishes a remote release only for a run with a recorded worker pid (it
/// proves death by probing that pid); without one the held successor would
/// wait indefinitely.
fn flag_unowned_hold(work_db: &WorkDb, execution: &WorkExecution, host_id: Option<&str>, lease_id: &str, why: &str) {
    let Some(host_id) = host_id else {
        return;
    };
    let has_pid = matches!(
        work_db.latest_remote_run_for_execution(&execution.id),
        Ok(Some(handle)) if handle.remote_pid.is_some()
    );
    if has_pid {
        return;
    }
    let body = format!(
        "The stalled worker on `{host_id}` is gone, but its cube lease `{lease_id}` could not be released ({why}) and \
         no worker pid was recorded for the run, so the remote lease reconciler cannot release it later. The resume \
         execution is held until the lease is released: inspect the workspace on `{host_id}`, recover anything \
         unpublished, and release the lease."
    );
    if let Err(err) = work_db.upsert_execution_attention(
        &execution.id,
        boss_engine_storage_values::attention_kinds::PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND,
        "Preserved work needs inspection",
        &body,
    ) {
        tracing::warn!(execution_id = %execution.id, ?err, "transient-recovery: failed to raise the held-lease attention item");
    }
}

/// Read the last `max_bytes` of a transcript file and parse the
/// complete JSONL lines within. Tolerant: a missing file, an unreadable
/// file, or malformed lines yield an empty/partial vec rather than an
/// error — recovery should never crash on a bad transcript. `pub(crate)`
/// so `events_socket`'s hook-ingress publisher can reuse the same
/// ground-truth read instead of duplicating it (see
/// [`crate::events_socket::publish_hook_derived_events`]).
pub(crate) async fn read_transcript_tail(path: &str, max_bytes: u64) -> Vec<Value> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
    let mut file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return Vec::new(),
    };
    let (seek_to, drop_first_partial) = if len > max_bytes {
        (len - max_bytes, true)
    } else {
        (0, false)
    };
    if file.seek(SeekFrom::Start(seek_to)).await.is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).await.is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut iter = text.lines();
    // If we seeked into the middle of the file the first line is likely
    // a partial JSON fragment — drop it.
    if drop_first_partial {
        iter.next();
    }
    iter.filter_map(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            None
        } else {
            serde_json::from_str::<Value>(trimmed).ok()
        }
    })
    .collect()
}

/// Trim `s`, collapse embedded newlines to spaces, then clip to `max_bytes`
/// on a char boundary. The one-line normalization is specific to error
/// snippets; the byte-bounded clip is shared.
fn clip(s: &str, max_bytes: usize) -> String {
    let one_line = s.trim().replace('\n', " ");
    boss_engine_utils::string_clip::clip_to_bytes(&one_line, max_bytes)
}

/// Attention-body line naming when the provider says the quota resets, or an
/// empty string when the driver finds no parseable reset in `error_text`.
fn quota_reset_line(driver: Option<&dyn AgentDriver>, error_text: &str, now_epoch_s: i64) -> String {
    driver
        .and_then(|driver| driver.extract_provider_limit(error_text, now_epoch_s))
        .and_then(|signal| signal.reset_epoch_s)
        .map(|epoch| {
            format!(
                "\n\n**Quota resets at:** {}",
                boss_engine_utils::iso8601::format_epoch_iso8601(epoch)
            )
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "transient_recovery_agy_tests.rs"]
mod agy_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::io::Write;
    use std::sync::Arc;

    use anyhow::Result;
    use async_trait::async_trait;
    use boss_protocol::{StopReason, WorkItemBinding, WorkerEvent};
    use tempfile::TempDir;

    use super::*;
    use crate::dispatch_events::RecordingDispatchEventSink;
    use crate::test_support::*;
    use crate::transient_error::RecoveryPolicy;
    use crate::work::{ExecutionStatus, WorkDb};

    #[path = "kiro_credit_recovery_tests.rs"]
    mod kiro_credit_recovery_tests;

    // ─── stubs ────────────────────────────────────────────────────────
    // `NoopCube` / `NoopRunner` come from `crate::test_support::*`.

    /// Records which run_ids were nudged. Used to assert nudge behaviour
    /// without needing a real app session.
    struct RecordingNudger {
        nudged: tokio::sync::Mutex<Vec<String>>,
    }

    impl RecordingNudger {
        fn new() -> Self {
            Self {
                nudged: tokio::sync::Mutex::new(Vec::new()),
            }
        }

        async fn nudged_ids(&self) -> Vec<String> {
            self.nudged.lock().await.clone()
        }
    }

    #[async_trait]
    impl WorkerNudger for RecordingNudger {
        async fn nudge_worker(&self, run_id: &str, _text: String) -> Result<(), String> {
            self.nudged.lock().await.push(run_id.to_owned());
            Ok(())
        }
    }

    /// Records which run_ids the sweep asked to reap. Does **not** free
    /// the pool claim or drop live-state — that is `release_worker_pane`'s
    /// job, gated on a confirmed pane teardown. A test that sees the
    /// claim vanish after a pass with this stub has found a `release_slot`
    /// that hands the pool claim back itself instead of leaving it to the
    /// confirmed-teardown path.
    struct RecordingReaper {
        reaped: tokio::sync::Mutex<Vec<String>>,
        outcome: PaneReleaseOutcome,
    }

    impl RecordingReaper {
        fn new() -> Self {
            Self::reporting(PaneReleaseOutcome::Reaped)
        }

        /// A reaper whose teardown reports `outcome` (the app-backed one
        /// reports `NoLiveWorker` when it could not confirm the worker gone).
        fn reporting(outcome: PaneReleaseOutcome) -> Self {
            Self {
                reaped: tokio::sync::Mutex::new(Vec::new()),
                outcome,
            }
        }

        async fn reaped_ids(&self) -> Vec<String> {
            self.reaped.lock().await.clone()
        }
    }

    #[async_trait]
    impl TransientRecoveryReaper for RecordingReaper {
        async fn reap_worker(&self, execution_id: &str) -> PaneReleaseOutcome {
            self.reaped.lock().await.push(execution_id.to_owned());
            self.outcome
        }
    }

    /// Cube registry double: reports no workspaces (so no run is confirmed to
    /// own one) and records every forced lease release.
    #[derive(Default)]
    struct RecordingCube {
        force_released: tokio::sync::Mutex<Vec<String>>,
        observe_db: Option<Arc<WorkDb>>,
    }

    crate::stub_cube_client! { RecordingCube {
        async fn force_release_lease(&self, lease_id: &str, _reason: Option<&str>) -> Result<()> {
            if let Some(db) = &self.observe_db {
                let executions = db.list_executions(None).unwrap();
                assert_eq!(executions.len(), 1, "release must precede resume insertion");
                assert_eq!(executions[0].status, ExecutionStatus::Running);
                assert!(executions[0].cube_lease_id.is_none(), "release claim already won");
            }
            self.force_released.lock().await.push(lease_id.to_owned());
            Ok(())
        }
        async fn list_workspaces(&self) -> Result<Vec<boss_host_execution::types::CubeWorkspaceStatus>> {
            Ok(Vec::new())
        }
    } }

    // ─── helpers ──────────────────────────────────────────────────────

    /// Create a `running` execution with a backdated `started_at` (past
    /// the grace window) and a run whose transcript is `transcript_path`.
    fn create_running_execution(
        db: &WorkDb,
        work_item_id: &str,
        transcript_path: &str,
        prior_transient_failures: i64,
    ) -> String {
        create_running_execution_on(db, work_item_id, transcript_path, prior_transient_failures, "local")
    }

    fn create_running_execution_on(
        db: &WorkDb,
        work_item_id: &str,
        transcript_path: &str,
        prior_transient_failures: i64,
        host_id: &str,
    ) -> String {
        use boss_protocol::RequestExecutionInput;
        let execution = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .preferred_workspace_id("mono-agent-007")
                    .build(),
            )
            .unwrap();
        db.start_execution_run_on_host(
            &execution.id,
            "worker-1",
            "repo-1",
            "lease-1",
            "mono-agent-007",
            "/tmp/mono-agent-007",
            host_id,
        )
        .unwrap();
        db.set_run_transcript_path_if_unset(&execution.id, transcript_path)
            .unwrap();
        if prior_transient_failures > 0 {
            db.force_transient_failure_count_for_test(&execution.id, prior_transient_failures)
                .unwrap();
        }
        let old_started = boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(600);
        db.force_started_at_for_test(&execution.id, old_started).unwrap();
        execution.id
    }

    fn write_transcript(dir: &TempDir, name: &str, lines: &[&str]) -> String {
        let path = dir.path().join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
        path.to_string_lossy().into_owned()
    }

    fn stop_event() -> WorkerEvent {
        WorkerEvent::Stop {
            session_id: "s".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        }
    }

    fn register_idle_slot(live_states: &LiveWorkerStateRegistry, slot_id: u8, execution_id: &str, work_item_id: &str) {
        live_states.register_spawn(
            slot_id,
            execution_id,
            "claude-opus-4-7",
            12345,
            Some(WorkItemBinding {
                work_item_id: work_item_id.to_owned(),
                work_item_name: "test chore".to_owned(),
                execution_id: execution_id.to_owned(),
            }),
        );
        live_states.apply_event(slot_id, &stop_event());
    }

    const SOCKET_ERROR_LINE: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: The socket connection was closed unexpectedly."}]}}"#;
    const AUTH_ERROR_LINE: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: 401 authentication_error: invalid x-api-key"}]}}"#;
    const CONNECTION_REFUSED_ERROR_LINE: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: Unable to connect to API (ConnectionRefused)"}]}}"#;
    const UNRECOGNIZED_ERROR_LINE: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: something we have never seen before"}]}}"#;
    const NORMAL_LINE: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"working on the task"}]}}"#;

    fn now() -> i64 {
        boss_engine_utils::epoch_time::now_epoch_secs()
    }

    /// Build the [`RecoveryContext`] shared by nearly every test, run one
    /// recovery pass, and return the outcome together with the sink and
    /// the execution ids the sweep asked the reaper to tear down. The
    /// `nudger` and the `nudged` set vary per test; the policy is always
    /// `RecoveryPolicy::default()` and the clock is `now()`.
    async fn run_pass(
        db: &WorkDb,
        live: &LiveWorkerStateRegistry,
        coordinator: &Arc<ExecutionCoordinator>,
        nudger: &dyn WorkerNudger,
        nudged: &mut HashSet<String>,
    ) -> (TransientRecoveryOutcome, Arc<RecordingDispatchEventSink>, Vec<String>) {
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaper = RecordingReaper::new();
        let cube = RecordingCube::default();
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let cx = RecoveryContext {
            work_db: db,
            live_states: live,
            coordinator: coordinator.clone(),
            dispatch_events: sink.as_ref(),
            policy: &RecoveryPolicy::default(),
            nudger,
            reaper: &reaper,
            cube_client: &cube,
            host_adapters: &StubHosts(None),
            throttle: &throttle,
        };
        let outcome = run_one_pass(&cx, nudged, now()).await;
        let reaped = reaper.reaped_ids().await;
        (outcome, sink, reaped)
    }

    /// The recording stub does not touch the pool. If the claim is gone,
    /// `release_slot` is still handing it back itself — the fabricated-free
    /// signal that poisons a still-hosted pane `SlotBusy`.
    async fn assert_claim_held(coordinator: &ExecutionCoordinator, execution_id: &str) {
        let claimed = coordinator.worker_pool().claimed_execution_ids().await;
        assert!(
            claimed.contains(execution_id),
            "unconfirmed teardown must hold the pool claim so the next dispatch \
             cannot land on a slot the app may still host; claimed={claimed:?}",
        );
    }

    // ─── tests ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn transient_error_nudges_live_idle_worker() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);
        assert_eq!(
            live.get(slot_id).unwrap().activity,
            WorkerActivity::WaitingForInput,
            "a no-wait Stop on an awaiting-input-capable worker parks as WaitingForInput"
        );
        assert!(!live.has_blocking_prompt(slot_id));

        let nudger = RecordingNudger::new();
        let mut nudged = HashSet::new();
        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut nudged).await;

        // First pass: should nudge, not orphan+respawn.
        assert_eq!(outcome.nudged, 1, "alive idle worker should be nudged first");
        assert_eq!(outcome.resumed, 0, "should not orphan+respawn on first nudge");
        assert_eq!(outcome.escalated, 0);
        assert!(reaped.is_empty(), "nudge must leave the pane/slot intact: {reaped:?}");
        assert!(nudged.contains(&exec_id), "execution should be in nudged set");
        assert_eq!(nudger.nudged_ids().await, vec![exec_id.clone()]);

        // Execution is still running (not orphaned).
        assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);

        // Visibility: the live slot carries a recovery banner naming the
        // attempt so `bossctl agents list` / the Agents-tab subtitle don't
        // read as a plain, unremarkable "idle".
        assert_eq!(
            live.get(slot_id).unwrap().recovery_status.as_deref(),
            Some("recovering from API error (attempt 1/3)"),
        );

        // One transient_recovery_nudge dispatch event.
        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "transient_recovery_nudge");
        assert_eq!(events[0].outcome, "ok");
    }

    #[tokio::test]
    async fn stop_without_wait_after_transient_error_nudges() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t-stop.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        live.register_spawn(
            slot_id,
            &exec_id,
            "claude-opus-4-7",
            12345,
            Some(WorkItemBinding {
                work_item_id: work_item_id.to_owned(),
                work_item_name: "test chore".to_owned(),
                execution_id: exec_id.clone(),
            }),
        );
        live.apply_event(
            slot_id,
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::Value::Null,
            },
        );
        live.apply_event(slot_id, &stop_event());
        assert_eq!(live.get(slot_id).unwrap().activity, WorkerActivity::WaitingForInput);
        assert!(!live.has_blocking_prompt(slot_id));

        let nudger = RecordingNudger::new();
        let mut nudged = HashSet::new();
        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut nudged).await;
        assert_eq!(outcome.nudged, 1, "Stop with no wait must take the nudge path");
        assert_eq!(outcome.resumed, 0);
        assert!(reaped.is_empty(), "nudge must leave the pane/slot intact: {reaped:?}");
        assert_eq!(nudger.nudged_ids().await, vec![exec_id.clone()]);
    }

    #[tokio::test]
    async fn nudged_worker_still_stalled_falls_back_to_orphan_respawn() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        // Pre-populate nudged set to simulate a prior-pass nudge.
        let mut nudged = HashSet::new();
        nudged.insert(exec_id.clone());

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut nudged).await;

        // Second pass: nudge already tried, error still present → orphan+respawn.
        assert_eq!(outcome.resumed, 1, "second pass should orphan+respawn");
        assert_eq!(outcome.nudged, 0);
        assert_eq!(
            reaped,
            vec![exec_id.clone()],
            "orphan+respawn must reap through the confirmed-teardown path"
        );
        assert_claim_held(&coordinator, &exec_id).await;
        assert!(
            !nudged.contains(&exec_id),
            "id removed from nudged set on orphan+respawn"
        );

        let execs = db.list_executions(Some(&work_item_id)).unwrap();
        let dead = execs.iter().find(|e| e.id == exec_id).unwrap();
        assert_eq!(dead.status, ExecutionStatus::Orphaned);
        let fresh = execs
            .iter()
            .find(|e| e.id != exec_id && e.status == ExecutionStatus::Ready)
            .expect("expected a fresh ready execution");
        assert_eq!(
            fresh.preferred_workspace_id, None,
            "the resume leases any free workspace; it must not name the stalled run's"
        );
        assert_eq!(fresh.transient_failure_count, 1);
        assert!(
            !fresh.allow_dirty,
            "nothing reads allow_dirty on a resume row, and the successor never reclaims a dirty workspace"
        );

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "transient_recovery");
    }

    #[tokio::test]
    async fn transient_error_resumes_in_a_new_execution() {
        // NoopWorkerNudger always fails → falls through to orphan+respawn.
        // Exercises the pre-nudge behaviour for contexts where nudge is unavailable.
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.resumed, 1, "noop nudger falls through to orphan+respawn");
        assert_eq!(outcome.escalated, 0);
        assert_eq!(reaped, vec![dead_id.clone()]);
        assert_claim_held(&coordinator, &dead_id).await;

        let execs = db.list_executions(Some(&work_item_id)).unwrap();
        let dead = execs.iter().find(|e| e.id == dead_id).unwrap();
        assert_eq!(dead.status, ExecutionStatus::Orphaned);
        let fresh = execs
            .iter()
            .find(|e| e.id != dead_id && e.status == ExecutionStatus::Ready)
            .expect("expected a fresh ready execution");
        assert_eq!(fresh.preferred_workspace_id, None);
        assert_eq!(fresh.transient_failure_count, 1);
        assert!(
            fresh.dispatch_not_before.is_some(),
            "resume must be deferred by a backoff window",
        );

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "transient_recovery");
        assert_eq!(events[0].outcome, "ok");
    }

    /// The state left by [`resume_with_teardown`].
    /// Resolves every host to the one stub adapter, or fails when none is set.
    struct StubHosts(Option<Arc<dyn boss_execution_contracts::HostAdapter>>);

    #[async_trait]
    impl HostAdapterProvider for StubHosts {
        async fn adapter_for(
            &self,
            _host: &crate::host_registry::Host,
        ) -> Result<Arc<dyn boss_execution_contracts::HostAdapter>> {
            self.0
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no adapter for this host"))
        }
    }

    /// A remote host whose workspace is unoccupied and whose cube releases.
    struct RemoteStub {
        host_id: String,
        released: std::sync::Mutex<Vec<String>>,
    }

    crate::stub_host_adapter! { RemoteStub {
        fn host_id(&self) -> &str {
            &self.host_id
        }
        async fn force_release_lease(&self, lease_id: &str, _reason: Option<&str>) -> Result<()> {
            self.released.lock().unwrap().push(lease_id.to_owned());
            Ok(())
        }
        async fn probe_workspace_occupancy(&self, _: &std::path::Path) -> anyhow::Result<crate::workspace_lease_release::Occupancy> {
            Ok(crate::workspace_lease_release::Occupancy::Empty)
        }
        async fn confirm_workspace_recovery(&self, record: &boss_engine_recovery::execution_bookmark::ExecutionBookmark, workspace: &std::path::Path, _recorded: Option<&boss_engine_recovery::execution_bookmark::PreservedTip>, _since_unix: Option<i64>) -> anyhow::Result<boss_engine_recovery::execution_bookmark::PreserveOutcome> {
            crate::test_support::confirm_remote_test_recovery(record, workspace, &self.host_id).map(|()| Default::default())
        }
        async fn confirm_workspace_recovery_from(&self, record: &boss_engine_recovery::execution_bookmark::ExecutionBookmark, workspace: &std::path::Path, _recorded: Option<&boss_engine_recovery::execution_bookmark::PreservedTip>, _since_unix: Option<i64>, _tip_source: boss_engine_recovery::execution_bookmark::WorkspaceTipSource) -> anyhow::Result<boss_engine_recovery::execution_bookmark::PreserveOutcome> {
            crate::test_support::confirm_remote_test_recovery(record, workspace, &self.host_id).map(|()| Default::default())
        }
    } }

    struct ResumeRun {
        /// Keeps the on-disk DB alive while `db` is used.
        _dir: TempDir,
        db: Arc<WorkDb>,
        dead_id: String,
        sink: Arc<RecordingDispatchEventSink>,
        /// Lease ids the resume asked cube to release.
        released: Vec<String>,
    }

    /// Runs one pass for a worker stalled on a socket error whose pane
    /// teardown reports `teardown`. The run holds `lease-1` but has no
    /// recorded store location, so its work cannot be preserved.
    async fn resume_with_teardown(teardown: PaneReleaseOutcome) -> ResumeRun {
        resume_with_teardown_on(teardown, "local").await
    }

    async fn resume_with_teardown_on(teardown: PaneReleaseOutcome, host_id: &str) -> ResumeRun {
        resume_with_hosts(teardown, host_id, None).await
    }

    /// [`resume_with_teardown_on`] where `host_adapter`, when given, is the
    /// registered adapter of `host_id`; otherwise the host cannot be resolved.
    async fn resume_with_hosts(
        teardown: PaneReleaseOutcome,
        host_id: &str,
        host_adapter: Option<Arc<dyn boss_execution_contracts::HostAdapter>>,
    ) -> ResumeRun {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let dead_id = create_running_execution_on(&db, &work_item_id, &transcript, 0, host_id);
        let hosts = match host_adapter {
            Some(adapter) => {
                db.add_host(host_id, "user@remote", 4, &[]).unwrap();
                StubHosts(Some(adapter))
            }
            None => StubHosts(None),
        };

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaper = RecordingReaper::reporting(teardown);
        let cube = RecordingCube {
            observe_db: Some(db.clone()),
            ..RecordingCube::default()
        };
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let cx = RecoveryContext {
            work_db: &db,
            live_states: &live,
            coordinator: coordinator.clone(),
            dispatch_events: sink.as_ref(),
            policy: &RecoveryPolicy::default(),
            nudger: &NoopWorkerNudger,
            reaper: &reaper,
            cube_client: &cube,
            host_adapters: &hosts,
            throttle: &throttle,
        };
        let outcome = run_one_pass(&cx, &mut HashSet::new(), now()).await;
        assert_eq!(outcome.resumed, usize::from(teardown == PaneReleaseOutcome::Reaped));
        let released = cube.force_released.lock().await.clone();
        ResumeRun {
            _dir: dir,
            db,
            dead_id,
            sink,
            released,
        }
    }

    /// A worker whose teardown is unconfirmed keeps its cube lease and live
    /// execution; no successor is inserted while it may still be writing.
    #[tokio::test]
    async fn resume_leaves_the_lease_alone_when_the_worker_is_not_confirmed_gone() {
        let ResumeRun {
            db,
            dead_id,
            sink,
            released,
            ..
        } = resume_with_teardown(PaneReleaseOutcome::NoLiveWorker).await;
        assert!(released.is_empty(), "no lease may be released: {released:?}");
        let dead = db.get_execution(&dead_id).unwrap();
        assert_eq!(dead.status, ExecutionStatus::Running);
        assert_eq!(dead.cube_lease_id.as_deref(), Some("lease-1"));
        assert!(db.list_attention_items(&dead_id).unwrap().is_empty());
        assert!(sink.events().await.is_empty());
        assert_eq!(db.list_executions(Some(&dead.work_item_id)).unwrap().len(), 1);
    }

    /// A worker confirmed gone whose work cannot be preserved still returns
    /// its lease (a recovery problem never strands a workspace), and the
    /// failure is loud: an attention item carries the error and names the lease.
    #[tokio::test]
    async fn resume_that_cannot_preserve_still_returns_the_lease_and_raises_the_error() {
        let ResumeRun {
            db,
            dead_id,
            sink,
            released,
            ..
        } = resume_with_teardown(PaneReleaseOutcome::Reaped).await;

        assert_eq!(released, vec!["lease-1".to_owned()]);
        assert!(db.get_execution(&dead_id).unwrap().cube_lease_id.is_none());
        let items = db.list_attention_items(&dead_id).unwrap();
        let item = items
            .iter()
            .find(|item| {
                item.kind == boss_engine_storage_values::attention_kinds::PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND
            })
            .unwrap_or_else(|| panic!("expected an inspection attention item, got {items:?}"));
        assert_eq!(item.status, "open");
        assert!(
            item.body_markdown
                .contains("workspace recovery store location is unavailable for preservation"),
            "{}",
            item.body_markdown
        );
        assert!(item.body_markdown.contains("lease-1"), "{}", item.body_markdown);
        let events = sink.events().await;
        assert_eq!(events[0].details["predecessor_lease"], "released");
    }

    /// The successors of `dead_id` in its work item.
    fn successors(db: &WorkDb, dead: &WorkExecution) -> Vec<WorkExecution> {
        db.list_executions(Some(&dead.work_item_id))
            .unwrap()
            .into_iter()
            .filter(|e| e.id != dead.id)
            .collect()
    }

    fn remote_stub() -> Arc<RemoteStub> {
        Arc::new(RemoteStub {
            host_id: "remote-host".into(),
            released: std::sync::Mutex::default(),
        })
    }

    /// A remote host whose adapter cannot be resolved cannot confirm the
    /// workspace is free, so the lease is kept. The run must still be orphaned
    /// and a resume row inserted with the incremented count and backoff, held
    /// by dispatch; and because the run recorded no worker pid, no reconciler
    /// could ever release it, so an attention item names the stranded lease.
    /// Once the adapter is available the release goes through and the hold
    /// clears.
    #[tokio::test]
    async fn resume_with_a_kept_lease_still_orphans_and_inserts_a_held_successor() {
        let ResumeRun {
            db,
            dead_id,
            sink,
            released,
            ..
        } = resume_with_teardown_on(PaneReleaseOutcome::Reaped, "remote-host").await;

        assert!(
            released.is_empty(),
            "a remote lease may not be released here: {released:?}"
        );
        let dead = db.get_execution(&dead_id).unwrap();
        assert_eq!(dead.status, ExecutionStatus::Orphaned);
        assert_eq!(dead.cube_lease_id.as_deref(), Some("lease-1"));
        let successors = successors(&db, &dead);
        assert_eq!(successors.len(), 1);
        let next = &successors[0];
        assert_eq!(next.status, ExecutionStatus::Ready);
        assert_eq!(next.transient_failure_count, 1);
        assert!(next.dispatch_not_before.is_some());
        let held = db.recovery_predecessor_holding_lease(next).unwrap();
        assert_eq!(held.map(|e| e.id), Some(dead_id.clone()));
        assert_eq!(sink.events().await[0].details["predecessor_lease"], "kept");
        let items = db.list_attention_items(&dead_id).unwrap();
        let item = items
            .iter()
            .find(|item| {
                item.kind == boss_engine_storage_values::attention_kinds::PRESERVED_WORK_NEEDS_INSPECTION_ATTENTION_KIND
            })
            .unwrap_or_else(|| panic!("a hold nobody owns must raise an attention item: {items:?}"));
        assert!(item.body_markdown.contains("lease-1"), "{}", item.body_markdown);

        // The responsible release, once the host is reachable.
        let adapter = remote_stub();
        let recorder = adapter.clone();
        let outcome = crate::remote_lease_reconcile::release_remote_lease(
            &db,
            adapter.as_ref(),
            &dead_id,
            crate::workspace_lease_release::PaneStatus::Gone,
            |lease_id| async move {
                recorder.released.lock().unwrap().push(lease_id);
                Ok(())
            },
        )
        .await;
        assert!(matches!(
            outcome,
            crate::workspace_lease_release::LeaseReleaseOutcome::Released
        ));
        assert!(db.recovery_predecessor_holding_lease(next).unwrap().is_none());
        assert_eq!(db.get_execution(&next.id).unwrap().transient_failure_count, 1);
    }

    /// A confirmed-gone worker on a remote host is released through its own
    /// host's adapter, so the resume row is not held at all.
    #[tokio::test]
    async fn resume_releases_a_remote_lease_through_the_owning_hosts_adapter() {
        let adapter = remote_stub();
        let ResumeRun {
            db,
            dead_id,
            sink,
            released,
            ..
        } = resume_with_hosts(
            PaneReleaseOutcome::Reaped,
            "remote-host",
            Some(adapter.clone() as Arc<dyn boss_execution_contracts::HostAdapter>),
        )
        .await;

        assert!(
            released.is_empty(),
            "the local cube must not release a remote lease: {released:?}"
        );
        assert_eq!(*adapter.released.lock().unwrap(), vec!["lease-1".to_owned()]);
        let dead = db.get_execution(&dead_id).unwrap();
        assert_eq!(dead.status, ExecutionStatus::Orphaned);
        assert!(dead.cube_lease_id.is_none());
        let successors = successors(&db, &dead);
        assert_eq!(successors.len(), 1);
        assert_eq!(successors[0].transient_failure_count, 1);
        assert!(db.recovery_predecessor_holding_lease(&successors[0]).unwrap().is_none());
        assert_eq!(sink.events().await[0].details["predecessor_lease"], "released");
    }

    /// An execution cancelled while its work was being preserved is not
    /// resumed: no successor, no event.
    #[tokio::test]
    async fn resume_skips_an_execution_settled_during_preservation() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 0);
        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        /// Cancels the run the moment its lease is released: the window
        /// between preservation and the resume transaction.
        struct CancelOnRelease(Arc<WorkDb>);
        crate::stub_cube_client! { CancelOnRelease {
            async fn force_release_lease(&self, _lease_id: &str, _reason: Option<&str>) -> Result<()> {
                let id = self.0.list_executions(None).unwrap()[0].id.clone();
                self.0.cancel_running_execution(&id).unwrap();
                Ok(())
            }
            async fn list_workspaces(&self) -> Result<Vec<boss_host_execution::types::CubeWorkspaceStatus>> {
                Ok(Vec::new())
            }
        } }

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaper = RecordingReaper::reporting(PaneReleaseOutcome::Reaped);
        let cube = CancelOnRelease(db.clone());
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let cx = RecoveryContext {
            work_db: &db,
            live_states: &live,
            coordinator: coordinator.clone(),
            dispatch_events: sink.as_ref(),
            policy: &RecoveryPolicy::default(),
            nudger: &NoopWorkerNudger,
            reaper: &reaper,
            cube_client: &cube,
            host_adapters: &StubHosts(None),
            throttle: &throttle,
        };
        let outcome = run_one_pass(&cx, &mut HashSet::new(), now()).await;

        assert_eq!(outcome.resumed, 0);
        assert_eq!(db.get_execution(&dead_id).unwrap().status, ExecutionStatus::Cancelled);
        assert_eq!(db.list_executions(Some(&work_item_id)).unwrap().len(), 1);
        assert!(sink.events().await.is_empty(), "{:?}", sink.events().await);
    }

    #[tokio::test]
    async fn permanent_error_escalates_and_does_not_resume() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, AUTH_ERROR_LINE]);
        let db = Arc::new(db);
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.escalated, 1, "permanent error should escalate");
        assert_eq!(outcome.resumed, 0, "permanent error must NOT resume");
        assert_eq!(
            reaped,
            vec![dead_id.clone()],
            "escalate-to-human must reap through the confirmed-teardown path"
        );
        assert_claim_held(&coordinator, &dead_id).await;

        let execs = db.list_executions(Some(&work_item_id)).unwrap();
        assert!(
            !execs
                .iter()
                .any(|e| e.id != dead_id && e.status == ExecutionStatus::Ready),
            "permanent error must not create a resume execution",
        );
        let attn = db.list_attention_items_for_work_item(&work_item_id).unwrap();
        assert_eq!(attn.len(), 1);
        assert_eq!(attn[0].kind, ATTENTION_KIND_RECOVERY_PERMANENT);
        assert_eq!(attn[0].status, "open");

        let candidates = db.list_orphan_active_candidates(0).unwrap();
        assert!(
            !candidates.contains(&work_item_id),
            "escalated item must be excluded from orphan-active redispatch",
        );

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "transient_recovery_exhausted");
    }

    #[tokio::test]
    async fn transient_error_at_cap_escalates_exhausted() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        // Already at the cap (3 prior transient resumes).
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 3);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.escalated, 1, "at cap, must escalate not resume");
        assert_eq!(outcome.resumed, 0);
        assert_eq!(reaped, vec![dead_id.clone()]);
        assert_claim_held(&coordinator, &dead_id).await;
        let attn = db.list_attention_items_for_work_item(&work_item_id).unwrap();
        assert_eq!(attn[0].kind, ATTENTION_KIND_RECOVERY_EXHAUSTED);
    }

    /// Regression for the 2026-07-08 sleep/wake incident: a
    /// `ConnectionRefused` error at `prior_attempts == 0` must auto-resume
    /// (first via the cheap nudge path since the worker is idle), not
    /// escalate immediately with zero retries attempted.
    #[tokio::test]
    async fn connection_refused_resumes_instead_of_escalating_at_zero_attempts() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, CONNECTION_REFUSED_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let nudger = RecordingNudger::new();
        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;

        assert_eq!(
            outcome.nudged, 1,
            "ConnectionRefused must classify as transient and take the resume path, not escalate"
        );
        assert!(reaped.is_empty(), "nudge must not reap: {reaped:?}");
        assert_eq!(outcome.escalated, 0);
        assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
        assert!(
            db.list_attention_items_for_work_item(&work_item_id).unwrap().is_empty(),
            "no attention item must be raised for a first-sighting connection-refused error"
        );
    }

    /// An error the classifier has never seen before (`Indeterminate`) must
    /// get the same bounded retry budget as a confirmed-transient error —
    /// it must NOT escalate at `prior_attempts == 0` the way a confirmed
    /// `Permanent` error does.
    #[tokio::test]
    async fn unrecognized_error_resumes_before_escalating() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, UNRECOGNIZED_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(
            outcome.resumed, 1,
            "an unrecognized error must resume (orphan+respawn, nudger unavailable), not escalate at zero attempts"
        );
        assert_eq!(outcome.escalated, 0);
        assert_eq!(reaped, vec![exec_id.clone()]);
        assert_claim_held(&coordinator, &exec_id).await;
        assert!(db.list_attention_items_for_work_item(&work_item_id).unwrap().is_empty());
    }

    /// Once an unrecognized error's retry budget is genuinely exhausted, it
    /// must still escalate (no infinite loop) — but reported with its true
    /// class (`indeterminate`), distinguishable from a confirmed-transient
    /// exhaustion in the dispatch event / attention item.
    #[tokio::test]
    async fn unrecognized_error_at_cap_escalates_with_indeterminate_class() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[UNRECOGNIZED_ERROR_LINE]);
        let db = Arc::new(db);
        // Already at the cap (3 prior transient resumes).
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 3);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.escalated, 1, "at cap, must escalate not resume");
        assert_eq!(outcome.resumed, 0);
        assert_eq!(reaped, vec![dead_id.clone()]);
        assert_claim_held(&coordinator, &dead_id).await;
        // Same attention kind as a confirmed-transient exhaustion (both are
        // "we tried, it kept failing") — orphan_sweep already excludes this
        // kind pending human resolution, same as before.
        let attn = db.list_attention_items_for_work_item(&work_item_id).unwrap();
        assert_eq!(attn[0].kind, ATTENTION_KIND_RECOVERY_EXHAUSTED);

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "transient_recovery_exhausted");
        assert_eq!(events[0].details["reason"], "retries_exhausted");
        assert_eq!(
            events[0].details["class"], "indeterminate",
            "the true classified error class must be reported, not conflated with the escalate reason"
        );
    }

    #[tokio::test]
    async fn worker_that_recovered_on_its_own_is_left_alone() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        // Error, then more work → recovered. extract_worker_error → None.
        let transcript = write_transcript(&dir, "t.jsonl", &[SOCKET_ERROR_LINE, NORMAL_LINE]);
        let db = Arc::new(db);
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&dead_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &dead_id, &work_item_id);

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.resumed, 0);
        assert_eq!(outcome.escalated, 0);
        assert_eq!(outcome.no_error_skipped, 1);
        assert!(reaped.is_empty(), "recovered worker must not be reaped: {reaped:?}");
        assert_eq!(db.get_execution(&dead_id).unwrap().status, ExecutionStatus::Running);
        assert!(sink.events().await.is_empty());
    }

    // ─── verification: resumed-but-stalled-with-no-activity ───────────

    /// The regression this module now closes: a resumed session (this
    /// execution's `transient_failure_count > 0`, i.e. it is itself the
    /// product of an earlier auto-resume) whose transcript shows no
    /// activity at all must NOT be silently left alone — the sweep must
    /// treat it exactly like a fresh transient error and retry it,
    /// consuming the existing attempt count.
    #[tokio::test]
    async fn resumed_execution_with_no_activity_is_retried() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        // Empty transcript: the resumed session never produced a single
        // hook-visible event.
        let transcript = write_transcript(&dir, "t.jsonl", &[]);
        let db = Arc::new(db);
        // transient_failure_count = 1: this execution IS a resume.
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 1);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(
            outcome.resumed, 1,
            "a resumed session with zero activity must be retried, not silently ignored"
        );
        assert_eq!(reaped, vec![exec_id.clone()]);
        assert_claim_held(&coordinator, &exec_id).await;
        assert_eq!(outcome.no_error_skipped, 0);
        assert_eq!(outcome.escalated, 0);

        let execs = db.list_executions(Some(&work_item_id)).unwrap();
        let dead = execs.iter().find(|e| e.id == exec_id).unwrap();
        assert_eq!(dead.status, ExecutionStatus::Orphaned);
        let fresh = execs
            .iter()
            .find(|e| e.id != exec_id && e.status == ExecutionStatus::Ready)
            .expect("expected a fresh ready execution");
        assert_eq!(
            fresh.transient_failure_count, 2,
            "the attempt counter must be consumed (1 prior + this verified-failed retry)"
        );
        assert!(!fresh.allow_dirty);

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "transient_recovery");
        assert_eq!(events[0].details["class"], "no_activity");
    }

    /// A brand-new execution (`transient_failure_count == 0`, i.e. never
    /// auto-resumed) with an empty transcript must NOT be mistaken for a
    /// stalled resume — it may simply not have started yet. Only the
    /// resume-chain signal (`transient_failure_count > 0`) triggers the
    /// no-activity check; guards against false positives on ordinary
    /// slow-starting workers.
    #[tokio::test]
    async fn fresh_execution_with_no_activity_is_left_alone() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.resumed, 0);
        assert_eq!(outcome.escalated, 0);
        assert_eq!(outcome.no_error_skipped, 1);
        assert!(reaped.is_empty(), "fresh idle execution must not be reaped: {reaped:?}");
        assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
        assert!(sink.events().await.is_empty());
    }

    /// A resumed session that keeps producing zero activity, pass after
    /// pass, must eventually escalate once the retry cap is hit — the
    /// same "no infinite loop" guarantee the transcript-error path
    /// already has.
    #[tokio::test]
    async fn resumed_execution_with_no_activity_at_cap_escalates() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[]);
        let db = Arc::new(db);
        // Already at the cap (3 prior transient resumes).
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 3);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(
            outcome.escalated, 1,
            "at cap, a no-activity stall must escalate not resume"
        );
        assert_eq!(outcome.resumed, 0);
        assert_eq!(reaped, vec![exec_id.clone()]);
        assert_claim_held(&coordinator, &exec_id).await;
        let attn = db.list_attention_items_for_work_item(&work_item_id).unwrap();
        assert_eq!(attn[0].kind, ATTENTION_KIND_RECOVERY_EXHAUSTED);
    }

    #[tokio::test]
    async fn fresh_execution_within_grace_is_skipped() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[SOCKET_ERROR_LINE]);
        let db = Arc::new(db);

        use boss_protocol::RequestExecutionInput;
        let execution = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .preferred_workspace_id("mono-agent-007")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(
            &execution.id,
            "worker-1",
            "repo-1",
            "lease-1",
            "mono-agent-007",
            "/tmp/mono-agent-007",
        )
        .unwrap();
        db.set_run_transcript_path_if_unset(&execution.id, &transcript).unwrap();
        // started_at = NOW (within grace).
        db.force_started_at_for_test(&execution.id, now()).unwrap();

        let live = Arc::new(LiveWorkerStateRegistry::new());
        register_idle_slot(&live, 1, &execution.id, &work_item_id);
        let coordinator = make_coordinator(db.clone(), 2);

        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome.resumed, 0);
        assert_eq!(outcome.escalated, 0);
        assert_eq!(outcome.grace_skipped, 1);
        assert!(reaped.is_empty(), "grace skip must not reap: {reaped:?}");
    }

    #[tokio::test]
    async fn actively_working_slot_is_not_inspected() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let dead_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        live.register_spawn(
            1,
            &dead_id,
            "claude-opus-4-7",
            12345,
            Some(WorkItemBinding {
                work_item_id: work_item_id.clone(),
                work_item_name: "c".to_owned(),
                execution_id: dead_id.clone(),
            }),
        );
        // Drive to Working via PreToolUse — must be skipped.
        live.apply_event(
            1,
            &boss_protocol::WorkerEvent::PreToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
            },
        );
        let coordinator = make_coordinator(db.clone(), 2);

        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &NoopWorkerNudger, &mut HashSet::new()).await;

        assert_eq!(outcome, TransientRecoveryOutcome::default());
        assert!(reaped.is_empty(), "working slot must not be reaped: {reaped:?}");
    }

    #[tokio::test]
    async fn read_transcript_tail_handles_missing_file() {
        let lines = read_transcript_tail("/nonexistent/transcript.jsonl", 1024).await;
        assert!(lines.is_empty());
    }

    #[tokio::test]
    async fn read_transcript_tail_bounds_and_drops_partial_first_line() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("big.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        // A long padding line, then a couple of valid JSON lines.
        writeln!(f, "{}", "x".repeat(5000)).unwrap();
        writeln!(f, r#"{{"i":1}}"#).unwrap();
        writeln!(f, r#"{{"i":2}}"#).unwrap();
        drop(f);
        // max_bytes smaller than the file → seek into the padding line,
        // which gets dropped as a partial; the two JSON lines survive.
        let lines = read_transcript_tail(&path.to_string_lossy(), 64).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["i"], 1);
        assert_eq!(lines[1]["i"], 2);
    }

    #[tokio::test]
    async fn read_transcript_tail_parses_all_lines_when_under_max() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("small.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, r#"{{"i":1}}"#).unwrap();
        writeln!(f).unwrap(); // blank line — must be skipped, not parsed
        writeln!(f, r#"{{"i":2}}"#).unwrap();
        writeln!(f, "   ").unwrap(); // whitespace-only line — also skipped
        writeln!(f, r#"{{"i":3}}"#).unwrap();
        drop(f);
        // File is far under max_bytes → no seek, no dropped first line; every
        // complete JSON line is parsed and blank lines are skipped.
        let lines = read_transcript_tail(&path.to_string_lossy(), 1 << 20).await;
        assert_eq!(lines.len(), 3, "blank/whitespace lines must be skipped");
        assert_eq!(lines[0]["i"], 1);
        assert_eq!(lines[1]["i"], 2);
        assert_eq!(lines[2]["i"], 3);
    }

    #[tokio::test]
    async fn read_transcript_tail_skips_malformed_lines() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mixed.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, r#"{{"i":1}}"#).unwrap();
        writeln!(f, "this is not json").unwrap();
        writeln!(f, r#"{{"i":2"#).unwrap(); // truncated/invalid JSON (no closing brace)
        writeln!(f, r#"{{"i":3}}"#).unwrap();
        drop(f);
        // Non-JSON and malformed lines are dropped rather than erroring; the
        // two well-formed lines survive in order.
        let lines = read_transcript_tail(&path.to_string_lossy(), 1 << 20).await;
        assert_eq!(lines.len(), 2, "malformed lines must be skipped, not fatal");
        assert_eq!(lines[0]["i"], 1);
        assert_eq!(lines[1]["i"], 3);
    }

    #[test]
    fn clip_trims_and_collapses_newlines() {
        // Leading/trailing whitespace is trimmed and embedded newlines
        // become single spaces.
        assert_eq!(clip("  hello  ", 100), "hello");
        assert_eq!(clip("line1\nline2\nline3", 100), "line1 line2 line3");
        // Trim happens before newline replacement, so surrounding blank
        // lines are removed entirely.
        assert_eq!(clip("\n  middle  \n", 100), "middle");
    }

    #[test]
    fn clip_returns_short_string_unchanged() {
        // At/under max_bytes → returned as-is, no ellipsis.
        let s = "short error";
        let out = clip(s, s.len());
        assert_eq!(out, s);
        assert!(!out.contains('…'), "no ellipsis when within budget");

        let out = clip("tiny", 100);
        assert_eq!(out, "tiny");
        assert!(!out.contains('…'));
    }

    #[test]
    fn clip_truncates_overlong_ascii_with_ellipsis() {
        let s = "x".repeat(1000);
        let out = clip(&s, 10);
        assert!(out.ends_with('…'), "over-length output must end with ellipsis");
        // The retained prefix (everything before the ellipsis) stays within
        // the byte budget.
        let prefix = out.strip_suffix('…').unwrap();
        assert!(prefix.len() <= 10, "prefix {} bytes must be <= max_bytes", prefix.len());
        assert_eq!(prefix, "x".repeat(10));
    }

    #[test]
    fn clip_truncation_respects_utf8_char_boundary() {
        // '世' is 3 bytes; 10 of them = 30 bytes. max_bytes = 8 lands inside
        // the third character — clip must walk back to a char boundary (6)
        // and must NOT panic.
        let s = "世".repeat(10);
        let out = clip(&s, 8);
        assert!(out.ends_with('…'));
        let prefix = out.strip_suffix('…').unwrap();
        assert_eq!(prefix, "世世", "must walk back to the char boundary at 6");
        assert!(prefix.len() <= 8);

        // 'é' is 2 bytes; an odd max_bytes lands mid-codepoint and must also
        // walk back without panicking.
        let s = "é".repeat(10);
        let out = clip(&s, 5);
        assert!(out.ends_with('…'));
        let prefix = out.strip_suffix('…').unwrap();
        assert_eq!(prefix, "éé", "must walk back to the char boundary at 4");
        assert!(prefix.len() <= 5);
    }

    #[test]
    fn nudge_only_non_human_parked_workers() {
        let live = LiveWorkerStateRegistry::new();
        live.register_spawn(1, "run-1", "claude-opus-4-7", 0, None);
        for activity in WorkerActivity::ALL {
            let expected = match activity {
                WorkerActivity::Idle
                | WorkerActivity::WaitingForInput
                | WorkerActivity::WaitingOnWork
                | WorkerActivity::WaitOverdue => true,
                WorkerActivity::Spawning
                | WorkerActivity::Working
                | WorkerActivity::Errored
                | WorkerActivity::Terminated => false,
            };
            live.set_activity_for_test(1, *activity);
            let state = live.get(1).unwrap();
            assert_eq!(can_nudge(&live, &state), expected, "{activity:?}");
        }

        live.apply_event(
            1,
            &WorkerEvent::Notification {
                session_id: "s".into(),
                message: "Claude needs your permission to use Bash".into(),
            },
        );
        live.set_activity_for_test(1, WorkerActivity::WaitingForInput);
        let state = live.get(1).unwrap();
        assert!(live.has_blocking_prompt(1));
        assert!(!can_nudge(&live, &state), "a blocking prompt is the owner's");
    }

    #[tokio::test]
    async fn recovery_inspects_idle_transcripts_but_leaves_starting_and_working_workers_alone() {
        for (activity, expected_nudges) in [
            (WorkerActivity::Idle, 1),
            (WorkerActivity::Spawning, 0),
            (WorkerActivity::Working, 0),
        ] {
            let (dir, db) = open_db();
            let product_id = create_product(&db);
            let work_item_id = create_active_chore(&db, &product_id, "test chore");
            let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
            let db = Arc::new(db);
            let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);
            let live = Arc::new(LiveWorkerStateRegistry::new());
            let coordinator = make_coordinator(db.clone(), 2);
            let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
            let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
            register_idle_slot(&live, slot_id, &exec_id, &work_item_id);
            live.set_activity_for_test(slot_id, activity);
            let nudger = RecordingNudger::new();
            let mut nudged = HashSet::new();
            let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut nudged).await;
            assert_eq!(outcome.nudged, expected_nudges, "{activity:?}");
            assert_eq!((outcome.resumed, outcome.escalated), (0, 0));
            assert!(reaped.is_empty());
            assert_eq!(nudged.contains(&exec_id), expected_nudges == 1);
            assert_eq!(nudger.nudged_ids().await.len(), expected_nudges);
            assert_eq!(sink.events().await.len(), expected_nudges);
            assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
            if expected_nudges == 0 {
                assert_eq!(outcome, TransientRecoveryOutcome::default());
                assert_eq!(live.get(slot_id).unwrap().activity, activity);
                assert!(live.get(slot_id).unwrap().recovery_status.is_none());
            } else {
                assert!(live.get(slot_id).unwrap().recovery_status.is_some());
            }
        }
    }

    // ─── event-driven reconcile (TransientErrorIdle) ───────────────────

    /// [`run_for_execution`] must reconcile the named execution the same
    /// way one iteration of the full sweep would — first preferring the
    /// cheap nudge path for an alive-idle worker.
    #[tokio::test]
    async fn run_for_execution_nudges_the_named_execution() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let policy = RecoveryPolicy::default();
        let nudger = RecordingNudger::new();
        let reaper = RecordingReaper::new();
        let cube = RecordingCube::default();
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let cx = RecoveryContext {
            work_db: &db,
            live_states: &live,
            coordinator: coordinator.clone(),
            dispatch_events: sink.as_ref(),
            policy: &policy,
            nudger: &nudger,
            reaper: &reaper,
            cube_client: &cube,
            host_adapters: &StubHosts(None),
            throttle: &throttle,
        };
        let mut nudged = HashSet::new();

        let outcome = run_for_execution(&cx, &mut nudged, now(), &exec_id).await;

        assert_eq!(
            outcome.nudged, 1,
            "event-driven reconcile should nudge the named execution"
        );
        assert_eq!(nudger.nudged_ids().await, vec![exec_id.clone()]);
        assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
    }

    /// A `TransientErrorIdle` event naming an execution with no matching
    /// live slot (already torn down, or the id doesn't exist) must be a
    /// safe no-op rather than erroring or panicking.
    #[tokio::test]
    async fn run_for_execution_with_unknown_execution_id_is_a_no_op() {
        let (_dir, db) = open_db();
        let db = Arc::new(db);
        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let policy = RecoveryPolicy::default();
        let reaper = RecordingReaper::new();
        let cube = RecordingCube::default();
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let cx = RecoveryContext {
            work_db: &db,
            live_states: &live,
            coordinator: coordinator.clone(),
            dispatch_events: sink.as_ref(),
            policy: &policy,
            nudger: &NoopWorkerNudger,
            reaper: &reaper,
            cube_client: &cube,
            host_adapters: &StubHosts(None),
            throttle: &throttle,
        };
        let mut nudged = HashSet::new();

        let outcome = run_for_execution(&cx, &mut nudged, now(), "no-such-execution").await;

        assert_eq!(outcome, TransientRecoveryOutcome::default());
        assert!(sink.events().await.is_empty());
    }

    /// Idempotency: events are hints, not commands — a redelivered (or
    /// duplicate) `TransientErrorIdle` for an execution an earlier
    /// delivery already resolved must not act a second time.
    /// `run_for_execution` re-reads the live-worker snapshot on every
    /// call, so once the first delivery's orphan+respawn releases the
    /// slot, a second delivery for the same execution id finds nothing
    /// to act on.
    #[tokio::test]
    async fn run_for_execution_redelivered_after_resume_is_a_safe_no_op() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);

        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let policy = RecoveryPolicy::default();
        let reaper = RecordingReaper::new();
        let cube = RecordingCube::default();
        let throttle = std::sync::Mutex::new(CreditRecoveryThrottle::default());
        let cx = RecoveryContext {
            work_db: &db,
            live_states: &live,
            coordinator: coordinator.clone(),
            dispatch_events: sink.as_ref(),
            policy: &policy,
            // NoopWorkerNudger always fails, so the first delivery falls
            // straight through to orphan+respawn and settles the
            // execution in one call.
            nudger: &NoopWorkerNudger,
            reaper: &reaper,
            cube_client: &cube,
            host_adapters: &StubHosts(None),
            throttle: &throttle,
        };
        let mut nudged = HashSet::new();

        let first = run_for_execution(&cx, &mut nudged, now(), &exec_id).await;
        assert_eq!(first.resumed, 1, "first delivery should orphan+respawn");
        assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Orphaned);

        let second = run_for_execution(&cx, &mut nudged, now(), &exec_id).await;
        assert_eq!(
            second,
            TransientRecoveryOutcome::default(),
            "redelivered event for an already-settled execution must no-op, not resume again",
        );

        let events = sink.events().await;
        assert_eq!(
            events.len(),
            1,
            "only the first delivery should have produced a dispatch event",
        );
    }

    /// Mirrors `spawn_loop`'s `transient_error_idle.recv(), if
    /// !subscription_closed` select arm in isolation: a queued event is
    /// consumed exactly once, the `None` branch (bus dropped) fires
    /// exactly once, and — critically — once closed the guard routes
    /// every later loop iteration away from `recv()` instead of
    /// re-polling a closed subscription forever.
    #[tokio::test]
    async fn transient_error_idle_arm_reconciles_once_and_parks_after_close() {
        use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};

        let bus = EventBus::new();
        let mut sub = bus.subscribe(TopicFilter::kind(EventKind::TransientErrorIdle));

        let mut subscription_closed = false;
        let mut reconciled: Vec<String> = Vec::new();
        let mut none_branch_hits = 0u32;
        let mut arm_polls_after_close = 0u32;

        bus.publish(Event::TransientErrorIdle {
            execution_id: "exec-1".to_owned(),
        });
        // Close the sender side (drop the bus) so a later poll of the
        // same subscription sees the closed-channel `None`.
        drop(bus);

        for _ in 0..8 {
            tokio::select! {
                biased;
                event = sub.recv(), if !subscription_closed => {
                    match event {
                        Some(Event::TransientErrorIdle { execution_id }) => {
                            reconciled.push(execution_id);
                        }
                        Some(_) => {}
                        None => {
                            subscription_closed = true;
                            none_branch_hits += 1;
                        }
                    }
                }
                _ = tokio::task::yield_now(), if subscription_closed => {
                    arm_polls_after_close += 1;
                }
            }
        }

        assert_eq!(
            reconciled,
            vec!["exec-1".to_owned()],
            "the queued event must be reconciled before the subscription closes",
        );
        assert_eq!(
            none_branch_hits, 1,
            "the None branch must fire exactly once, not repeatedly"
        );
        assert_eq!(
            arm_polls_after_close, 6,
            "once closed, the guard must route every remaining iteration away from `recv()` \
             instead of re-polling it — proof the arm cannot busy-spin",
        );
    }

    const RATE_LIMIT_LINE: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"API Error: 429 too many requests. Retry after 8s"}]}}"#;
    const QUOTA_LINE: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"role":"assistant","content":[{"type":"text","text":"Usage limit reached · resets in 2h"}]}}"#;

    #[tokio::test]
    async fn short_rate_limit_on_a_live_worker_nudges_instead_of_requeueing() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "rate.jsonl", &[NORMAL_LINE, RATE_LIMIT_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);
        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);
        let nudger = RecordingNudger::new();
        let (outcome, _sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;
        assert_eq!(
            outcome.nudged, 1,
            "short rate limits stay on the nudge path: {outcome:?}"
        );
        assert_eq!(outcome.resumed, 0);
        assert!(reaped.is_empty());
        assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
        assert!(db.list_driver_exhaustion().unwrap().is_empty());
        assert!(nudger.nudged_ids().await.contains(&exec_id));
    }

    #[tokio::test]
    async fn three_quota_sweeps_on_one_item_never_file_attention() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        db.update_work_item(
            &product_id,
            crate::work::WorkItemPatch {
                default_driver: Some("claude".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let work_item_id = create_active_chore(&db, &product_id, "quota bounce");
        let db = Arc::new(db);
        let mut exec_id = None;
        for pass in 0..3 {
            let transcript = write_transcript(&dir, &format!("quota-{pass}.jsonl"), &[NORMAL_LINE, QUOTA_LINE]);
            let current = if pass == 0 {
                create_running_execution(&db, &work_item_id, &transcript, 2)
            } else {
                let successor = db
                    .list_executions(Some(&work_item_id))
                    .unwrap()
                    .into_iter()
                    .find(|execution| execution.status == ExecutionStatus::Ready)
                    .unwrap();
                db.start_execution_run_on_host(
                    &successor.id,
                    "worker-1",
                    "repo-1",
                    "lease-1",
                    "mono-agent-007",
                    "/tmp/mono-agent-007",
                    "local",
                )
                .unwrap();
                db.set_run_transcript_path_if_unset(&successor.id, &transcript).unwrap();
                let old_started = boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(600);
                db.force_started_at_for_test(&successor.id, old_started).unwrap();
                successor.id
            };
            let live = Arc::new(LiveWorkerStateRegistry::new());
            let coordinator = make_coordinator(db.clone(), 2);
            let worker_id = coordinator.worker_pool().claim_worker(&current, None).await.unwrap();
            let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
            register_idle_slot(&live, slot_id, &current, &work_item_id);
            let nudger = RecordingNudger::new();
            let (outcome, _sink, _reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut HashSet::new()).await;
            assert_eq!(outcome.resumed, 1, "pass {pass}: {outcome:?}");
            assert_eq!(outcome.escalated, 0);
            assert_eq!(db.get_execution(&current).unwrap().status, ExecutionStatus::Orphaned);
            assert_eq!(db.get_execution(&current).unwrap().transient_failure_count, 2);
            assert!(db.list_attention_items(&current).unwrap().iter().all(
                |item| item.kind != boss_engine_storage_values::attention_kinds::CHURN_GUARD_PARKED_ATTENTION_KIND
            ));
            exec_id = Some(current);
        }
        assert!(exec_id.is_some());
        assert_eq!(db.count_recent_terminal_executions(&work_item_id, 0, None).unwrap(), 0);
        assert!(
            db.list_attention_items_for_work_item(&work_item_id)
                .unwrap()
                .iter()
                .all(|item| item.kind != boss_engine_storage_values::attention_kinds::CHURN_GUARD_PARKED_ATTENTION_KIND)
        );
    }

    #[path = "transient_recovery_agy_sweep_tests.rs"]
    mod agy_sweep_tests;

    #[path = "transient_recovery_driver_extract_tests.rs"]
    mod driver_extract_tests;
}
