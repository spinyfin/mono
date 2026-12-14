//! Periodic reconciler that detects and reaps active worker slots
//! whose underlying OS process has died.
//!
//! Complements the orphan-active sweep in [`crate::orphan_sweep`]. The
//! orphan sweep detects chores in `active` status with no live
//! execution in the worker pool. This sweep detects chores whose
//! execution IS still claimed in the pool, but the backing OS process
//! is dead (killed, OOM, crash). Without this, a kill-9'd worker
//! leaves the pool slot claimed forever and the orphan sweep skips the
//! chore ("already claimed"), leaving it stuck in Doing indefinitely.
//!
//! ## Algorithm
//!
//! 1. Snapshot [`crate::live_worker_state::LiveWorkerStateRegistry`] to
//!    get every active slot's `(slot_id, run_id, shell_pid, activity)`.
//! 2. For each slot with `shell_pid > 0` and non-terminal activity:
//!    1. Look up the execution in the DB (age guard: skip if
//!       `started_at` is within [`DEAD_PID_GRACE_SECS`] seconds or
//!       `None`, to avoid racing a fresh dispatch whose worker is still
//!       spinning up).
//!    2. Probe liveness via `kill(pid, 0)`:
//!       - `ESRCH` → process does not exist → proceed.
//!       - `0` (alive) or `EPERM` (alive, not ours) → skip.
//!       - Other errors → conservative skip with a warning.
//!    3. Corroborate a `Dead` verdict against recent in-execution hook
//!       activity (see below). If the worker is demonstrably alive, the
//!       tracked pid was the wrong identity — skip, do not reap.
//! 3. For dead PIDs with no corroborating activity:
//!    1. Mark the execution `orphaned` in the DB.
//!    2. Append an `[engine-reconcile]` audit line to the work-item audit ledger.
//!    3. Release the worker pool slot so the orphan sweep can redispatch.
//!    4. Emit a `dead_pid_reconcile` dispatch event.
//!    5. Kick the coordinator.
//!
//! ## What this sweep can NOT see, and who covers it
//!
//! `kill(pid, 0)` answers "does this pid exist?" — not "is this pid the
//! driver?". A worker pane whose driver binary never executed still hosts
//! an idle login shell, and that shell answers `kill(pid, 0)` alive
//! forever, so this sweep skips the slot on every pass. On 2026-07-30 that
//! made this module the named-but-ineffective backstop for a slot that
//! held an interactive slot and a cube workspace lease indefinitely.
//!
//! That gap is deliberately NOT closed here: probing whether a pid is "the
//! right process" from the engine is a heuristic, and this sweep's whole
//! value is that its signal (`ESRCH`) is unambiguous. Instead
//! [`crate::spawn_ack_sweep`]'s driver-start pass owns the question, using
//! a structural driver-originated signal (a hook event or a
//! `transcript_path`) rather than process introspection. This sweep
//! remains the correct and sole owner of "a pid we did observe has since
//! died"; it is no longer the last line of defence for "the driver never
//! started".
//!
//! ## False-positive guards
//!
//! The [`DEAD_PID_GRACE_SECS`] (30 s) guard skips executions whose
//! `started_at` is too recent. A worker with no `started_at` yet
//! (pane hasn't begun) is also skipped.
//!
//! ### Liveness corroboration (the shell-pid false-reap fix)
//!
//! The registered `shell_pid` is the tmux `#{pane_pid}` captured once
//! at session creation. That identity is
//! not stable for the worker's lifetime: a wrapper/login shell can exit
//! or `exec` while the real `claude` process lives on under a different
//! pid, and macOS aggressively reuses pids (the observed reused pid,
//! 98601, appears in the dispatch log of several *older*, long-dead
//! executions). So a bare `kill(pid, 0) == ESRCH` is *not* proof the
//! worker is dead — it can equally mean "the transient process we
//! happened to snapshot has exited while the worker keeps running".
//! Trusting it alone reaped a live worker mid-tool-call: the run kept
//! emitting transcript events for a full minute after the engine logged
//! its pid "not found".
//!
//! The engine holds a fresher, identity-independent liveness signal:
//! [`boss_protocol::LiveWorkerState::last_event_at`], stamped on every
//! hook event ([`crate::live_worker_state::LiveWorkerStateRegistry::apply_event`]).
//! A worker that is actively producing transcript events cannot be dead,
//! whatever an unrelated pid probe says. So a `Dead` verdict is
//! corroborated before it is trusted: if the slot emitted a hook within
//! [`DEAD_PID_CORROBORATION_SECS`], *or* has a tool in flight, and that
//! activity is attributed to *this* execution (event at/after the
//! execution's own `started_at`, guarding against a recycled slot's
//! prior-run timestamp — cf. [`crate::stale_worker_sweep`]), the worker
//! is presumed alive and the reap is skipped. A genuinely dead worker
//! goes quiet, so its `last_event_at` ages out of the window and a later
//! pass reaps it — no false reap, at worst a bounded delay on a true one.
//!
//! ## Cadence
//!
//! Runs every 60 seconds and fires once immediately on boot (same
//! pattern as [`crate::orphan_sweep`]).
//!
//! ## Immediate reconciliation
//!
//! [`reap_driver_exit_at_pane_input`] is the event-driven counterpart: the
//! pane-input boundary calls it when its fresh foreground-driver check finds
//! the agent gone. It shares [`run_one_pass`]'s reap effects but skips the
//! grace period and PID probe, since that is a direct observation rather
//! than a speculative one.
//!
//! ## Every vanished process is a death
//!
//! Every registered driver's process is contracted to outlive its turns, so
//! a vanished process always means a dead worker here. That was not always
//! true: `codex exec` served one turn per process and exited by design, and
//! reading that exit as a crash once reaped a cleanly finished Codex run 160
//! ms after it succeeded and redispatched the same chore ~20 times. Codex
//! was moved to a persistent interactive TUI to close that gap (see
//! `docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`), and the
//! classification/drain machinery that distinguished a one-shot driver's
//! expected exit from a death was removed along with the last driver that
//! needed it. A future one-shot driver must rebuild that machinery, not rely
//! on anything left here.

use std::sync::Arc;
use std::time::Duration;

use boss_protocol::{LiveWorkerState, WorkExecution};

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::work::WorkDb;
use boss_execution_contracts::{CubeClient, try_worker_id_for_slot};

/// Grace period after `started_at` (epoch seconds) during which we
/// skip PID probing. Guards against racing a fresh dispatch whose pane
/// is still spinning up and may not have fully exec'd its shell yet.
pub const DEAD_PID_GRACE_SECS: i64 = 30;

/// A `kill(pid, 0) == ESRCH` verdict on the periodic sweep is only
/// trusted if the worker has *also* gone quiet for at least this long.
/// Alias for [`crate::durable_liveness::CORROBORATION_WINDOW_SECS`] — the
/// corroboration window (and the decision logic that consults it,
/// [`crate::durable_liveness::corroborating_liveness`]) now lives in
/// `durable_liveness` so every durable-pid probe caller
/// ([`crate::dead_pid_sweep`], [`crate::dead_pane_sweep`], and the
/// re-dispatch guard in [`crate::orphan_sweep`]) applies the identical rule
/// instead of each carrying its own. Kept as a local alias so this module's
/// extensive doc references to the name stay valid.
pub const DEAD_PID_CORROBORATION_SECS: i64 = crate::durable_liveness::CORROBORATION_WINDOW_SECS;

/// Counts from one pass of the sweep; logged at `info` when activity
/// occurs.
///
/// The sweep builds this by starting from [`Default`] and incrementing as it
/// goes; the derived builder exists to satisfy the repo's giant-struct
/// convention, so adding a counter here stays additive for anyone who does
/// construct one explicitly (mirroring
/// [`boss_engine_stdout_progress::ReaderStats`]).
#[derive(bon::Builder, Debug, Default)]
pub struct DeadPidSweepOutcome {
    pub reaped: usize,
    pub alive_skipped: usize,
    pub unknown_pid_skipped: usize,
    pub grace_skipped: usize,
    /// Slots whose pid probed `Dead` but whose recent in-execution hook
    /// activity (or in-flight tool) contradicted the probe — the tracked
    /// pid was the wrong identity and the (live) worker was spared. Without
    /// this guard a live worker mid-tool-call would be falsely reaped when
    /// its registered shell pid was a transient or reused identity.
    pub live_corroborated_skipped: usize,
}

impl crate::sweep_loop::SweepOutcome for DeadPidSweepOutcome {
    fn has_activity(&self) -> bool {
        self.reaped > 0
    }

    fn log(&self) {
        tracing::info!(
            reaped = self.reaped,
            alive_skipped = self.alive_skipped,
            live_corroborated_skipped = self.live_corroborated_skipped,
            grace_skipped = self.grace_skipped,
            "dead-pid sweep: pass complete",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
/// Fires immediately on spawn so post-crash orphans are resolved on
/// engine boot without waiting for the first interval.
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    live_states: Arc<LiveWorkerStateRegistry>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    cube_client: Arc<dyn CubeClient>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        let live_states = Arc::clone(&live_states);
        let coordinator = Arc::clone(&coordinator);
        let dispatch_events = Arc::clone(&dispatch_events);
        let cube_client = Arc::clone(&cube_client);
        async move {
            run_one_pass(
                work_db.as_ref(),
                live_states.as_ref(),
                coordinator.clone(),
                dispatch_events.as_ref(),
                cube_client.as_ref(),
            )
            .await
        }
    })
}

