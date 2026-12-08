//! Restart-robust reconciler for executions whose worker pane died while no
//! engine was watching — the durable-state counterpart to the 2026-07-04
//! "live panes killed without a trace" wedge.
//!
//! ## Why this exists
//!
//! A worker's shell runs inside a tmux session, which survives an engine
//! restart on its own — but if the session (or the shell inside it) genuinely
//! dies while the engine is down, the engine's `work_executions` row survives
//! regardless, and a pane worker parks in `waiting_human` the instant it
//! spawns (the normal post-spawn state; the row only leaves it when the
//! worker's `Stop` hook fires). A worker killed mid-run never fires `Stop`,
//! so the row sits `waiting_human` forever. Every existing safety net is
//! blind to this exact shape:
//!
//! - Nothing tells the engine a pane died — there is no pane-died RPC.
//! - The cube lease stays green: the engine's own [`crate::cube_lease_heartbeat`]
//!   DB-fallback sweep renews the lease of every in-flight row, so the
//!   heartbeat-failure auto-reap (`cube_lease_auto_reap`) never fires for a
//!   dead-but-leased pane.
//! - The workspace directory survives, so [`crate::lost_workspace_sweep`]
//!   (which keys on the cwd being gone) never fires.
//! - [`crate::dead_pid_sweep`] *could* catch it — it probes the shell pid with
//!   `kill(pid, 0)` — but it is driven by the in-memory
//!   [`crate::live_worker_state::LiveWorkerStateRegistry`], which is EMPTY
//!   after an engine restart, so an engine restart wipes the only signal
//!   `dead_pid_sweep` has.
//! - The startup reconciler ([`crate::run_reconcile`]) only consults the cube
//!   lease, which is still green → verdict `Live` → never reconciled. This is
//!   why two clean engine restarts over the incident's zombies left them
//!   `waiting_human`.
//!
//! With the row stuck `waiting_human`, the redundant-spawn guard
//! (`schedule_execution`) refuses every subsequent spawn for that work item
//! with `redundant_spawn`, and the automation is permanently wedged.
//!
//! ## What it does
//!
//! It closes both sides of the gap by making pane liveness **durable and
//! restart-robust**.
//! The tmux spawn path in `spawn_flow.rs` obtains the real shell pid and
//! persists it to `work_runs.shell_pid` (see
//! [`crate::work::WorkDb::persist_tmux_identity_after_observation`]). This sweep reads
//! that DB pid — NOT the in-memory registry — and probes it with the same
//! `kill(pid, 0)` primitive [`crate::dead_pid_sweep`] uses.
//!
//! A non-terminal LOCAL execution whose durable shell pid reports `ESRCH`
//! ("no such process") is finalized through the proper terminal path
//! ([`crate::work::WorkDb::mark_execution_orphaned`], which stamps
//! `finished_at` and orphans its runs, deliberately **keeping** the cube
//! lease + workspace *columns* on the row for provenance). This sweep's
//! redispatch path creates a fresh execution that never reclaims that lease
//! in place, so a successful reconcile follows up with a best-effort
//! [`crate::workspace_lease_release::release_lease_after_inferred_death`] — gated on
//! the absence of a non-terminal live-registry entry, because this reconcile
//! is DB-only and does not tear the worker process down. Triage
//! automation-run bookkeeping is finalized the same way
//! `lost_workspace_sweep` does, and a `pane_death_reconcile` trace event is
//! emitted.
//!
//! The inverse contradiction is a terminal execution whose recent durable pid
//! is still alive. Terminalization has already removed that run from the live
//! registry, so this same durable scan hands it to
//! [`crate::worker_readoption::LiveWorkerConvergence`]. Inferred terminal state
//! is re-adopted while the work item is still active; deliberate terminal state,
//! superseded runs, and inferred runs whose work item has closed are fully
//! released through the canonical pane/process/pool/workspace teardown.
//!
//! The same [`reconcile_if_pane_dead`] routine is called inline by the
//! redundant-spawn guard so a dead-pane zombie never blocks a spawn even
//! between sweep passes.
//!
//! ## Safety — only ever acts on positive process evidence
//!
//! Every action requires a definitive probe result on a pid tmux actually
//! reported. It never acts on absence of information:
//!
//! - **Host safety**: [`crate::work::WorkDb::latest_local_shell_pid_for_execution`]
//!   returns a pid ONLY for a `host_id = 'local'` run — a local pid probe is
//!   meaningless for a remote worker, so remote runs surface no pid and are
//!   never touched here.
//! - **No pid → skip**: an execution whose pid was never reported (the tmux
//!   pane never attached, or a pre-fix spawn) yields `None` and is left alone.
//! - **Non-terminal rows require death**: only `Gone` (ESRCH) enters the orphan
//!   path; every ambiguous result is skipped.
//! - **Terminal rows require recent liveness**: only `Alive`, from a run inside
//!   the bounded pid-trust window, enters two-way convergence. The reap half
//!   repeats that bounded probe before signalling the process group.
//! - **Grace window** ([`PANE_DEATH_GRACE_SECS`]): an execution whose
//!   `started_at` is within the grace (or unset) is skipped, so a
//!   just-dispatched worker whose pid is still settling is never raced.
//!
//! ## Cadence
//!
//! Runs every 60 seconds and fires once immediately on boot (same pattern as
//! the other sweeps), so a pane that died while the engine was down is
//! reconciled — and its work resumed — within seconds of the next engine
//! start, without any hand-editing of the DB.

use std::sync::Arc;
use std::time::Duration;

use boss_protocol::WorkExecution;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::{DispatchEventSink, Stage};
use crate::durable_liveness::WorkerProcess;
use crate::work::WorkDb;
use crate::worker_readoption::LiveWorkerConvergence;
use boss_execution_contracts::{CubeClient, LiveWorkerLiveness};