/// Run a single dead-PID sweep pass. Returns a summary of what
/// happened; callers may log it.
///
/// Takes `coordinator` as `Arc` because kicking the scheduler
/// requires `Arc<ExecutionCoordinator>` — the kick path spawns a
/// tokio task that holds a reference.
pub async fn run_one_pass(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    cube_client: &dyn CubeClient,
) -> DeadPidSweepOutcome {
    let mut outcome = DeadPidSweepOutcome::default();
    let snapshot = live_states.snapshot();

    let now_epoch_secs: i64 = boss_engine_utils::epoch_time::now_epoch_secs();
    let grace_cutoff = now_epoch_secs - DEAD_PID_GRACE_SECS;

    for state in snapshot {
        // Skip slots with unknown PID (pane not yet reported a pid back).
        if state.shell_pid <= 0 {
            outcome.unknown_pid_skipped += 1;
            continue;
        }

        // Skip terminal slots the completion path already owns. Confirmed
        // death that only froze display (`observed_dead`) still needs this
        // pass: the live-status refresh guard marks Terminated without
        // releasing the registry entry or pool claim.
        if state.activity.is_terminal() && !live_states.is_observed_dead(&state.run_id) {
            continue;
        }

        let execution_id = &state.run_id;

        // Look up the execution for the age guard and work_item_id.
        let Some(execution) = crate::sweep_loop::lookup_execution_or_warn(
            work_db,
            execution_id,
            "dead-pid sweep: failed to look up execution; skipping slot",
        ) else {
            continue;
        };

        // Skip executions already in a terminal DB state (completion
        // path may have raced the sweep), except observed-dead slots
        // whose process is also gone: drop the retained registry entry
        // so pool_claim_sweep can release the claim.
        if execution.status.is_terminal() {
            if live_states.is_observed_dead(execution_id) && matches!(probe_pid(state.shell_pid), PidStatus::Dead) {
                release_reaped_execution(live_states, &coordinator, &state).await;
                outcome.reaped += 1;
            }
            continue;
        }

        // Grace-period guard: skip executions whose `started_at` is
        // within DEAD_PID_GRACE_SECS or not yet recorded. A missing
        // `started_at` means the pane hasn't fully exec'd yet.
        let started_epoch = execution.started_epoch();
        let started_epoch = match started_epoch {
            None => {
                outcome.grace_skipped += 1;
                continue;
            }
            Some(t) if t >= grace_cutoff => {
                outcome.grace_skipped += 1;
                continue;
            }
            Some(t) => t,
        };

        // Probe PID liveness via kill(pid, 0).
        match probe_pid(state.shell_pid) {
            PidStatus::Alive | PidStatus::PermissionDenied => {
                outcome.alive_skipped += 1;
                continue;
            }
            PidStatus::Unknown(err) => {
                tracing::warn!(
                    execution_id,
                    pid = state.shell_pid,
                    error = %err,
                    "dead-pid sweep: unexpected kill(0) error; skipping conservatively",
                );
                outcome.alive_skipped += 1;
                continue;
            }
            PidStatus::Dead => {
                // Fall through to reap.
            }
        }

        // Corroborate the `Dead` verdict before trusting it. The tracked
        // shell pid is a fragile identity — a wrapper shell that
        // exited/exec'd, or a reused pid — so `ESRCH` does not by itself
        // prove the worker is dead. If the worker emitted a hook within
        // DEAD_PID_CORROBORATION_SECS or has a tool in flight (attributed
        // to THIS execution), it is demonstrably alive and the reap is
        // skipped. See module docs; this is the false-reap guard for a
        // live worker whose shell pid was a transient or reused identity.
        if let Some(activity) =
            crate::durable_liveness::corroborating_liveness(live_states, execution_id, started_epoch, now_epoch_secs)
        {
            tracing::warn!(
                execution_id,
                pid = state.shell_pid,
                slot_id = state.slot_id,
                probe = "kill(pid,0)",
                probe_result = "ESRCH",
                corroborating_activity = %activity,
                "dead-pid sweep: pid probed dead but worker is demonstrably alive for this \
                 execution; the tracked shell pid was a transient/reused identity — NOT reaping \
                 (live-event false-reap guard)",
            );
            outcome.live_corroborated_skipped += 1;
            continue;
        }

        // The process is gone with no corroborating activity: the worker is
        // presumed genuinely dead. Capture what the probe and live-state
        // actually observed so the reap is explainable from the run's record
        // and the dispatch tail — so a reaped run's transcript never just
        // stops with no indication of why.
        let observation = LivenessProbeObservation::from_dead_probe(&state, now_epoch_secs);
        let reason = format!(
            "dead-pid-reconcile: shell PID {} not found (kill(pid,0)=ESRCH); {}; \
             no live-event corroboration within {DEAD_PID_CORROBORATION_SECS}s — process presumed dead",
            state.shell_pid,
            observation.activity_summary(),
        );
        let reaped = reap_dead_execution(
            work_db,
            live_states,
            coordinator.clone(),
            dispatch_events,
            &state,
            &execution,
            ReapOptions::builder()
                .reason(&reason)
                .now_epoch_secs(now_epoch_secs)
                .cube_client(cube_client)
                .probe_observation(&observation)
                .evidence(DeathEvidence::PidProbe)
                .build(),
        )
        .await;
        if reaped {
            outcome.reaped += 1;
        }
    }

    outcome
}

/// Immediately reap the execution behind `run_id` after a direct observation
/// at the pane-input boundary: the worker's CLI has returned and a shell (or
/// nothing) owns the pane, so delivering text would type into a shell.
///
/// Unlike [`run_one_pass`], this skips [`DEAD_PID_GRACE_SECS`] and the
/// `kill(pid, 0)` liveness probe: those exist to protect the periodic
/// sweep's *speculative* signal (a PID it can no longer find) from
/// racing a worker that is merely slow to start. Here the caller has made
/// a *direct observation*, so there is
/// nothing to protect against racing — waiting the grace period would
/// only delay reconciliation for no benefit. Returns `true` if an
/// execution was actually reaped.
pub async fn reap_driver_exit_at_pane_input(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    cube_client: &dyn CubeClient,
    run_id: &str,
) -> bool {
    reap_live_nonterminal_worker(
        work_db,
        live_states,
        coordinator,
        dispatch_events,
        cube_client,
        run_id,
        "driver-exited: worker driver exited before the engine delivered pane input",
        DeathEvidence::DriverExitAtPaneInput,
    )
    .await
}

/// Reap a worker the engine itself observed as dead (tmux `#{pane_dead}`,
/// an absent session after pid corroboration, a spawn-token mismatch).
/// Unlike [`reap_driver_exit_at_pane_input`], `reason` is recorded as-is, so
/// the durable narrative names the evidence the caller actually had.
pub async fn reap_observed_worker_death(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    cube_client: &dyn CubeClient,
    run_id: &str,
    reason: &str,
) -> bool {
    reap_live_nonterminal_worker(
        work_db,
        live_states,
        coordinator,
        dispatch_events,
        cube_client,
        run_id,
        reason,
        DeathEvidence::TmuxObservation,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn reap_live_nonterminal_worker(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    cube_client: &dyn CubeClient,
    run_id: &str,
    reason: &str,
    evidence: DeathEvidence,
) -> bool {
    let Some(state) = live_states.snapshot().into_iter().find(|s| s.run_id == run_id) else {
        tracing::warn!(
            run_id,
            "dead-worker reap: no live slot found for run_id (already released?)"
        );
        return false;
    };

    if state.activity.is_terminal() && !matches!(evidence, DeathEvidence::TmuxObservation) {
        // Already finalized via the normal completion path; nothing to do.
        return false;
    }

    let Some(execution) = crate::sweep_loop::lookup_execution_or_warn(
        work_db,
        run_id,
        "dead-worker reap: failed to look up execution; skipping reap",
    ) else {
        return false;
    };

    if execution.status.is_terminal() {
        // Completion path raced this reap; nothing to do.
        return false;
    }

    let now_epoch_secs: i64 = boss_engine_utils::epoch_time::now_epoch_secs();
    reap_dead_execution(
        work_db,
        live_states,
        coordinator,
        dispatch_events,
        &state,
        &execution,
        ReapOptions::builder()
            .reason(reason)
            .now_epoch_secs(now_epoch_secs)
            .cube_client(cube_client)
            .evidence(evidence)
            .build(),
    )
    .await
}

/// What the liveness probe and live-state observed at the moment a
/// periodic-sweep reap was decided. Recorded on the reap's `tracing` log
/// and `dead_pid_reconcile` dispatch-event details so a future death is
/// explainable from the run's record — a reaped run's transcript must
/// never "just stop" with no indication of why.
/// Only produced on the speculative periodic path; a direct pane-input
/// observation has no probe to describe.
struct LivenessProbeObservation {
    /// The liveness probe performed, e.g. `"kill(pid,0)"`.
    probe: &'static str,
    /// The probe's raw result, e.g. `"ESRCH"`.
    result: &'static str,
    /// The slot's last hook timestamp (ISO-8601), if any.
    last_event_at: Option<String>,
    /// Age of `last_event_at` in seconds at reap time, if parseable.
    last_event_age_secs: Option<i64>,
    /// Tool in flight at reap time (unbalanced `PreToolUse`), if any.
    current_tool: Option<String>,
}

impl LivenessProbeObservation {
    /// Build the observation for a `kill(pid,0)==ESRCH` verdict from the
    /// slot's live state.
    fn from_dead_probe(state: &LiveWorkerState, now_epoch_secs: i64) -> Self {
        let last_event_age_secs = state
            .last_event_at
            .as_deref()
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch)
            .map(|e| now_epoch_secs - e);
        Self {
            probe: "kill(pid,0)",
            result: "ESRCH",
            last_event_at: state.last_event_at.clone(),
            last_event_age_secs,
            current_tool: state.current_tool.clone(),
        }
    }

    /// One-line human summary of the live-state activity at reap time,
    /// folded into the orphan `reason` recorded on the run record.
    fn activity_summary(&self) -> String {
        let event = match (&self.last_event_at, self.last_event_age_secs) {
            (Some(at), Some(age)) => format!("last hook {at} ({age}s ago)"),
            (Some(at), None) => format!("last hook {at}"),
            (None, _) => "no hook event ever observed".to_owned(),
        };
        match &self.current_tool {
            Some(tool) => format!("{event}, tool `{tool}` in flight"),
            None => format!("{event}, no tool in flight"),
        }
    }

    /// The observation as JSON fields for the dispatch-event details.
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "probe": self.probe,
            "probe_result": self.result,
            "last_event_at": self.last_event_at,
            "last_event_age_secs": self.last_event_age_secs,
            "current_tool": self.current_tool,
        })
    }
}

/// What established that a worker was dead. Recorded in the orphan audit
/// line and as `detection_source` on the `dead_pid_reconcile` event, so the
/// durable narrative never claims stronger evidence than the caller had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeathEvidence {
    /// The periodic sweep's `kill(pid, 0) == ESRCH` verdict, corroborated
    /// against hook activity.
    PidProbe,
    /// The engine read tmux state directly (`#{pane_dead}`, an absent
    /// session after pid corroboration, a spawn-token mismatch).
    TmuxObservation,
    /// The pane-input boundary's fresh foreground-driver check found the
    /// agent's CLI had returned.
    DriverExitAtPaneInput,
}

impl DeathEvidence {
    fn as_str(self) -> &'static str {
        match self {
            Self::PidProbe => "pid_probe",
            Self::TmuxObservation => "tmux_observation",
            Self::DriverExitAtPaneInput => "driver_exit_at_pane_input",
        }
    }

    /// Phrase for the orphan audit line. A foreground-driver refusal is
    /// deliberately not labelled as a PID probe: that would hide the safety
    /// boundary that refused pane input before a shell could receive it.
    fn audit_source(self) -> &'static str {
        match self {
            Self::PidProbe => "a PID probe",
            Self::TmuxObservation => "a tmux observation",
            Self::DriverExitAtPaneInput => "the pre-write driver liveness check",
        }
    }
}

/// Per-reap parameters that don't identify *what* is being reaped (that's
/// `state`/`execution`) but *how* to record and report the reap. Bundled
/// to keep [`reap_dead_execution`]'s argument count under the
/// `clippy::too_many_arguments` threshold.
#[derive(bon::Builder)]
struct ReapOptions<'a> {
    reason: &'a str,
    now_epoch_secs: i64,
    /// What the liveness probe observed, when the reap came from the
    /// speculative periodic sweep. `None` for a direct pane-input
    /// reap, which has no speculative probe to describe.
    probe_observation: Option<&'a LivenessProbeObservation>,
    /// What established that the worker was dead.
    evidence: DeathEvidence,
    /// Used to best-effort force-release the reaped execution's cube lease
    /// (if any) — see the release step in [`reap_dead_execution`].
    cube_client: &'a dyn CubeClient,
}

/// Shared reap effects for a single dead worker: mark the execution
/// orphaned, back up uncommitted workspace work, append the
/// `[engine-reconcile]` audit line, release the pool slot, and emit a
/// `dead_pid_reconcile` dispatch event. Shared between [`run_one_pass`],
/// [`reap_driver_exit_at_pane_input`], and [`reap_observed_worker_death`] so all
/// paths — the periodic sweep, a directly observed pane-input-boundary
/// death, and a death the engine itself observed in tmux — leave the DB,
/// pool, and audit trail in the same shape.
/// Returns `false` (with no other effect) if the DB write to mark the
/// execution orphaned fails.
async fn reap_dead_execution(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    state: &LiveWorkerState,
    execution: &WorkExecution,
    options: ReapOptions<'_>,
) -> bool {
    let ReapOptions {
        reason,
        now_epoch_secs,
        cube_client,
        probe_observation,
        evidence,
    } = options;
    let execution_id = &state.run_id;

    tracing::info!(
        execution_id,
        work_item_id = %execution.work_item_id,
        pid = state.shell_pid,
        slot_id = state.slot_id,
        probe = probe_observation.map(|o| o.probe),
        probe_result = probe_observation.map(|o| o.result),
        last_event_at = probe_observation.and_then(|o| o.last_event_at.as_deref()),
        last_event_age_secs = probe_observation.and_then(|o| o.last_event_age_secs),
        current_tool = probe_observation.and_then(|o| o.current_tool.as_deref()),
        reason,
        "dead-pid reconcile: reaping execution and releasing slot",
    );

    // Mark the execution orphaned so the DB reflects the crash and
    // bossctl agents transcript <exec-id> still works.
    if let Err(err) = work_db.mark_execution_orphaned(execution_id, reason) {
        tracing::warn!(
            execution_id,
            ?err,
            "dead-pid reconcile: failed to mark execution orphaned; skipping reap",
        );
        return false;
    }

    // Freeze status before slow teardown/backup work yields to the summarizer.
    live_states.mark_terminated(execution_id);

    // Every dead-worker reap removes this slot from the live-state registry.
    // Resolve the work item's stale-worker attention before that happens so
    // the periodic sweep, the pane-input path, and tmux-observed death path
    // cannot strand an attention item after the slot is gone.
    crate::stale_worker_sweep::resolve_stale_worker_attention_for_execution(work_db, execution);

    // Capture any remaining on-disk transcript usage before driver teardown
    // removes per-run state outside the workspace.
    crate::run_cost::capture_reconcile_final_run_cost_for_execution(
        work_db,
        execution_id,
        crate::run_cost::process_run_cost_capture(),
    )
    .await;

    // Reap termination path (dead-pid reconcile): tear down any
    // driver-owned state outside the workspace. `mark_execution_orphaned`
    // preserves `workspace_path`, so the pre-call `execution` snapshot is
    // still current.
    crate::driver_teardown::teardown_driver_workspace(
        work_db,
        execution_id,
        execution.workspace_path.as_deref().map(std::path::Path::new),
        crate::driver_teardown::TeardownReason::DeadPidReconcile,
    )
    .await;

    // Append [engine-reconcile] audit line to the work-item audit ledger
    // so a human inspecting the chore can see why it was reset.
    let detection_source = evidence.audit_source();
    if execution.kind.holds_cube_lease()
        && let Some(work_item_id) = &state.work_item_id
        && let Err(err) = crate::reconcile_audit::append_reconcile_audit(
            work_db,
            work_item_id,
            now_epoch_secs,
            &format!(
                "dead worker (exec {execution_id}) detected via {detection_source}; chore reset to todo for redispatch"
            ),
        )
    {
        tracing::warn!(
            work_item_id,
            ?err,
            "dead-pid reconcile: failed to append audit line to ledger (non-fatal)",
        );
    }

    // `mark_execution_orphaned` keeps lease columns on the row for provenance,
    // but THIS reap's redispatch path is the plain orphan-active sweep, which
    // creates an entirely fresh execution with no memory of the old lease — so
    // release here or the workspace stays leased to a terminal row forever.
    if execution.cube_lease_id.is_some() {
        crate::workspace_lease_release::release_lease_after_inferred_death(
            work_db,
            execution,
            crate::workspace_lease_release::PaneStatus::Gone,
            None,
            Some(cube_client),
            cube_client.force_release_lease(
                execution.cube_lease_id.as_deref().expect("lease checked"),
                Some("dead-pid reconcile: worker process gone"),
            ),
        )
        .await;
    } else {
        // No lease means no release gate to stop the run's detached
        // processes at; stop them here.
        crate::workspace_lease_release::reap_leaseless_run_processes(work_db, execution).await;
    }

    // Drop the live-state entry BEFORE releasing the pool slot. The pool
    // claim and the live-state entry are two independent pieces of
    // engine-side bookkeeping for the same slot; releasing only the pool
    // claim here (as this reap used to) leaves `LiveWorkerStateRegistry`
    // reporting the reaped run as still live on this slot. That desync is
    // exactly what let a slot the engine considers free get re-claimed and
    // rejected `SlotBusy` when the app tried to attach a viewer to a slot
    // it still shows — the stale live-state entry also hides the slot from
    // `husk_pane_sweep` (which only ever treats a slot as a husk when the
    // engine has NO live-tracked run there), so the stray pane was never
    // detected and retired either. Clearing it here restores both
    // invariants: `bossctl agents list` stops reporting a dead run as
    // live, and any leftover viewer or tmux session on this slot becomes
    // visible to the husk-pane sweep for automatic retirement.
    release_reaped_execution(live_states, &coordinator, state).await;

    // Structured event for bossctl dispatch tail. Fold in what the
    // liveness probe observed (probe type, result, and the live-state
    // activity snapshot) so an operator can see exactly why the engine
    // concluded the worker was dead — not just that it did.
    let mut details = serde_json::json!({
        "dead_pid": state.shell_pid,
        "slot_id": state.slot_id,
        "detection_source": evidence.as_str(),
    });
    if let Some(observation) = probe_observation
        && let Some(obj) = details.as_object_mut()
        && let serde_json::Value::Object(probe) = observation.to_json()
    {
        obj.extend(probe);
    }
    dispatch_events
        .emit(
            DispatchEvent::new(Stage::DeadPidReconcile, Outcome::Ok, execution_id)
                .with_work_item(&execution.work_item_id)
                .with_details(details),
        )
        .await;

    true
}