/// Cadence for the periodic pass. Fires immediately on boot, then every
/// interval — fast enough that a pane killed mid-run is cleared and its work
/// resumed long before the next 15-minute automation fire.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

/// Grace period after `started_at` (epoch seconds) during which a dead pid is
/// left alone. Comfortably above tmux's shell-pid-report window so a worker
/// whose pid is merely still settling is never raced. Mirrors
/// [`crate::dead_pid_sweep::DEAD_PID_GRACE_SECS`]'s intent with extra headroom.
pub const PANE_DEATH_GRACE_SECS: i64 = 60;

/// Counts from one pass; logged at `info` when any reaping occurred.
#[derive(Debug, Default)]
pub struct PaneDeathSweepOutcome {
    pub reaped: usize,
    /// Terminal executions whose live durable process was handed to the
    /// two-way re-adopt/reap convergence policy.
    pub terminal_handoffs: usize,
}

impl crate::sweep_loop::SweepOutcome for PaneDeathSweepOutcome {
    fn has_activity(&self) -> bool {
        self.reaped > 0 || self.terminal_handoffs > 0
    }

    fn log(&self) {
        tracing::info!(
            reaped = self.reaped,
            terminal_handoffs = self.terminal_handoffs,
            "pane-death sweep: pass complete",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`, firing
/// immediately on spawn so pre-restart dead-pane zombies clear on boot.
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: Arc<dyn DispatchEventSink>,
    convergence: Arc<dyn LiveWorkerConvergence>,
    cube_client: Arc<dyn CubeClient>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        let coordinator = Arc::clone(&coordinator);
        let dispatch_events = Arc::clone(&dispatch_events);
        let convergence = Arc::clone(&convergence);
        let cube_client = Arc::clone(&cube_client);
        async move {
            run_one_pass(
                work_db.as_ref(),
                coordinator,
                dispatch_events.as_ref(),
                convergence.as_ref(),
                cube_client.as_ref(),
            )
            .await
        }
    })
}

/// Reconcile both durable contradictions: non-terminal executions whose pane
/// process is gone, and recent terminal executions whose process is alive.
pub async fn run_one_pass(
    work_db: &WorkDb,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    convergence: &dyn LiveWorkerConvergence,
    cube_client: &dyn CubeClient,
) -> PaneDeathSweepOutcome {
    let mut outcome = PaneDeathSweepOutcome::default();
    let now_epoch_secs = boss_engine_utils::epoch_time::now_epoch_secs();
    let live_states = coordinator.live_worker_states();

    // Interrupted teardown is durable and must be retried even without a pid
    // or a recent terminal row. The convergence owner serializes each retry.
    match work_db.worker_stops_to_retry() {
        Ok(ids) => {
            for id in ids {
                convergence.converge_live_worker(&id, "interrupted_worker_stop").await;
            }
        }
        Err(err) => tracing::warn!(?err, "pane-death sweep: could not load interrupted stops"),
    }

    let db = work_db.clone();
    let candidates = match crate::work::db_diagnostics::spawn_blocking(move || {
        db.list_non_terminal_executions_with_local_shell_pid()
    })
    .await
    .unwrap_or_else(|error| Err(error.into()))
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "pane-death sweep: failed to list candidate executions; skipping pass",
            );
            return outcome;
        }
    };

    for execution in candidates {
        if reconcile_if_pane_dead(
            work_db,
            dispatch_events,
            &execution,
            now_epoch_secs,
            live_states,
            Some(cube_client),
        )
        .await
        {
            outcome.reaped += 1;
        }
    }

    // A terminal row with a live process is the opposite contradiction: the
    // engine declared the run over, but the OS still sees its worker. Scan
    // durable state rather than the live registry (which terminalization
    // clears), and hand the fact to the existing two-way policy. A bounded
    // probe is mandatory because convergence may signal the recorded process
    // group; an old recycled pid is not evidence.
    let db = work_db.clone();
    let terminal_candidates =
        crate::work::db_diagnostics::spawn_blocking(move || gather_live_terminal_candidates(&db, now_epoch_secs))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(?error, "pane-death sweep: terminal gathering did not complete");
                Vec::new()
            });
    for (execution, process) in terminal_candidates {
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            execution_status = %execution.status,
            shell_pid = process.alive_pid(),
            "pane-death sweep: terminal execution still has a live worker; handing off to convergence",
        );
        convergence
            .converge_live_worker(&execution.id, "durable_state_scan")
            .await;
        outcome.terminal_handoffs += 1;
    }

    if outcome.reaped > 0 {
        // A cleared zombie unblocks the redundant-spawn guard for its work
        // item; kick the scheduler so the resume redispatch (which reclaims
        // the preserved workspace) happens immediately.
        coordinator.kick();
    }

    outcome
}

/// Collect recent terminal rows with live local processes on the blocking pool.
pub(crate) fn gather_live_terminal_candidates(
    work_db: &WorkDb,
    now_epoch_secs: i64,
) -> Vec<(crate::work::TerminalExecutionRef, WorkerProcess)> {
    let registry = work_db.metrics_registry();
    let timer = crate::sweep_metrics::DEAD_PANE_TERMINAL.begin();
    let rows = work_db
        .list_recent_terminal_execution_refs_with_local_shell_pid(
            crate::durable_liveness::REDISPATCH_PID_TRUST_SECS,
            now_epoch_secs,
        )
        .unwrap_or_else(|error| {
            tracing::warn!(?error, "pane-death sweep: could not list terminal candidates");
            Vec::new()
        });
    let count = rows.len();
    let candidates = rows
        .into_iter()
        .filter_map(|execution| {
            let process = crate::durable_liveness::probe_execution_worker_within(
                work_db,
                &execution.id,
                crate::durable_liveness::REDISPATCH_PID_TRUST_SECS,
                now_epoch_secs,
            );
            process.is_alive().then_some((execution, process))
        })
        .collect();
    timer.finish(registry, count);
    candidates
}

/// Durable, restart-robust evidence that a LOCAL execution's worker shell pid
/// is dead (`kill(pid, 0) == ESRCH`), gated by `is_live()` and the grace
/// window. Returns `Some(shell_pid)` only on positive evidence of death;
/// `None` on anything ambiguous (not live, still within the grace window, no
/// durable pid, or alive/EPERM/unexpected errno).
///
/// This is the **exclusive** implementation of the pid-death signal — see the
/// module doc on "exactly one reaper per death signal". [`reconcile_if_pane_dead`]
/// and `cube_lease_heartbeat::db_fallback_death_evidence` both call this
/// rather than re-probing, so a future change to the liveness rules (a wider
/// grace window, a new evidence source) lands here once instead of drifting
/// across call sites.
pub(crate) async fn shell_pid_death_evidence(
    work_db: &WorkDb,
    execution: &WorkExecution,
    now_epoch_secs: i64,
    live_states: Option<&dyn LiveWorkerLiveness>,
) -> Option<i64> {
    // Only reconcile states where the design expects a LIVE pane to still be
    // holding the workspace: `running` (a pr_review reviewer pane) and
    // `waiting_human` (the post-spawn park state) — exactly `is_live()`. A
    // dead pid in any OTHER non-terminal state is EXPECTED, not a zombie: a
    // `waiting_review`/`waiting_merge` execution's worker has already finished
    // its job, created its PR, and exited, so its shell pid is dead by design.
    // Reaping those would falsely orphan work that is correctly parked awaiting
    // a human. (Terminal states are covered by `is_live()` being false too.)
    if !execution.status.is_live() {
        return None;
    }

    // Grace guard: skip executions dispatched too recently (or with no
    // `started_at`) so a worker whose pid is still settling is never raced.
    let started_epoch = execution.started_epoch();
    let started_epoch = match started_epoch {
        Some(t) if now_epoch_secs - t >= PANE_DEATH_GRACE_SECS => t,
        _ => return None,
    };

    // The durable, restart-robust liveness signal: the shell pid tmux
    // reported, persisted to `work_runs.shell_pid`, probed through the shared
    // primitive so this sweep and the re-dispatch/re-adoption paths cannot
    // drift apart on what "the worker's process is gone" means.
    //
    // The lookup behind it is ALSO the host-safety gate — it returns a pid only
    // for a `host_id = 'local'` run, so a remote worker (whose pid lives on
    // another machine, where a local `kill(pid, 0)` is meaningless) surfaces
    // `Unknown` and is never touched here.
    //
    // Only `Gone` (ESRCH) is positive evidence of death, and even that is not
    // conclusive: the recorded pid may name a wrapper shell that exited or
    // exec'd while its descendant worker kept running, so a `Gone` verdict is
    // corroborated against recent in-execution activity below before it is
    // trusted. `Alive`, alive-but-not-ours (EPERM, folded into `Alive`), and
    // `Unknown` — remote, never reported, a pre-fix spawn, an unexpected
    // errno, or a failed read — all leave the execution alone. The unbounded
    // probe is still the right *read* here (this path's verb is "reconcile a
    // row", not "signal a process", and its failure direction is to decline);
    // corroboration is what stops a false `Gone` from becoming a false reap.
    let db = work_db.clone();
    let execution_id = execution.id.clone();
    let process = crate::work::db_diagnostics::spawn_blocking(move || {
        crate::durable_liveness::probe_execution_worker(&db, &execution_id)
    })
    .await
    .ok()?;

    // Corroborate a `Gone` verdict against the (in-memory) live-worker
    // registry before trusting it. Unlike `dead_pid_sweep`, this probe reads
    // `work_runs.shell_pid` — a *different*, restart-robust identity from the
    // registry's tracked pty foreground pid — but it is the same class of
    // fragile signal: a wrapper shell that exited/exec'd, or a reused pid,
    // makes `ESRCH` NOT proof the worker is dead. This is the root cause of
    // the "live workers false-reaped as orphaned" incident: this probe had no
    // corroboration at all, so it terminalized a demonstrably-live worker
    // 45ms after `dead_pid_sweep`'s corroborated probe on the very same
    // execution correctly declined to. `live_states` is `None` only when no
    // registry was wired up (a test, or a call site with no live-state
    // access); in that case the sweep falls back to trusting the bare probe,
    // exactly its pre-fix behavior.
    let process = match live_states {
        Some(live) => {
            let (process, reason) = crate::durable_liveness::corroborate_against_live_registry(
                process,
                live,
                &execution.id,
                started_epoch,
                now_epoch_secs,
            );
            if let Some(reason) = reason {
                tracing::warn!(
                    execution_id = %execution.id,
                    corroborating_activity = %reason,
                    "pane-death reconcile: durable shell pid probed dead but worker is demonstrably \
                     alive for this execution; the tracked pid was a transient/reused identity — \
                     NOT reaping (live-event false-reap guard)",
                );
            }
            process
        }
        None => process,
    };

    let shell_pid = match process {
        WorkerProcess::Gone { shell_pid } => i64::from(shell_pid),
        _ => return None,
    };

    Some(shell_pid)
}

/// Finalize `execution` iff it is a non-terminal LOCAL execution whose durable
/// worker shell pid is provably dead (`kill(pid, 0) == ESRCH`). Returns `true`
/// when the row was (or already had been) reconciled to a terminal status;
/// `false` when it is NOT a dead-pane zombie and callers should keep treating
/// it as live.
///
/// `now_epoch_secs` is threaded in so the grace check uses a single clock read
/// per pass (and so tests can pin it). The row update itself is DB-only (no
/// signal, no pane teardown) so it can run both from the periodic
/// [`run_one_pass`] and inline from the coordinator's redundant-spawn guard.
/// When `cube_client` is provided, a successful reconcile best-effort
/// force-releases the cube lease — gated on the absence of a non-terminal
/// live-registry entry, because this path never tears the worker down and a
/// residual false reap must not hand a still-writing workspace back to the
/// pool.
pub async fn reconcile_if_pane_dead(
    work_db: &WorkDb,
    dispatch_events: &dyn DispatchEventSink,
    execution: &WorkExecution,
    now_epoch_secs: i64,
    live_states: Option<&dyn LiveWorkerLiveness>,
    cube_client: Option<&dyn CubeClient>,
) -> bool {
    let Some(shell_pid) = shell_pid_death_evidence(work_db, execution, now_epoch_secs, live_states).await else {
        return false;
    };

    let prior_status = execution.status.as_str();

    // State only what was observed. This previously asserted "pane died with
    // its host app", which is a hardcoded causal claim this code never
    // verifies — it does not check whether the app is running. When five live
    // workers were killed by `husk_pane_sweep` while the app stayed up
    // throughout, this line appeared in the record for each of them and
    // pointed diagnosis squarely at an app crash that never happened. The pid
    // being gone is the observation; why it is gone is not known here.
    let reason = format!(
        "pane-death reconcile: worker shell pid {shell_pid} no longer exists (kill(0)=ESRCH); \
         cause not determined by this probe — the process may have exited on its own, or been \
         killed by another engine path such as a husk-pane retirement (prior status `{prior_status}`)"
    );

    // Funnel the orphan → triage-bookkeeping → dispatch-event flow through the
    // shared reconciler finalize so it lives in one place (see
    // `execution_liveness::finalize_gone_execution`). `mark_execution_orphaned`
    // keeps the lease + workspace columns on the row for provenance; this
    // sweep's redispatch path creates a fresh execution that never reclaims
    // that lease in place, so the force-release below (when a cube client is
    // wired) is what returns the workspace to the pool.
    let reconciled = crate::execution_liveness::finalize_gone_execution(
        work_db,
        dispatch_events,
        execution,
        &reason,
        &format!("its worker shell pid {shell_pid} was gone"),
        Stage::PaneDeathReconcile,
        serde_json::json!({
            "reason": "shell_pid_dead",
            "prior_status": prior_status,
            "shell_pid": shell_pid,
            "kind": execution.kind.as_str(),
        }),
    )
    .await;

    if reconciled {
        tracing::warn!(
            execution_id = %execution.id,
            work_item_id = %execution.work_item_id,
            prior_status,
            shell_pid,
            "pane-death reconcile: finalized execution whose worker pane is gone",
        );

        // The roster name is released under the same gate as the cube lease
        // below: a worker the live registry still tracks may be alive, and
        // freeing its name would let a second worker take it. Otherwise the
        // run died with no registry entry to release through (typically while
        // the engine was down), so this is the only place the lease is freed.
        if !live_states.is_some_and(|live| live.is_run_live(&execution.id))
            && let Err(err) = work_db.release_persona(&execution.id)
        {
            tracing::warn!(execution_id = %execution.id, ?err, "pane-death reconcile: persona release failed");
        }

        // DB-only reconcile: no signal, no pane teardown. A residual false
        // reap can leave a still-running worker writing into the workspace,
        // so only force-release when the live registry does not still track
        // this execution as non-terminal. Prefer a durable lease leak over
        // handing a live checkout to the next lease / fresh orphan redispatch.
        if let Some(cube) = cube_client
            && let Some(lease_id) = execution.cube_lease_id.as_deref()
        {
            let registry_still_live = live_states.is_some_and(|live| live.is_run_live(&execution.id));
            if registry_still_live {
                tracing::warn!(
                    execution_id = %execution.id,
                    lease_id,
                    "pane-death reconcile: skipping lease force-release because the live registry \
                     still tracks this execution — worker may still be writing the workspace",
                );
            } else {
                crate::workspace_lease_release::release_lease_after_inferred_death(
                    work_db,
                    execution,
                    crate::workspace_lease_release::PaneStatus::Gone,
                    None,
                    Some(cube),
                    cube.force_release_lease(lease_id, Some("pane-death reconcile: worker pane gone")),
                )
                .await;
            }
        } else if cube_client.is_some()
            && execution.cube_lease_id.is_none()
            && !live_states.is_some_and(|live| live.is_run_live(&execution.id))
        {
            // No lease means no release gate to stop the run's detached
            // processes at; run the gated leaseless reaper here only when a
            // real host reconciler (`cube_client.is_some()`) is driving, not
            // from the DB-only inline redundant-spawn guard.
            crate::workspace_lease_release::reap_leaseless_run_processes_with_mode(
                work_db,
                execution,
                live_states,
                crate::orphan_reaper::active_policy().process_mode(),
            )
            .await;
        }
    }

    reconciled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch_events::NoopDispatchEventSink;
    use crate::live_worker_state::LiveWorkerStateRegistry;
    use crate::test_support::*;
    use crate::work::{AutomationFireRecord, WorkDb};
    use boss_protocol::{
        AUTOMATION_OUTCOME_FAILED_GAVE_UP, AUTOMATION_OUTCOME_FAILED_WILL_RETRY, AUTOMATION_OUTCOME_PRODUCED_TASK,
        ExecutionStatus, FinishExecutionRunInput,
    };

    /// Test-local alias for the shared epoch helper the production code uses.
    fn now_epoch_secs() -> i64 {
        boss_engine_utils::epoch_time::now_epoch_secs()
    }

    fn create_automation(db: &WorkDb, product_id: &str) -> String {
        seed_daily_automation(db, product_id).id
    }

    /// A PID guaranteed not to exist: spawn `true`, wait for it to exit, reuse
    /// its released pid. (Same trick the dead-PID sweep tests use.)
    fn dead_pid() -> i32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        let _ = child.wait();
        pid
    }

    /// Create a triage execution, start its run on `host` (stamping `host_id` +
    /// `workspace_path`), record `shell_pid` on the run, then park it in
    /// `waiting_human` — reproducing a triage worker whose pane later dies.
    /// `started_at` is forced far enough in the past to clear the grace guard.
    fn parked_triage_execution(
        db: &WorkDb,
        automation_id: &str,
        workspace_path: &str,
        host: &str,
        shell_pid: Option<i32>,
    ) -> WorkExecution {
        let exec = db
            .create_automation_triage_execution(automation_id, "https://github.com/test/repo")
            .unwrap();
        let (_exec, run) = db
            .start_execution_run_on_host(
                &exec.id,
                "auto-worker-1",
                "repo-1",
                "lease-1",
                "mono-agent-028",
                workspace_path,
                host,
            )
            .unwrap();
        if let Some(pid) = shell_pid {
            db.set_run_shell_pid_for_execution(&exec.id, pid as i64).unwrap();
        }
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&exec.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        // Force started_at well before the grace window so the sweep considers it.
        let old = now_epoch_secs() - PANE_DEATH_GRACE_SECS - 300;
        db.force_started_at_for_test(&exec.id, old).unwrap();
        db.get_execution(&exec.id).unwrap()
    }

    fn seed_dispatch_run(db: &WorkDb, automation_id: &str, triage_execution_id: &str, scheduled_for: i64) {
        db.record_automation_run_and_advance(
            AutomationFireRecord::builder()
                .automation_id(automation_id.to_owned())
                .scheduled_for(scheduled_for)
                .started_at(scheduled_for)
                .outcome(AUTOMATION_OUTCOME_FAILED_WILL_RETRY)
                .detail("dispatched; awaiting triage worker decision (Stop not yet received)")
                .triage_execution_id(triage_execution_id.to_owned())
                .build(),
        )
        .unwrap();
    }

    /// The core invariant: a `waiting_human` execution whose durable shell pid
    /// is dead is reconciled to `orphaned` and its triage bookkeeping finalized.
    #[tokio::test]
    async fn reconciles_waiting_human_zombie_whose_pane_pid_is_dead() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-a", "local", Some(dead_pid()));
        seed_dispatch_run(&db, &automation, &exec.id, 1_700_000_000);
        assert_eq!(exec.status, ExecutionStatus::WaitingHuman);

        let sink = NoopDispatchEventSink;
        let reconciled = reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await;
        assert!(
            reconciled,
            "a waiting_human zombie with a dead pane pid must be reconciled"
        );

        let after = db.get_execution(&exec.id).unwrap();
        assert_eq!(after.status, ExecutionStatus::Orphaned);
        assert!(after.finished_at.is_some(), "reconciled execution must be finalized");

        // The false "dispatched; awaiting …" detail is overwritten with the truth.
        let runs = db.list_automation_runs(&automation).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].outcome, AUTOMATION_OUTCOME_FAILED_GAVE_UP);
        assert!(
            !runs[0]
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("awaiting triage worker decision"),
            "the pessimistic placeholder must be replaced, got {:?}",
            runs[0].detail
        );
    }

    /// A worker whose pane died while the engine was down has no live
    /// registry entry to release its roster name through; the reconcile must
    /// free it or the name leaks across every later restart.
    #[tokio::test]
    async fn reconciled_dead_pane_releases_its_persona_lease() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-p", "local", Some(dead_pid()));
        seed_dispatch_run(&db, &automation, &exec.id, 1_700_000_000);
        db.lease_persona_for_execution(&exec.id).unwrap();
        let held = |db: &WorkDb| -> bool {
            db.connect()
                .unwrap()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM work_runs WHERE execution_id = ?1 AND persona_lease_active = 1)",
                    [&exec.id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(held(&db));

        let sink = NoopDispatchEventSink;
        assert!(reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await);
        assert!(!held(&db), "the reconciled run's persona lease must be released");
    }

    /// The persona release shares the cube lease's gate: a run the live
    /// registry still tracks as non-terminal may be alive, and freeing its
    /// roster name would let a second worker take it.
    #[tokio::test]
    async fn reconciled_pane_still_tracked_live_keeps_its_persona_lease() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-tracked", "local", Some(dead_pid()));
        seed_dispatch_run(&db, &automation, &exec.id, 1_700_000_000);
        db.lease_persona_for_execution(&exec.id).unwrap();
        let live_states = LiveWorkerStateRegistry::new();
        live_states.register_spawn(1, &exec.id, "claude-opus-4-7", 424242, None);

        let sink = NoopDispatchEventSink;
        assert!(
            reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), Some(&live_states), None).await,
            "precondition: the dead pid with no corroborating activity is reconciled",
        );
        let held: bool = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM work_runs WHERE execution_id = ?1 AND persona_lease_active = 1)",
                [&exec.id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(held, "a registry-tracked run must keep its persona lease");
    }

    /// The double-finalize bug this closes: a triage execution whose Stop
    /// hook already finalized it (via `complete_pane_parked_execution`, the
    /// production finalizer's completion write) must be `completed` —
    /// terminal — and therefore invisible to this sweep, even though its
    /// durable shell pid is (by then, entirely expectedly) dead. Before the
    /// fix, the finalizer's loop over `active_run_ids_for_execution` found no
    /// still-open run (`PaneSpawnRunner` already closed the only run row at
    /// spawn-confirm time), so it silently left the row `waiting_human`
    /// forever — and this sweep would "reconcile" it a second time, stamping
    /// a misleading pane-died detail over the true finalize outcome.
    #[tokio::test]
    async fn finalized_triage_execution_is_invisible_to_the_sweep() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-finalized", "local", Some(dead_pid()));
        seed_dispatch_run(&db, &automation, &exec.id, 1_700_000_000);
        assert_eq!(exec.status, ExecutionStatus::WaitingHuman);

        // Simulate the Stop-driven finalizer's completion write — exactly
        // what `finalize_automation_triage` does today via
        // `complete_pane_parked_execution`.
        let completed = db
            .complete_pane_parked_execution(&exec.id, "completed", Some("automation triage: produced_task"))
            .unwrap();
        assert!(completed.is_some(), "a live execution must be completed");
        let after_finalize = db.get_execution(&exec.id).unwrap();
        assert_eq!(after_finalize.status, ExecutionStatus::Completed);
        assert!(after_finalize.finished_at.is_some());

        // The pane-death sweep must now be a no-op: `is_live()` gates the
        // already-terminal row out before the (still-dead) shell pid is even
        // probed, so the misleading pane-died reconcile never fires.
        let sink = NoopDispatchEventSink;
        let reconciled = reconcile_if_pane_dead(&db, &sink, &after_finalize, now_epoch_secs(), None, None).await;
        assert!(
            !reconciled,
            "a finalized triage execution must be invisible to the pane-death sweep"
        );
        let final_state = db.get_execution(&exec.id).unwrap();
        assert_eq!(
            final_state.status,
            ExecutionStatus::Completed,
            "the sweep must not re-finalize (and overwrite) an already-completed execution"
        );
    }

    /// The lease and workspace columns are preserved (NOT cleared) so the
    /// resume redispatch can reclaim the interrupted work in place.
    #[tokio::test]
    async fn preserves_lease_and_workspace_for_resume() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-b", "local", Some(dead_pid()));

        let sink = NoopDispatchEventSink;
        assert!(reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await);

        let after = db.get_execution(&exec.id).unwrap();
        assert_eq!(
            after.cube_lease_id.as_deref(),
            Some("lease-1"),
            "mark_execution_orphaned keeps lease columns on the row for provenance \
             (force-release is a separate cube-side call when a client is wired)"
        );
        assert_eq!(after.workspace_path.as_deref(), Some("/tmp/ws-b"));
    }

    /// A triage that created a task before its pane died is recorded as
    /// `produced_task` with the task linked — not silently dropped.
    #[tokio::test]
    async fn records_produced_task_when_triage_made_a_task_before_dying() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-c", "local", Some(dead_pid()));
        seed_dispatch_run(&db, &automation, &exec.id, 1_700_000_000);

        let task_id = create_test_chore_manual(&db, product.as_str(), "produced by triage").id;
        db.stamp_task_source_automation_for_test(&task_id, &automation, "todo")
            .unwrap();

        let sink = NoopDispatchEventSink;
        assert!(reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await);

        let runs = db.list_automation_runs(&automation).unwrap();
        assert_eq!(runs[0].outcome, AUTOMATION_OUTCOME_PRODUCED_TASK);
        assert_eq!(runs[0].produced_task_id.as_deref(), Some(task_id.as_str()));
    }

    /// A live pid (this test process) is never reaped.
    #[tokio::test]
    async fn leaves_execution_whose_pane_pid_is_alive() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-d", "local", Some(std::process::id() as i32));

        let sink = NoopDispatchEventSink;
        assert!(
            !reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "an execution whose pane pid is alive must NOT be reconciled"
        );
        assert_eq!(
            db.get_execution(&exec.id).unwrap().status,
            ExecutionStatus::WaitingHuman
        );
    }

    /// No durable pid recorded (never reported / pre-fix spawn) → conservative
    /// skip; we never reap on absence of a pid.
    #[tokio::test]
    async fn leaves_execution_with_no_recorded_pid() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-e", "local", None);

        let sink = NoopDispatchEventSink;
        assert!(
            !reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "an execution with no recorded shell pid must NOT be reaped"
        );
        assert_eq!(
            db.get_execution(&exec.id).unwrap().status,
            ExecutionStatus::WaitingHuman
        );
    }

    /// A remote worker is never reaped by the local pid probe: the pid lookup
    /// filters `host_id = 'local'`, so a remote run surfaces no pid.
    #[tokio::test]
    async fn never_reaps_remote_execution() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        // Even with a dead-looking pid stored, the remote host must shield it.
        let exec = parked_triage_execution(&db, &automation, "/remote/ws", "remote-1", Some(dead_pid()));

        let sink = NoopDispatchEventSink;
        assert!(
            !reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "a remote worker must never be reaped by a local pid probe"
        );
        assert_eq!(
            db.get_execution(&exec.id).unwrap().status,
            ExecutionStatus::WaitingHuman
        );
    }

    /// A freshly-dispatched execution (started within the grace window) is
    /// skipped even if its recorded pid is dead — guards against racing a
    /// worker whose pid is still settling.
    #[tokio::test]
    async fn recent_started_at_is_skipped() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-f", "local", Some(dead_pid()));
        // Move started_at to now so the grace guard fires.
        db.force_started_at_for_test(&exec.id, now_epoch_secs()).unwrap();
        let exec = db.get_execution(&exec.id).unwrap();

        let sink = NoopDispatchEventSink;
        assert!(
            !reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "an execution within the grace window must not be reaped"
        );
    }

    /// A non-live parked state (`waiting_review`) whose worker has exited
    /// normally (dead pid by design) must NOT be reaped — only `running` /
    /// `waiting_human` (where a live pane is expected) are candidates.
    #[tokio::test]
    async fn non_live_status_with_dead_pid_is_skipped() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = db
            .create_automation_triage_execution(&automation, "https://github.com/test/repo")
            .unwrap();
        let (_e, run) = db
            .start_execution_run_on_host(
                &exec.id,
                "auto-worker-1",
                "repo-1",
                "lease-1",
                "mono-agent-028",
                "/tmp/ws-h",
                "local",
            )
            .unwrap();
        db.set_run_shell_pid_for_execution(&exec.id, dead_pid() as i64).unwrap();
        // Park in waiting_review — the worker finished and exited by design.
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&exec.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingReview)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        db.force_started_at_for_test(&exec.id, now_epoch_secs() - PANE_DEATH_GRACE_SECS - 300)
            .unwrap();
        let exec = db.get_execution(&exec.id).unwrap();
        assert_eq!(exec.status, ExecutionStatus::WaitingReview);

        let sink = NoopDispatchEventSink;
        assert!(
            !reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "a waiting_review execution (worker exited by design) must not be reaped"
        );
        assert_eq!(
            db.get_execution(&exec.id).unwrap().status,
            ExecutionStatus::WaitingReview
        );
    }

    /// A terminal execution is a no-op.
    #[tokio::test]
    async fn terminal_execution_is_skipped() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-g", "local", Some(dead_pid()));
        db.mark_execution_orphaned(&exec.id, "pre-terminal").unwrap();
        let exec = db.get_execution(&exec.id).unwrap();

        let sink = NoopDispatchEventSink;
        assert!(!reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await);
    }

    /// Create a `waiting_human` chore execution on the `codex` driver whose
    /// durable shell pid is dead.
    fn parked_codex_execution(db: &WorkDb, boundary: Option<&str>) -> WorkExecution {
        let product = create_product(db);
        let work_item_id = create_active_chore(db, &product, "codex chore");
        db.update_work_item(
            &work_item_id,
            crate::work::WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution_id = create_old_execution(db, &work_item_id);
        let (_exec, run) = db
            .start_execution_run(&execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-codex")
            .unwrap();
        db.set_run_shell_pid_for_execution(&execution_id, dead_pid() as i64)
            .unwrap();
        if let Some(at) = boundary {
            db.record_run_turn_boundary_for_execution(&execution_id, at).unwrap();
        }
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution_id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::WaitingHuman)
                .run_status("completed")
                .build(),
        )
        .unwrap();
        db.force_started_at_for_test(&execution_id, now_epoch_secs() - PANE_DEATH_GRACE_SECS - 300)
            .unwrap();
        db.get_execution(&execution_id).unwrap()
    }

    /// Codex is now `Persistent` (the bare interactive TUI pivot — see
    /// `docs/investigations/codex-tui-pivot-pricing-2026-07-30.md`), so a
    /// dead durable pid on a `waiting_human` Codex row is a genuine dead
    /// pane, delivered turn boundary or not: a dead durable pid is a dead
    /// pane, the turn-boundary record is not consulted, and reconciliation
    /// runs exactly as it already did for Claude.
    #[tokio::test]
    async fn a_finished_persistent_codex_worker_is_still_reconciled_as_a_dead_pane() {
        let (_d, db) = open_db();
        let exec = parked_codex_execution(&db, Some("2026-07-28T00:16:58Z"));

        let sink = NoopDispatchEventSink;
        assert!(
            reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "a persistent-driver worker's dead pid is a genuine dead pane, boundary or not",
        );
        assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Orphaned);
    }

    /// No delivered turn boundary is also still reconciled — unchanged by
    /// the `Persistent` flip, since this path never consulted the
    /// turn-boundary record in the first place.
    #[tokio::test]
    async fn a_worker_whose_run_delivered_no_turn_boundary_is_still_reconciled() {
        let (_d, db) = open_db();
        let exec = parked_codex_execution(&db, None);

        let sink = NoopDispatchEventSink;
        assert!(
            reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "a worker with no delivered turn boundary is a genuine dead pane",
        );
        assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Orphaned);
    }

    // ─── corroboration (the "live workers false-reaped" incident) ─────────────
    //
    // Before this fix `reconcile_if_pane_dead` had NO corroboration at all —
    // unlike `dead_pid_sweep`, which already checked recent hook activity
    // before trusting a `Dead` verdict. That asymmetry is exactly the
    // incident: two sweeps consumed the same underlying "the tracked pid is
    // gone" signal 45ms apart in one tick, `dead_pid_sweep`'s corroborated
    // probe correctly declined to reap, and this sweep's uncorroborated one
    // terminalized the same, demonstrably-live execution anyway — which then
    // got a second, duplicate worker dispatched onto it. These tests are the
    // representative fixture for that class of same-tick occurrence.

    /// A worker whose durable shell pid probes dead, but which has emitted a
    /// hook well within the corroboration window, must NOT be terminalized —
    /// the tracked pid was a transient/reused identity, not proof of death.
    #[tokio::test]
    async fn recent_hook_activity_spares_a_falsely_probed_dead_pane() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-corrob", "local", Some(dead_pid()));
        seed_dispatch_run(&db, &automation, &exec.id, 1_700_000_000);

        let live_states = LiveWorkerStateRegistry::new();
        live_states.register_spawn(1, &exec.id, "claude-opus-4-7", 424242, None);
        use boss_protocol::WorkerEvent;
        live_states.apply_event(
            1,
            &WorkerEvent::PreToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
            },
        );
        live_states.apply_event(
            1,
            &WorkerEvent::PostToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
                tool_response: serde_json::json!({}),
            },
        );

        let sink = NoopDispatchEventSink;
        let reconciled = reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), Some(&live_states), None).await;
        assert!(
            !reconciled,
            "a worker with recent hook activity must not be reaped even when its tracked pid probes dead",
        );
        assert_eq!(
            db.get_execution(&exec.id).unwrap().status,
            ExecutionStatus::WaitingHuman,
            "the execution must stay untouched, not terminalized",
        );
    }

    /// A tool in flight (a long foreground build with no hook for minutes)
    /// also corroborates — mirrors the incident's "tool `Bash` in flight"
    /// same-tick occurrences.
    #[tokio::test]
    async fn tool_in_flight_spares_a_falsely_probed_dead_pane() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-corrob-tool", "local", Some(dead_pid()));

        let live_states = LiveWorkerStateRegistry::new();
        live_states.register_spawn(1, &exec.id, "claude-opus-4-7", 424242, None);
        use boss_protocol::WorkerEvent;
        live_states.apply_event(
            1,
            &WorkerEvent::PreToolUse {
                session_id: "s".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
            },
        );

        let sink = NoopDispatchEventSink;
        assert!(
            !reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), Some(&live_states), None).await,
            "a tool in flight must spare the worker from the pane-death reap",
        );
    }

    /// A genuinely dead worker — no live-state entry at all for its
    /// execution id — is still reaped: corroboration narrows the false-reap
    /// window, it does not disable reaping.
    #[tokio::test]
    async fn no_live_state_entry_still_reaps_a_genuinely_dead_pane() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-corrob-dead", "local", Some(dead_pid()));

        let live_states = LiveWorkerStateRegistry::new();
        let sink = NoopDispatchEventSink;
        assert!(
            reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), Some(&live_states), None).await,
            "with no corroborating activity the worker must still be reaped",
        );
        assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Orphaned);
    }

    // ─── cube lease release on reap ────────────────────────────────────────────

    /// Records every `force_release_lease` call; every other [`CubeClient`]
    /// method is unreachable from this sweep.
    #[derive(Default)]
    struct RecordingCube {
        force_releases: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingCube {
        fn force_release_calls(&self) -> Vec<String> {
            self.force_releases.lock().unwrap().clone()
        }
    }

    crate::stub_cube_client! { RecordingCube {
        async fn force_release_lease(&self, lease_id: &str, _: Option<&str>) -> anyhow::Result<()> {
            self.force_releases.lock().unwrap().push(lease_id.to_owned());
            Ok(())
        }
    } }

    /// `run_one_pass` reaping a dead-pane zombie must force-release its cube
    /// lease. `mark_execution_orphaned` deliberately leaves the lease columns
    /// on the row (a resume redispatch may reclaim the workspace), but this
    /// sweep's actual redispatch path (the plain orphan-active sweep) never
    /// resumes in place — it dispatches an entirely fresh execution — so a
    /// row reaped without this release leaks its lease forever. This is the
    /// "leases leak durably" half of the false-reap incident.
    #[tokio::test]
    async fn run_one_pass_reaps_and_releases_a_lease_without_recovery_proof() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-lease", "local", Some(dead_pid()));
        assert_eq!(
            exec.cube_lease_id.as_deref(),
            Some("lease-1"),
            "precondition: the parked execution carries a lease to release",
        );
        let db = Arc::new(db);

        let coordinator = make_coordinator(db.clone(), 1);
        let cube = RecordingCube::default();
        let sink = NoopDispatchEventSink;
        let convergence = crate::worker_readoption::NoopLiveWorkerConvergence;

        let outcome = run_one_pass(db.as_ref(), coordinator, &sink, &convergence, &cube).await;

        assert_eq!(outcome.reaped, 1);
        assert_eq!(cube.force_release_calls(), ["lease-1"]);
        assert_eq!(db.get_execution(&exec.id).unwrap().cube_lease_id.as_deref(), None);
        // Nothing was recorded to preserve from, which is reported rather than
        // a reason to keep the workspace leased.
        let items = db.list_attention_items(&exec.id).unwrap();
        assert!(items.iter().any(|item| item.kind == "preserved_work_needs_inspection"));
        assert!(
            items
                .iter()
                .all(|item| item.kind != crate::workspace_lease_release::LEASE_UNRELEASED_ATTENTION_KIND)
        );
    }

    /// A stale hook permits the durable dead-pid reap, but the registry still
    /// owning the execution prevents returning a potentially live workspace
    /// to the lease pool.
    #[tokio::test]
    async fn reconcile_skips_lease_release_when_live_registry_still_tracks_execution() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-live-lease", "local", Some(dead_pid()));
        let live_states = LiveWorkerStateRegistry::new();
        live_states.register_spawn(1, &exec.id, "claude-opus-4-7", 424242, None);

        let now = now_epoch_secs();
        live_states.set_last_event_at_for_test(
            1,
            crate::live_worker_state::iso8601_utc(now - crate::durable_liveness::CORROBORATION_WINDOW_SECS - 1),
        );

        let sink = NoopDispatchEventSink;
        let cube = RecordingCube::default();
        assert!(
            reconcile_if_pane_dead(&db, &sink, &exec, now, Some(&live_states), Some(&cube)).await,
            "the stale registry hook must not prevent the durable dead-pid reap",
        );
        assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Orphaned);
        assert!(
            cube.force_release_calls().is_empty(),
            "a live registry entry must keep the potentially active workspace leased",
        );
    }

    /// Idle-park NULLs `workspace_path` in the same transaction that
    /// terminalizes; a later `session_end` readopt that restores `running`
    /// without restoring the path used to vanish from both DB-driven death
    /// sweeps. The pid-keyed candidate set must still see that row.
    #[tokio::test]
    async fn empty_workspace_path_with_dead_pid_is_still_a_candidate_and_is_reaped() {
        let (_d, db) = open_db();
        let product = create_product(&db);
        let automation = create_automation(&db, &product);
        let exec = parked_triage_execution(&db, &automation, "/tmp/ws-phantom", "local", Some(dead_pid()));
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET workspace_path = '', cube_lease_id = NULL WHERE id = ?1",
                rusqlite::params![&exec.id],
            )
            .unwrap();
        let exec = db.get_execution(&exec.id).unwrap();
        assert_eq!(exec.workspace_path.as_deref(), Some(""));
        assert!(
            db.list_non_terminal_executions_with_workspace()
                .unwrap()
                .iter()
                .all(|row| row.id != exec.id),
            "the workspace-keyed query must not see a cleared path — that is the blinding defect",
        );
        assert!(
            db.list_non_terminal_executions_with_local_shell_pid()
                .unwrap()
                .iter()
                .any(|row| row.id == exec.id),
            "the pid-keyed query must still reach a non-terminal row with a durable dead pid",
        );

        let sink = NoopDispatchEventSink;
        assert!(
            reconcile_if_pane_dead(&db, &sink, &exec, now_epoch_secs(), None, None).await,
            "a phantom running/waiting_human row with a dead durable pid must still be reaped",
        );
        assert_eq!(db.get_execution(&exec.id).unwrap().status, ExecutionStatus::Orphaned);
    }
}