/// Remove a reaped run's live-state entry and release its pool claim, each
/// keyed by the reaped run rather than by slot. Reapers that own pane teardown
/// may already have done both operations, and their awaited release can have
/// handed the slot to a new run that has since registered live state. Both
/// halves are therefore no-ops unless the entry or claim still belongs to the
/// reaped run, so a replacement keeps its live state, driver evidence and claim.
pub(crate) async fn release_reaped_execution(
    live_states: &LiveWorkerStateRegistry,
    coordinator: &Arc<ExecutionCoordinator>,
    state: &LiveWorkerState,
) {
    live_states.release_slot_for_run(&state.run_id);
    if let Some(worker_id) = try_worker_id_for_slot(state.slot_id) {
        coordinator
            .release_pool_claim_if_execution(&worker_id, &state.run_id)
            .await;
    }
}

pub enum PidStatus {
    Alive,
    Dead,
    PermissionDenied,
    Unknown(std::io::Error),
}

/// Probe whether `pid` is alive via `kill(pid, 0)`:
/// - Returns `Alive` when the process exists and we can signal it.
/// - Returns `Dead` when `ESRCH` (no such process).
/// - Returns `PermissionDenied` when `EPERM` (process exists, not ours).
/// - Returns `Unknown` on any other error; caller skips conservatively.
pub fn probe_pid(pid: i32) -> PidStatus {
    // SAFETY: kill(pid, 0) sends no signal; it only checks whether
    // the process exists and we have permission to signal it. The
    // `pid` value comes from the OS-reported shell_pid at spawn time.
    let ret = unsafe { libc::kill(pid, 0) };
    if ret == 0 {
        return PidStatus::Alive;
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => PidStatus::Dead,
        Some(libc::EPERM) => PidStatus::PermissionDenied,
        _ => PidStatus::Unknown(err),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use boss_protocol::{WorkItemBinding, WorkerActivity};

    use super::*;
    use crate::dispatch_events::RecordingDispatchEventSink;
    use crate::live_worker_state::{LiveWorkerStateRegistry, iso8601_utc};
    use crate::test_support::*;
    use crate::work::{ExecutionStatus, WorkDb};

    /// Register a slot in the live-state registry with the given PID and
    /// an optional work-item binding. Activity is left as `Spawning`
    /// (non-terminal, so the sweep considers it).
    fn register_slot_with_binding(
        live_states: &LiveWorkerStateRegistry,
        slot_id: u8,
        execution_id: &str,
        shell_pid: i32,
        work_item_id: &str,
    ) {
        live_states.register_spawn(
            slot_id,
            execution_id,
            "claude-opus-4-7",
            shell_pid,
            Some(WorkItemBinding {
                work_item_id: work_item_id.to_owned(),
                work_item_name: "test chore".to_owned(),
                execution_id: execution_id.to_owned(),
            }),
        );
    }

    /// Returns a PID that is guaranteed to not exist. Spawns the trivially
    /// short-lived `true` command, waits for it to exit, and returns its
    /// released PID. There is a narrow race where the OS could recycle the
    /// PID between `wait()` and `kill(0)`, but in practice this does not
    /// occur in test environments.
    fn dead_pid() -> i32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        let _ = child.wait(); // blocks until the process exits
        pid
    }

    /// Drive a slot to `Working` with NO tool in flight (a balanced
    /// PreToolUse/PostToolUse pair). Stamps `last_event_at` to "now".
    fn drive_working_idle(live_states: &LiveWorkerStateRegistry, slot_id: u8) {
        use boss_protocol::WorkerEvent;
        live_states.apply_event(
            slot_id,
            &WorkerEvent::PreToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
            },
        );
        live_states.apply_event(
            slot_id,
            &WorkerEvent::PostToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
                tool_response: serde_json::json!({}),
            },
        );
    }

    /// Drive a slot to `Working` WITH a tool in flight (a PreToolUse with
    /// no balancing PostToolUse) — models a long foreground `bazel build`.
    /// Stamps `last_event_at` to "now".
    fn drive_tool_in_flight(live_states: &LiveWorkerStateRegistry, slot_id: u8) {
        use boss_protocol::WorkerEvent;
        live_states.apply_event(
            slot_id,
            &WorkerEvent::PreToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
            },
        );
    }

    /// Records every `force_release_lease` call; every other [`CubeClient`]
    /// method is unreachable from the reap.
    #[derive(Default)]
    struct RecordingCube {
        force_releases: std::sync::Mutex<Vec<String>>,
    }

    crate::stub_cube_client! { RecordingCube {
        async fn force_release_lease(&self, lease_id: &str, _: Option<&str>) -> anyhow::Result<()> {
            self.force_releases.lock().unwrap().push(lease_id.to_owned());
            Ok(())
        }
    } }

    /// The parsed `started_at` epoch for an execution (panics if unset).
    fn started_epoch_of(db: &WorkDb, execution_id: &str) -> i64 {
        db.get_execution(execution_id)
            .unwrap()
            .started_at
            .and_then(|s| s.parse::<i64>().ok())
            .expect("started_at set")
    }

    // ─── tests ───────────────────────────────────────────────────────────────

    /// A replacement admitted into the slot between the reaper's release and
    /// the shared cleanup keeps its live-state entry and its pool claim.
    #[tokio::test]
    async fn reaped_cleanup_leaves_a_replacement_run_in_the_same_slot() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
        let coordinator = Arc::new(crate::coordinator::ExecutionCoordinator::new(
            db,
            boss_execution_contracts::WorkerPool::new(1),
            Arc::new(NoopCube),
            Arc::new(NoopRunner),
        ));
        let live_states = LiveWorkerStateRegistry::new();
        register_slot_with_binding(&live_states, 1, "old-run", 1, "item-old");
        let reaped = live_states.snapshot().pop().unwrap();
        let worker = coordinator.worker_pool().claim_worker("old-run", None).await.unwrap();

        // The reaper's release already freed the slot and admitted a new run.
        live_states.release_slot_for_run("old-run");
        coordinator.release_worker_and_kick(&worker, "old-run", None).await;
        coordinator
            .worker_pool()
            .claim_worker("replacement", None)
            .await
            .unwrap();
        register_slot_with_binding(&live_states, 1, "replacement", 1, "item-new");

        coordinator.scheduling_active().store(true, Ordering::Release);
        coordinator.scheduling_pending().store(false, Ordering::Release);
        release_reaped_execution(&live_states, &coordinator, &reaped).await;

        assert_eq!(coordinator.claim_holder(&worker).await.as_deref(), Some("replacement"));
        assert!(live_states.snapshot().iter().any(|s| s.run_id == "replacement"));
        assert!(
            !coordinator.scheduling_pending().load(Ordering::Acquire),
            "a no-op ownership miss must not kick dispatch or rescan active work"
        );
    }

    /// A slot backed by the live test process PID is never reaped, even
    /// when the grace period has passed.
    #[tokio::test]
    async fn live_pid_is_not_reaped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(
            &live_states,
            1,
            &execution_id,
            std::process::id() as i32, // self is always alive
            &work_item_id,
        );

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(outcome.reaped, 0, "live PID must not be reaped");
        assert_eq!(outcome.alive_skipped, 1);
        assert!(sink.events().await.is_empty());

        let exec = db.get_execution(&execution_id).unwrap();
        assert_eq!(
            exec.status,
            ExecutionStatus::Ready,
            "execution must be untouched when PID alive"
        );
    }

    /// A slot with shell_pid == 0 (PID not yet reported by the app) is
    /// skipped — the pane may still be spinning up.
    #[tokio::test]
    async fn zero_pid_slot_is_skipped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(
            &live_states,
            1,
            &execution_id,
            0, // PID unknown
            &work_item_id,
        );

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(outcome.reaped, 0, "zero PID must be skipped");
        assert_eq!(outcome.unknown_pid_skipped, 1);
    }

    /// A slot with a very recent `started_at` is skipped by the grace
    /// guard even if the PID is dead — guards against racing a fresh
    /// dispatch whose worker process hasn't fully started yet.
    #[tokio::test]
    async fn recent_started_at_is_skipped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        // Stamp started_at = NOW so the grace guard fires.
        let execution_id = create_execution_started_now(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        // Use a definitely-dead PID; the grace guard should fire before
        // we even get to the kill(0) probe.
        let the_dead_pid = dead_pid();
        register_slot_with_binding(&live_states, 1, &execution_id, the_dead_pid, &work_item_id);

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(outcome.reaped, 0, "grace period must prevent reaping fresh executions");
        assert_eq!(outcome.grace_skipped, 1);
    }

    /// A slot with no `started_at` set (pane not yet exec'd) is skipped.
    #[tokio::test]
    async fn missing_started_at_is_skipped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        use boss_protocol::RequestExecutionInput;
        let execution = db
            .request_execution(
                RequestExecutionInput::builder()
                    .work_item_id(work_item_id.clone())
                    .build(),
            )
            .unwrap();
        // Do NOT force started_at — leave it NULL.

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution.id, dead_pid(), &work_item_id);

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution.id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(outcome.reaped, 0, "missing started_at must be treated as too fresh");
        assert_eq!(outcome.grace_skipped, 1);
    }

    /// A slot backed by a Terminated-activity live state is not touched
    /// by the sweep — the completion path handles those.
    #[tokio::test]
    async fn terminal_activity_is_skipped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        live_states.register_spawn(1, &execution_id, "claude-opus-4-7", std::process::id() as i32, None);
        // Advance to Terminated via a SessionEnd event.
        live_states.apply_event(
            1,
            &boss_protocol::WorkerEvent::SessionEnd {
                session_id: "test-session".to_owned(),
                reason: "end_turn".to_owned(),
            },
        );

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(
            outcome.reaped, 0,
            "Terminated activity must not be reaped by this sweep"
        );
    }

    /// The core invariant: a slot with a dead PID and an old enough
    /// execution has its execution marked `orphaned`, its pool slot
    /// released, and a `dead_pid_reconcile` dispatch event emitted.
    /// After the sweep, the orphan-active sweep can redispatch.
    #[tokio::test]
    async fn dead_pid_causes_orphan_and_slot_release() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let the_dead_pid = dead_pid();

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, the_dead_pid, &work_item_id);

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        // Verify the slot starts claimed.
        let claimed_before = coordinator.worker_pool().claimed_execution_ids().await;
        assert!(
            claimed_before.contains(&execution_id),
            "slot must be claimed before the sweep",
        );

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(outcome.reaped, 1, "dead-PID execution must be reaped");
        assert_eq!(outcome.alive_skipped, 0);

        // Execution must be terminal (`orphaned`) in the DB.
        let exec = db.get_execution(&execution_id).unwrap();
        assert_eq!(
            exec.status,
            ExecutionStatus::Orphaned,
            "execution must be marked orphaned after dead-PID reap",
        );

        // Pool slot must be free so the orphan sweep can redispatch.
        let claimed_after = coordinator.worker_pool().claimed_execution_ids().await;
        assert!(
            !claimed_after.contains(&execution_id),
            "pool slot must be released after dead-PID reap",
        );

        // A dead_pid_reconcile dispatch event must have been emitted.
        let events = sink.events().await;
        assert_eq!(events.len(), 1, "expected exactly one dispatch event");
        assert_eq!(events[0].stage, "dead_pid_reconcile");
        assert_eq!(events[0].outcome, "ok");
        assert_eq!(events[0].work_item_id.as_deref(), Some(work_item_id.as_str()),);

        // The ledger retains the reason while the description stays clean.
        let item = db.get_work_item(&work_item_id).unwrap();
        let desc = match &item {
            boss_protocol::WorkItem::Chore(t) | boss_protocol::WorkItem::Task(t) => t.description.clone(),
            _ => panic!("expected chore"),
        };
        assert!(
            !desc.contains("[engine-reconcile]"),
            "reconciliation must not enter the description; got: {desc:?}",
        );

        assert!(db.list_task_field_audit(&work_item_id).unwrap().iter().any(|row| {
            row.property == crate::work::RECONCILIATION_PROPERTY
                && row
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("detected via a PID probe"))
        }));

        // The periodic sweep must not file any attention item for a routine
        // crash reap — it is already surfaced via the dispatch event above.
        let attention_items = db.list_attention_items_for_work_item(&work_item_id).unwrap();
        assert!(
            attention_items.is_empty(),
            "periodic dead-pid sweep must not file an attention item; got: {attention_items:?}",
        );
    }

    // ─── reap_driver_exit_at_pane_input ───────────────────────────────────────────

    /// The shapes that outlived a run whose pane was found absent: jobs
    /// started with `nohup` and in a new session from a directory outside the
    /// workspace, re-parented once their shell exited. Nothing but the run
    /// identity they inherited ties them to the run, and the reap must stop
    /// them before it returns the lease, without touching a job that carries
    /// another run's identity or none.
    #[tokio::test]
    async fn observed_death_stops_nohup_and_new_session_jobs_outside_the_workspace() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "escaped jobs");
        let db = Arc::new(db);
        let workspace = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let execution_id = create_old_execution(&db, &work_item_id);
        db.start_execution_run(
            &execution_id,
            "worker-1",
            "repo-1",
            "lease-escaped",
            "ws-escaped",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();

        let nohup = spawn_escaped(Escape::Nohup, elsewhere.path(), Some(&execution_id));
        let new_session = spawn_escaped(Escape::Setsid, elsewhere.path(), Some(&execution_id));
        let other_run = spawn_escaped(Escape::Nohup, elsewhere.path(), Some("exec_another_run"));
        let no_identity = spawn_escaped(Escape::Setsid, elsewhere.path(), None);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;
        let sink = RecordingDispatchEventSink::new();
        let cube = RecordingCube::default();

        let reaped = reap_observed_worker_death(
            db.as_ref(),
            &live_states,
            coordinator,
            &sink,
            &cube,
            &execution_id,
            "pane-absent: tmux session gone and the recorded shell pid is dead",
        )
        .await;

        assert!(reaped);
        let grace = std::time::Duration::from_secs(5);
        assert!(nohup.exited_within(grace), "the nohup job outlived the reap");
        assert!(
            new_session.exited_within(grace),
            "the new-session job outlived the reap"
        );
        assert!(other_run.is_alive(), "another run's job must not be signalled");
        assert!(
            no_identity.is_alive(),
            "a job with no run identity must not be signalled"
        );
        assert_eq!(*cube.force_releases.lock().unwrap(), ["lease-escaped"]);
        let execution = db.get_execution(&execution_id).unwrap();
        assert_eq!(execution.status, ExecutionStatus::Orphaned);
        assert_eq!(
            execution.cube_lease_id, None,
            "the lease is returned once the jobs are gone"
        );
    }

    /// A run that holds no lease has no release gate to stop its jobs at; in
    /// `log-only` mode its escaped jobs are logged without being signalled, and
    /// under the default `enforce` mode the reap stops them itself.
    #[tokio::test]
    async fn observed_death_of_a_run_without_a_lease_logs_in_log_only_and_stops_escaped_jobs_by_default() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "leaseless escaped jobs");
        let db = Arc::new(db);
        let elsewhere = tempfile::tempdir().unwrap();
        let execution_id = create_old_execution(&db, &work_item_id);
        assert!(db.get_execution(&execution_id).unwrap().cube_lease_id.is_none());
        let job = spawn_escaped(Escape::Nohup, elsewhere.path(), Some(&execution_id));

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;
        let sink = RecordingDispatchEventSink::new();

        // Explicit `log-only` policy: reconciles the dead worker and logs the
        // escaped job without killing it.
        let reaped = crate::orphan_reaper::with_scoped_policy(
            crate::orphan_reaper::OrphanReaperPolicy::fixed(
                crate::config::ReaperMode::LogOnly,
                crate::config::ReaperMode::LogOnly,
            ),
            reap_observed_worker_death(
                db.as_ref(),
                &live_states,
                coordinator.clone(),
                &sink,
                &NoopCube,
                &execution_id,
                "pane-absent: tmux session gone and the recorded shell pid is dead",
            ),
        )
        .await;

        assert!(reaped);
        assert!(job.is_alive(), "log-only mode must not kill escaped job");

        // Default `enforce` policy stops the escaped job.
        crate::workspace_lease_release::reap_leaseless_run_processes(
            db.as_ref(),
            &db.get_execution(&execution_id).unwrap(),
        )
        .await;

        assert!(
            job.exited_within(std::time::Duration::from_secs(5)),
            "the job outlived the default enforced reap"
        );
        assert!(db.list_attention_items(&execution_id).unwrap().iter().all(
            |item| item.kind != boss_engine_storage_values::attention_kinds::RUN_PROCESSES_SURVIVED_ATTENTION_KIND
        ));
    }

    /// The core invariant: a driver exit observed at the pane-input boundary
    /// reaps the execution immediately, even though `started_at` is fresh
    /// (well within `DEAD_PID_GRACE_SECS`) and the "PID" is still alive —
    /// neither guard applies here because the observation is direct, not a
    /// speculative signal to protect against.
    #[tokio::test]
    async fn reap_driver_exit_at_pane_input_bypasses_grace_and_pid_checks() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        // Stamp started_at = NOW — within the grace window the periodic
        // sweep would respect, but reap_driver_exit_at_pane_input must not.
        let execution_id = create_execution_started_now(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        // Still-alive PID (self) — the periodic sweep would never reap this.
        register_slot_with_binding(&live_states, 1, &execution_id, std::process::id() as i32, &work_item_id);

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &NoopCube,
            &execution_id,
        )
        .await;

        assert!(reaped, "a driver exit at the pane-input boundary must reap immediately");

        let exec = db.get_execution(&execution_id).unwrap();
        assert_eq!(exec.status, ExecutionStatus::Orphaned);

        let claimed_after = coordinator.worker_pool().claimed_execution_ids().await;
        assert!(!claimed_after.contains(&execution_id), "pool slot must be released");

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "dead_pid_reconcile");
        assert_eq!(
            events[0].details["detection_source"],
            DeathEvidence::DriverExitAtPaneInput.as_str(),
        );
    }

    #[tokio::test]
    async fn reaping_progression_preserves_the_stuck_item_snapshot() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "stuck chore");
        let db = Arc::new(db);
        let execution_id = create_execution_started_now(&db, &work_item_id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET kind = 'progression' WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();
        let snapshot = || -> Vec<Option<String>> {
            db.connect()
                .unwrap()
                .query_row(
                    "SELECT status, CAST(autostart AS TEXT), dispatch_failed_reason, dispatch_failed_error,
                        dispatch_failed_at, updated_at, description FROM tasks WHERE id = ?1",
                    [&work_item_id],
                    |row| (0..7).map(|i| row.get(i)).collect(),
                )
                .unwrap()
        };
        let before = snapshot();
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, std::process::id() as i32, &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;
        let sink = RecordingDispatchEventSink::new();
        assert!(
            reap_driver_exit_at_pane_input(
                db.as_ref(),
                &live_states,
                coordinator.clone(),
                &sink,
                &NoopCube,
                &execution_id,
            )
            .await
        );
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
        assert_eq!(
            snapshot(),
            before,
            "progression cleanup must not rewrite the stuck item"
        );
        assert!(db.list_attention_items(&execution_id).unwrap().is_empty());
        assert!(
            !coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id)
        );
    }

    /// A foreground-driver mismatch is an authoritative delivery failure, not
    /// a best-effort observation. It must produce the same terminal recovery
    /// as any other pane death, and its reason must survive in the operator's
    /// dispatch-event record.
    #[tokio::test]
    async fn reap_driver_exit_at_pane_input_records_the_refusal_reason_and_releases_the_slot() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);
        let execution_id = create_execution_started_now(&db, &work_item_id);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, std::process::id() as i32, &work_item_id);

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &NoopCube,
            &execution_id,
        )
        .await;

        assert!(reaped, "a refused shell delivery must terminalize the execution");
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
        assert!(
            !coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id),
            "the refused delivery must not strand a worker-pool claim",
        );
        assert!(
            live_states.get(1).is_none(),
            "the dead run must not remain idle in the live registry"
        );

        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "dead_pid_reconcile");
        assert_eq!(
            events[0].details["detection_source"],
            DeathEvidence::DriverExitAtPaneInput.as_str(),
            "the dispatch log must identify the refused shell delivery",
        );
    }

    /// No live slot for the observed `run_id` (already released, or a normal
    /// completion raced the observation) is a no-op, not an error.
    #[tokio::test]
    async fn reap_driver_exit_at_pane_input_returns_false_for_unknown_run_id() {
        let (_dir, db) = open_db();
        let db = Arc::new(db);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());

        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator,
            sink.as_ref(),
            &NoopCube,
            "run-does-not-exist",
        )
        .await;

        assert!(!reaped);
        assert!(sink.events().await.is_empty());
    }

    /// A slot already `Terminated` was finalized via the normal
    /// completion path; the pane-input observation must not double-reap it.
    #[tokio::test]
    async fn reap_driver_exit_at_pane_input_skips_terminal_slot() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        live_states.register_spawn(1, &execution_id, "claude-opus-4-7", std::process::id() as i32, None);
        live_states.apply_event(
            1,
            &boss_protocol::WorkerEvent::SessionEnd {
                session_id: "test-session".to_owned(),
                reason: "end_turn".to_owned(),
            },
        );

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator,
            sink.as_ref(),
            &NoopCube,
            &execution_id,
        )
        .await;

        assert!(!reaped, "a Terminated slot must not be reaped again");
        assert!(sink.events().await.is_empty());
    }

    /// An execution already terminal in the DB (completion raced the
    /// observation) is left untouched.
    #[tokio::test]
    async fn reap_driver_exit_at_pane_input_skips_terminal_execution() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        db.mark_execution_orphaned(&execution_id, "already finalized").unwrap();

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, std::process::id() as i32, &work_item_id);

        let coordinator = make_coordinator(db.clone(), 1);
        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator,
            sink.as_ref(),
            &NoopCube,
            &execution_id,
        )
        .await;

        assert!(!reaped);
        assert!(sink.events().await.is_empty());
    }

    // ─── liveness corroboration (the shell-pid false-reap fix) ────────────────

    /// The shell-pid false-reap reproduction: the registered shell pid is
    /// *dead* (a wrapper/login shell that exited or exec'd), but the worker's
    /// real `claude` process is alive and actively emitting hook events. The
    /// periodic speculative sweep must NOT reap it — the recent
    /// in-execution activity corroborates that the worker lives despite the
    /// dead pid. This is exactly the run that kept producing transcript
    /// events for a full minute after the engine logged its pid "not found".
    #[tokio::test]
    async fn dead_pid_with_recent_event_is_not_reaped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        // Dead pid = the transient wrapper shell that exited.
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        // Recent hook events = the real worker process, alive and working.
        drive_working_idle(&live_states, 1);

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(
            outcome.reaped, 0,
            "a live worker with a dead tracked pid must NOT be reaped"
        );
        assert_eq!(outcome.live_corroborated_skipped, 1);

        // Execution untouched, slot still claimed, no reap event.
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Ready,
            "execution must be untouched when live-event activity contradicts the dead probe",
        );
        assert!(
            coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id),
            "the live worker's slot must remain claimed",
        );
        assert!(
            sink.events().await.is_empty(),
            "no reap event may be emitted for a live worker"
        );
    }

    /// A dead tracked pid with a *tool in flight* (a long foreground
    /// `bazel build` that emits no hook for minutes) is spared even when
    /// the last hook predates the short corroboration window — a recent
    /// enough tool in flight is itself proof the worker is busy. (A stuck
    /// tool older than the stale-worker ceiling ages out; see
    /// `corroboration_does_not_spare_stale_tool_in_flight`.)
    #[tokio::test]
    async fn dead_pid_with_tool_in_flight_is_not_reaped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let started = started_epoch_of(&db, &execution_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        drive_tool_in_flight(&live_states, 1);
        // Backdate the PreToolUse well past the corroboration window, but
        // still after this execution's start (so it is correctly
        // attributed). Only the in-flight tool spares it here.
        live_states.set_last_event_at_for_test(1, iso8601_utc(started + 10));

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(
            outcome.reaped, 0,
            "a tool in flight must never be reaped by the dead-pid sweep"
        );
        assert_eq!(outcome.live_corroborated_skipped, 1);
        assert_eq!(db.get_execution(&execution_id).unwrap().status, ExecutionStatus::Ready);
        assert!(sink.events().await.is_empty());
    }

    /// A genuinely dead worker — dead pid, an in-execution hook that has
    /// aged out of the corroboration window, and no tool in flight — is
    /// still reaped. Proves the corroboration guard narrows the reap to
    /// live workers rather than disabling it.
    #[tokio::test]
    async fn dead_pid_with_stale_event_and_no_tool_is_reaped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let started = started_epoch_of(&db, &execution_id);
        db.upsert_external_tracker_attention(
            &work_item_id,
            crate::stale_worker_sweep::STALE_WORKER_ATTENTION_KIND,
            "Worker appears stuck; inspection required",
            "prior body",
        )
        .unwrap();
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        drive_working_idle(&live_states, 1); // Working, no tool in flight
        // Last hook is attributed to this execution (after started) but far
        // older than DEAD_PID_CORROBORATION_SECS — no live corroboration.
        live_states.set_last_event_at_for_test(1, iso8601_utc(started + 5));

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(outcome.reaped, 1, "a genuinely quiet dead worker must still be reaped");
        assert_eq!(outcome.live_corroborated_skipped, 0);
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
        assert!(
            db.list_attention_items_for_work_item(&work_item_id)
                .unwrap()
                .into_iter()
                .all(|item| {
                    item.kind != crate::stale_worker_sweep::STALE_WORKER_ATTENTION_KIND || item.status != "open"
                }),
            "the periodic dead-pid reap must resolve stale-worker attention before dropping the slot",
        );

        // The reap event carries what the liveness probe observed (probe
        // type, result, and the live-state activity snapshot) so a future
        // death is explainable from the dispatch tail — a reaped run must
        // never "just stop" with no indication of why.
        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stage, "dead_pid_reconcile");
        let details = &events[0].details;
        assert_eq!(details.get("probe").and_then(|v| v.as_str()), Some("kill(pid,0)"));
        assert_eq!(details.get("probe_result").and_then(|v| v.as_str()), Some("ESRCH"));
        assert!(
            details.get("last_event_at").is_some(),
            "the probe observation's live-state snapshot must be recorded; got: {details}",
        );
    }

    /// A recycled slot carrying a *prior* run's last-event timestamp (an
    /// event predating this execution's `started_at`) must not corroborate
    /// liveness — the current worker is genuinely dead and must be reaped.
    /// Guards against the attribution artifact from [`crate::stale_worker_sweep`]
    /// leaking into the opposite (never-reap) failure here.
    #[tokio::test]
    async fn dead_pid_with_prestart_event_is_reaped() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let db = Arc::new(db);

        let execution_id = create_old_execution(&db, &work_item_id);
        let started = started_epoch_of(&db, &execution_id);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        // Tool "in flight" AND a recent-looking timestamp — but the
        // timestamp belongs to a PRIOR run (before this execution started),
        // so neither corroboration branch may fire.
        drive_tool_in_flight(&live_states, 1);
        live_states.set_last_event_at_for_test(1, iso8601_utc(started - 3_600));

        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(db.as_ref(), &live_states, coordinator.clone(), sink.as_ref(), &NoopCube).await;

        assert_eq!(
            outcome.reaped, 1,
            "a prior-run timestamp on a recycled slot must not spare a genuinely dead worker",
        );
        assert_eq!(outcome.live_corroborated_skipped, 0);
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
    }

    // ─── corroborating_liveness (pure decision) ────────────────────────────────
    //
    // These exercise the safety-critical spare/reap decision directly (via
    // `crate::durable_liveness::corroborating_liveness`, the single shared
    // implementation — see that module for the general-purpose coverage),
    // without driving a full sweep, so the assertions are on the observable
    // return value: `None` reaps, `Some(reason)` spares with `reason` naming
    // the contradicting signal. This is the false-reap regression guard — a
    // bug here reaps a live worker mid-task. Kept here (rather than solely
    // in `durable_liveness`) for the exact window-boundary cases, which are
    // this sweep's own regression history.
    use crate::durable_liveness::corroborating_liveness;

    /// A registry with one non-terminal slot for `run_id`, its
    /// `last_event_at` overridden to `event` and `current_tool` left as
    /// whatever driving it left behind — the two fields the decision reads.
    fn registry_with_event(run_id: &str, event: Option<String>, tool_in_flight: bool) -> LiveWorkerStateRegistry {
        let live_states = LiveWorkerStateRegistry::new();
        live_states.register_spawn(1, run_id, "claude-opus-4-7", 1234, None);
        if tool_in_flight {
            drive_tool_in_flight(&live_states, 1);
        }
        if let Some(event) = event {
            live_states.set_last_event_at_for_test(1, event);
        }
        live_states
    }

    /// An idle worker with no in-execution event and no tool in flight is
    /// not corroborated as alive — nothing contradicts the dead probe.
    #[test]
    fn corroboration_none_when_no_event_and_no_tool() {
        let started = 1_000_000;
        let now = started + 300;
        let live_states = LiveWorkerStateRegistry::new();
        live_states.register_spawn(1, "run", "claude-opus-4-7", 1234, None);
        assert_eq!(corroborating_liveness(&live_states, "run", started, now), None);
    }

    /// A tool in flight with an in-execution event spares the worker even
    /// when that event is older than the short corroboration window — models
    /// a long foreground `bazel build` that emits no hook for many minutes —
    /// as long as the hook is still within the stale-worker ceiling. The
    /// reason names the tool.
    #[test]
    fn corroboration_spares_busy_worker_with_tool_in_flight() {
        let started = 1_000_000;
        // Well past CORROBORATION_WINDOW_SECS, but inside the stale-worker
        // tool-in-flight ceiling: the worker is legitimately busy, not dead.
        let now = started + 600;
        let live_states = registry_with_event("run", Some(iso8601_utc(started + 5)), true);
        let reason = corroborating_liveness(&live_states, "run", started, now)
            .expect("busy worker with a tool in flight must be spared");
        assert!(
            reason.contains("Bash"),
            "reason should name the in-flight tool: {reason}"
        );
    }

    /// Past the stale-worker ceiling, an unbalanced PreToolUse must not
    /// corroborate forever — otherwise a mid-tool death the app never
    /// reported wedges every durable-pid consumer.
    #[test]
    fn corroboration_does_not_spare_stale_tool_in_flight() {
        let started = 1_000_000;
        let now = started + crate::stale_worker_sweep::DEFAULT_STALE_THRESHOLD_SECS + 600;
        let live_states = registry_with_event(
            "run",
            Some(iso8601_utc(
                now - crate::stale_worker_sweep::DEFAULT_STALE_THRESHOLD_SECS - 60,
            )),
            true,
        );
        assert_eq!(
            corroborating_liveness(&live_states, "run", started, now),
            None,
            "a stuck tool older than the stale-worker ceiling must age out",
        );
    }

    /// A `last_event_at` predating this execution's `started_at` belongs to a
    /// prior run on a recycled slot and must NOT count as liveness — even
    /// though the event is within the wall-clock corroboration window.
    #[test]
    fn corroboration_ignores_event_predating_execution_start() {
        let started = 1_000_000;
        let now = started + 5;
        // 10s before this execution began, but only 15s before `now`.
        let live_states = registry_with_event("run", Some(iso8601_utc(started - 10)), false);
        assert_eq!(corroborating_liveness(&live_states, "run", started, now), None);
    }

    /// A prior-run event cannot be rescued by a tool in flight either: the
    /// tool branch also requires the event to belong to this execution.
    #[test]
    fn corroboration_ignores_prior_run_event_even_with_tool() {
        let started = 1_000_000;
        let now = started + 30;
        let live_states = registry_with_event("run", Some(iso8601_utc(started - 1)), true);
        assert_eq!(corroborating_liveness(&live_states, "run", started, now), None);
    }

    /// An in-execution hook within `DEAD_PID_CORROBORATION_SECS` of now
    /// proves the process tree is alive whatever the pid probe says.
    #[test]
    fn corroboration_spares_worker_with_recent_in_execution_event() {
        let started = 1_000_000;
        let now = started + 300;
        let live_states = registry_with_event("run", Some(iso8601_utc(now - 30)), false); // 30s ago, well inside the window
        let reason = corroborating_liveness(&live_states, "run", started, now)
            .expect("a recent in-execution hook must spare the worker");
        assert!(
            reason.contains("hook event"),
            "reason should describe the hook event: {reason}"
        );
    }

    /// An in-execution event older than the corroboration window, with no
    /// tool in flight, does not spare the worker — it is reaped.
    #[test]
    fn corroboration_reaps_when_event_older_than_window_and_no_tool() {
        let started = 1_000_000;
        let now = started + 600;
        // After start, but 80s past the far edge of the window.
        let live_states = registry_with_event(
            "run",
            Some(iso8601_utc(now - (DEAD_PID_CORROBORATION_SECS + 80))),
            false,
        );
        assert_eq!(corroborating_liveness(&live_states, "run", started, now), None);
    }

    /// Boundary: an event exactly at the window edge (`now - CORROBORATION`)
    /// is still inside the window and spares the worker.
    #[test]
    fn corroboration_spares_event_exactly_at_window_edge() {
        let started = 1_000_000;
        let now = started + 500;
        let live_states = registry_with_event("run", Some(iso8601_utc(now - DEAD_PID_CORROBORATION_SECS)), false);
        assert!(
            corroborating_liveness(&live_states, "run", started, now).is_some(),
            "an event exactly at the window edge must spare the worker",
        );
    }

    /// Boundary: an event one second beyond the window edge is outside the
    /// window and, with no tool in flight, does not spare the worker.
    #[test]
    fn corroboration_reaps_event_one_second_past_window_edge() {
        let started = 1_000_000;
        let now = started + 500;
        let live_states = registry_with_event("run", Some(iso8601_utc(now - DEAD_PID_CORROBORATION_SECS - 1)), false);
        assert_eq!(corroborating_liveness(&live_states, "run", started, now), None);
    }

    // ─── one-turn-per-process worker exits ────────────────────────────────────

    /// Stand up a chore whose driver is `codex` with a live, started
    /// execution parked in `waiting_human` — the state a pane-hosted worker
    /// holds for its whole life. Returns `(work_item_id, execution_id)`.
    fn create_codex_run(db: &WorkDb) -> (String, String) {
        let product_id = create_product(db);
        let work_item_id = create_active_chore(db, &product_id, "codex chore");
        db.update_work_item(
            &work_item_id,
            crate::work::WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution_id = create_old_execution(db, &work_item_id);
        db.start_execution_run(&execution_id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        boss_work_db::test_support::force_execution_status_for_test(db, &work_item_id, ExecutionStatus::WaitingHuman)
            .unwrap();
        // `start_execution_run` re-stamps `started_at` to now; push it back
        // outside the grace window again.
        db.force_started_at_for_test(&execution_id, boss_engine_utils::epoch_time::now_epoch_secs() - 300)
            .unwrap();
        (work_item_id, execution_id)
    }

    /// **The regression this test used to pin, now inverted.** Codex is
    /// `Persistent` (the bare interactive TUI pivot — see
    /// `docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`), so a
    /// driver exit observed at the pane is no longer read as an expected one-shot exit
    /// even with a delivered turn boundary: the execution is orphaned and
    /// reaped exactly like Claude's pane death, via the same
    /// `dead_pid_reconcile` path.
    #[tokio::test]
    async fn codex_clean_exit_is_now_reaped_like_a_persistent_driver() {
        let (_dir, db) = open_db();
        let (work_item_id, execution_id) = create_codex_run(&db);
        db.record_run_turn_boundary_for_execution(&execution_id, "2026-07-28T00:16:58Z")
            .unwrap();
        let db = Arc::new(db);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        // This execution carries a recorded cube lease (`create_codex_run`
        // starts a run with lease id "lease"), so the reap's best-effort
        // force-release needs a cube double that actually succeeds rather
        // than `NoopCube` (which panics on any real call).
        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &AlwaysSucceedsCube,
            &execution_id,
        )
        .await;

        assert!(
            reaped,
            "a persistent-driver pane death is always a reap, boundary or not"
        );
        let exec = db.get_execution(&execution_id).unwrap();
        assert_eq!(exec.status, ExecutionStatus::Orphaned);

        let claimed = coordinator.worker_pool().claimed_execution_ids().await;
        assert!(!claimed.contains(&execution_id), "the dead pane's slot must be freed");
        assert!(live_states.get(1).is_none(), "live-state entry must be cleared");

        let events = sink.events().await;
        assert_eq!(events.len(), 1, "expected one dispatch event, got: {events:?}");
        assert_eq!(events[0].stage, Stage::DeadPidReconcile.as_str());
    }

    /// A dead pid is a dead pane regardless of driver. A Codex worker that
    /// died mid-turn delivered no boundary, so it is reaped exactly as any
    /// other dead worker — otherwise a genuinely crashed pane would hold
    /// its slot forever.
    #[tokio::test]
    async fn an_exit_without_a_turn_boundary_is_still_reaped() {
        let (_dir, db) = open_db();
        let (work_item_id, execution_id) = create_codex_run(&db);
        let db = Arc::new(db);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &AlwaysSucceedsCube,
            &execution_id,
        )
        .await;

        assert!(reaped, "a worker that never finished a turn is still a death");
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
        let events = sink.events().await;
        assert_eq!(events[0].stage, Stage::DeadPidReconcile.as_str());
    }

    /// The periodic sweep reads the same evidence as [`reap_driver_exit_at_pane_input`]:
    /// now that Codex is `Persistent`, a dead pid on a Codex run that
    /// delivered its turn boundary is a genuine orphan, not a finished
    /// one-shot worker.
    #[tokio::test]
    async fn periodic_sweep_now_reaps_a_finished_persistent_codex_worker() {
        let (_dir, db) = open_db();
        let (work_item_id, execution_id) = create_codex_run(&db);
        db.record_run_turn_boundary_for_execution(&execution_id, "2026-07-28T00:16:58Z")
            .unwrap();
        let db = Arc::new(db);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let outcome = run_one_pass(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &AlwaysSucceedsCube,
        )
        .await;

        assert_eq!(outcome.reaped, 1);
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned,
        );
    }

    /// [`reap_driver_exit_at_pane_input`] never files an attention item — a single
    /// observed driver exit is already surfaced via the dispatch event.
    #[tokio::test]
    async fn reap_driver_exit_at_pane_input_files_no_attention_item() {
        let (_dir, db) = open_db();
        let (work_item_id, execution_id) = create_codex_run(&db);
        db.record_run_turn_boundary_for_execution(&execution_id, "2026-07-28T00:16:58Z")
            .unwrap();
        let db = Arc::new(db);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            Arc::new(RecordingDispatchEventSink::new()).as_ref(),
            &AlwaysSucceedsCube,
            &execution_id,
        )
        .await;

        let items = db.list_attention_items_for_work_item(&work_item_id).unwrap();
        assert!(
            items.is_empty(),
            "reap_driver_exit_at_pane_input never files an attention item: {items:?}",
        );
    }

    /// Claude's process is contracted to outlive its turns, so a recorded turn
    /// boundary says nothing about whether it is alive. Its pane dying is still
    /// a reap — a dead durable pid is a dead pane and the turn-boundary record
    /// is not consulted.
    #[tokio::test]
    async fn a_persistent_driver_pane_death_is_still_reaped_after_a_turn_boundary() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "claude chore");
        let execution_id = create_old_execution(&db, &work_item_id);
        db.start_execution_run(&execution_id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.record_run_turn_boundary_for_execution(&execution_id, "2026-07-28T00:16:58Z")
            .unwrap();
        let db = Arc::new(db);

        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, dead_pid(), &work_item_id);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let reaped = reap_driver_exit_at_pane_input(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &AlwaysSucceedsCube,
            &execution_id,
        )
        .await;

        assert!(reaped, "a persistent driver's pane death is always a reap");
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
    }

    /// Refresh-guard PID death marks the slot Terminated without releasing
    /// it; the death sweep and pool-claim sweep must still clean up.
    #[tokio::test]
    async fn refresh_guard_pid_death_is_released_by_subsequent_sweeps() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "refresh-first");
        let pid = dead_pid();
        let execution_id = create_spawned_execution(&db, &work_item_id, i64::from(pid));
        let db = Arc::new(db);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, pid, &work_item_id);
        drive_working_idle(&live_states, 1);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        live_states.set_last_event_at_for_test(1, iso8601_utc(now - 200));
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;
        assert!(live_states.get(1).is_some());
        assert!(
            coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id)
        );

        let outcome = crate::worker_refresh_liveness::evaluate(&db, &live_states, None, &execution_id, now).await;
        assert_eq!(
            outcome.permit,
            crate::worker_refresh_liveness::WorkerRefreshPermit::Stop
        );
        assert_eq!(live_states.get(1).unwrap().activity, WorkerActivity::Terminated);
        assert!(live_states.is_observed_dead(&execution_id));
        assert!(
            coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id),
            "the refresh guard must not release the pool claim"
        );

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let death = run_one_pass(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &AlwaysSucceedsCube,
        )
        .await;
        assert_eq!(death.reaped, 1);

        struct AllowTeardown;
        #[async_trait::async_trait]
        impl crate::pool_claim_sweep::WorkerViewerDetach for AllowTeardown {
            async fn confirm_process_torn_down(&self, _: &str) -> Result<(), String> {
                Ok(())
            }
            async fn confirm_viewers_detached(&self, run_ids: &[String]) -> Vec<Result<(), String>> {
                run_ids.iter().map(|_| Ok(())).collect()
            }
        }
        let _pool = crate::pool_claim_sweep::run_one_pass(
            db.as_ref(),
            live_states.as_ref(),
            coordinator.clone(),
            sink.as_ref(),
            &AllowTeardown,
            &mut crate::pool_claim_sweep::TeardownRetries::default(),
        )
        .await;

        assert!(live_states.get(1).is_none(), "registry entry must be released");
        assert!(
            !coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id),
            "pool claim must be released"
        );
        assert_eq!(
            db.get_execution(&execution_id).unwrap().status,
            ExecutionStatus::Orphaned
        );
    }

    /// The durable reap can win the race: the execution row is already
    /// terminal while the fenced slot and pool claim are still held. The
    /// death sweep must still drop the retained entry so the pool-claim
    /// sweep can release the claim.
    #[tokio::test]
    async fn terminal_row_with_fenced_dead_pid_slot_is_released_by_subsequent_sweeps() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "terminal-row");
        let pid = dead_pid();
        let execution_id = create_spawned_execution(&db, &work_item_id, i64::from(pid));
        let db = Arc::new(db);
        let live_states = Arc::new(LiveWorkerStateRegistry::new());
        register_slot_with_binding(&live_states, 1, &execution_id, pid, &work_item_id);
        drive_working_idle(&live_states, 1);
        let coordinator = make_coordinator(db.clone(), 1);
        coordinator.worker_pool().claim_worker(&execution_id, None).await;
        assert!(live_states.mark_terminated(&execution_id));
        boss_work_db::test_support::force_execution_status_for_test(&db, &work_item_id, ExecutionStatus::Completed)
            .unwrap();

        let sink = Arc::new(RecordingDispatchEventSink::new());
        let death = run_one_pass(
            db.as_ref(),
            &live_states,
            coordinator.clone(),
            sink.as_ref(),
            &AlwaysSucceedsCube,
        )
        .await;
        assert_eq!(death.reaped, 1);

        struct AllowTeardown;
        #[async_trait::async_trait]
        impl crate::pool_claim_sweep::WorkerViewerDetach for AllowTeardown {
            async fn confirm_process_torn_down(&self, _: &str) -> Result<(), String> {
                Ok(())
            }
            async fn confirm_viewers_detached(&self, run_ids: &[String]) -> Vec<Result<(), String>> {
                run_ids.iter().map(|_| Ok(())).collect()
            }
        }
        let _pool = crate::pool_claim_sweep::run_one_pass(
            db.as_ref(),
            live_states.as_ref(),
            coordinator.clone(),
            sink.as_ref(),
            &AllowTeardown,
            &mut crate::pool_claim_sweep::TeardownRetries::default(),
        )
        .await;

        assert!(live_states.get(1).is_none(), "registry entry must be released");
        assert!(
            !coordinator
                .worker_pool()
                .claimed_execution_ids()
                .await
                .contains(&execution_id),
            "pool claim must be released"
        );
    }
}
