//! The pause-only forced-dispatch override: the read-only admission
//! evaluators (`evaluate_dispatch_admission` for CLI,
//! `evaluate_board_dispatch_admission` for the board preview/confirmed drag)
//! and the mutating CLI orchestration (`dispatch_with_pause_bypass`).
//! Confirmed macOS drag-to-Doing moves go through
//! [`ExecutionCoordinator::launch_from_board_move`] using
//! [`ExecutionCoordinator::evaluate_board_dispatch_admission`]. See
//! `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
//!
//! [`ExecutionCoordinator::evaluate_dispatch_admission`] is the ONE
//! reason-producing function: both the board variant and
//! [`ExecutionCoordinator::dispatch_with_pause_bypass`]'s mutating refusal
//! path build on it, so a confirmation the app renders can never promise
//! something the mutating request doesn't also honor.

use std::collections::HashSet;

use anyhow::bail;
use boss_protocol::{
    ADMISSION_BLOCKER_AUTOSTART_DISABLED, ADMISSION_BLOCKER_CHURN_GUARD_PARKED, ADMISSION_BLOCKER_DELIBERATE_PARKED,
    ADMISSION_BLOCKER_FOCUS_MODE, ADMISSION_BLOCKER_INELIGIBLE_STATUS, ADMISSION_BLOCKER_INTERACTIVE_CONCURRENCY_CAP,
    ADMISSION_BLOCKER_UNMET_DEPENDENCY, DispatchAdmission, DispatchAdmissionBlocker, DispatchAdmissionEntryPoint,
    DispatchPauseSnapshot, RequestExecutionInput,
};

use super::*;
use crate::work::CancelExecutionOpts;
use boss_protocol::StatusActor;

/// Blocker codes that a plain (non-forced) `RequestExecution` has
/// always bypassed regardless of `force` — see
/// `request_execution_in_tx_with_live_check`'s unconditional
/// `resolve_attention_kind_in_tx` (churn-guard),
/// `task_accepts_execution`'s doc comment (autostart, "explicit
/// RequestExecution still creates a ready execution"), and the
/// deliberate-park fact on `dispatch_admission_facts` (a blocked
/// declaration; `bossctl work start` is the un-park). The design's
/// non-goals are explicit that a forced explicit start retains those same
/// pre-existing behaviors rather than the new force bit newly authorizing
/// them, so [`DispatchAdmission::blockers`] reports them for transparency
/// (the confirmation UI names every constraint force does not touch) but
/// none of them ever cause [`ExecutionCoordinator::dispatch_with_pause_bypass`]
/// to refuse a request that would otherwise succeed.
const INFORMATIONAL_ONLY_BLOCKER_CODES: &[&str] = &[
    ADMISSION_BLOCKER_CHURN_GUARD_PARKED,
    ADMISSION_BLOCKER_AUTOSTART_DISABLED,
    ADMISSION_BLOCKER_DELIBERATE_PARKED,
];

/// Result of [`ExecutionCoordinator::dispatch_with_pause_bypass`]: the
/// execution row it settled on, and whether *this call* is the one that
/// actually claimed/dispatched it. `claimed: false` means the row already
/// belonged to something else — an already-live execution that predates
/// this request — so the caller must not report a dispatch it didn't
/// perform.
#[derive(Debug)]
pub struct PauseBypassOutcome {
    pub execution: WorkExecution,
    pub claimed: bool,
    /// `true` only when this call went through the actual pause-bypass
    /// claim machinery (marked the row bypass-eligible, drained it past an
    /// active pause, and confirmed the claim). `false` for the "no pause
    /// was active to bypass" ordinary path and for the idempotent
    /// already-live-execution path — in both of those, nothing was ever
    /// claimed past a pause, so a caller deciding whether a row is
    /// genuinely still held by a pause must not treat either as if it
    /// were.
    pub bypassed_active_pause: bool,
}

fn entry_point_label(entry_point: DispatchAdmissionEntryPoint) -> &'static str {
    match entry_point {
        DispatchAdmissionEntryPoint::Cli => "cli",
        DispatchAdmissionEntryPoint::AppDrag => "app_drag",
        DispatchAdmissionEntryPoint::OperatorAnswer => "operator_answer",
    }
}

fn describe_blockers(blockers: &[&DispatchAdmissionBlocker]) -> String {
    blockers
        .iter()
        .map(|b| b.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Given an already-computed [`DispatchAdmission`], decide whether a
/// pause-only override should proceed — and if not, why. Shared by the
/// synchronous pre-check `handle_move_work_item_on_board` runs before ever
/// touching the board (so a refused drag never flips status in the first
/// place — the "bounce the card back" behavior) and by
/// [`ExecutionCoordinator::dispatch_with_pause_bypass`]'s own authoritative
/// re-check, so the two can never drift on what counts as a refusal — the
/// design's "one reason-producing function" constraint applied one level
/// down from [`ExecutionCoordinator::evaluate_dispatch_admission`] itself.
///
/// Returns `Ok(true)` when the pause is active, overridable, and — if
/// `observed_pause_since_epoch_s` was supplied — still the same generation
/// the caller observed: go ahead and attempt the bypass. `Ok(false)` when
/// no pause is active at all (nothing to override — proceed as an
/// ordinary start, exactly as the design's "pause was lifted" case
/// requires). `Err(reason)` when something refuses outright: a hard
/// blocker, a non-overridable (breaker-origin) pause, or a stale
/// confirmation.
pub fn pause_bypass_decision(
    admission: &DispatchAdmission,
    observed_pause_since_epoch_s: Option<u64>,
) -> std::result::Result<bool, String> {
    let hard_blockers: Vec<&DispatchAdmissionBlocker> = admission
        .blockers
        .iter()
        .filter(|b| !INFORMATIONAL_ONLY_BLOCKER_CODES.contains(&b.code.as_str()))
        .collect();
    if !hard_blockers.is_empty() {
        return Err(format!(
            "blocked even with force: {}",
            describe_blockers(&hard_blockers)
        ));
    }
    if !admission.pause.active {
        return Ok(false);
    }
    if !admission.pause.overridable {
        return Err(format!(
            "dispatch is paused by {} ({}) — this pause is not overridable",
            admission.pause.origin.as_deref().unwrap_or("unknown"),
            admission.pause.reason.as_deref().unwrap_or("no reason recorded"),
        ));
    }
    if let Some(observed) = observed_pause_since_epoch_s
        && admission.pause.paused_since_epoch_s != Some(observed)
    {
        return Err(format!(
            "the dispatch pause changed since it was last observed (now: {}) — re-check and confirm again",
            admission.pause.reason.as_deref().unwrap_or("no reason recorded"),
        ));
    }
    Ok(true)
}

impl ExecutionCoordinator {
    /// Read-only: would `work_item_id` dispatch right now, and if not,
    /// why not? Computes the current dispatch-pause snapshot plus every
    /// blocker in [`INFORMATIONAL_ONLY_BLOCKER_CODES`] and the genuinely
    /// enforced ones (ineligible status, unmet dependencies, the
    /// interactive concurrency cap). No DB writes, no dispatch events —
    /// this never mutates anything, unlike the request path it mirrors.
    pub async fn evaluate_dispatch_admission(&self, work_item_id: &str) -> Result<DispatchAdmission> {
        let facts = self.work_db.dispatch_admission_facts(work_item_id)?;
        let mut blockers = Vec::new();
        if let Some(reason) = &facts.ineligible_reason {
            blockers.push(DispatchAdmissionBlocker {
                code: ADMISSION_BLOCKER_INELIGIBLE_STATUS.to_string(),
                message: reason.clone(),
            });
        }
        if !facts.unmet_dependencies.is_empty() {
            blockers.push(DispatchAdmissionBlocker {
                code: ADMISSION_BLOCKER_UNMET_DEPENDENCY.to_string(),
                message: format!(
                    "blocked by an unmet dependency — gated by [{}]; remove the edge or wait for the prereq to complete",
                    facts.unmet_dependencies.join(", ")
                ),
            });
        }
        if facts.churn_guard_parked {
            blockers.push(DispatchAdmissionBlocker {
                code: ADMISSION_BLOCKER_CHURN_GUARD_PARKED.to_string(),
                message: "churn-guard parked (an explicit start always clears this, force or not)".to_string(),
            });
        }
        if facts.autostart_disabled {
            blockers.push(DispatchAdmissionBlocker {
                code: ADMISSION_BLOCKER_AUTOSTART_DISABLED.to_string(),
                message: "autostart is disabled (an explicit start always bypasses this, force or not)".to_string(),
            });
        }
        if facts.deliberate_parked {
            blockers.push(DispatchAdmissionBlocker {
                code: ADMISSION_BLOCKER_DELIBERATE_PARKED.to_string(),
                message:
                    "deliberately parked after a blocked declaration (an explicit start resumes this, force or not)"
                        .to_string(),
            });
        }
        // Dispatch focus mode holds every row outside the focus set, and a
        // pause-only force start does not override it (`bossctl agents
        // launch` is the explicit bypass). Resolution failure reads as out of
        // scope, matching the drain's fail-closed rule.
        let focus = self.dispatch_focus();
        if facts.ineligible_reason.is_none()
            && focus.is_active()
            && !self
                .work_db
                .work_item_in_dispatch_focus(&facts.resolved_work_item_id, &focus)
                .unwrap_or(false)
        {
            blockers.push(DispatchAdmissionBlocker {
                code: ADMISSION_BLOCKER_FOCUS_MODE.to_string(),
                message: format!(
                    "dispatch focus mode is on and {} is outside the focus set — add its project or product with \
                     `bossctl dispatch focus add`, clear focus, or use `bossctl agents launch`",
                    facts.resolved_work_item_id
                ),
            });
        }
        // The interactive concurrency cap only governs main-pool work, and
        // only means anything once the row is otherwise eligible.
        if facts.ineligible_reason.is_none() && facts.targets_main_pool && !facts.is_critical {
            let occupancy = self.worker_pool.occupancy().await;
            let cap = self.max_concurrent_interactive_workers();
            if occupancy.working >= cap {
                let message = if occupancy.lease_pending == 0 {
                    format!(
                        "interactive concurrency cap reached ({}/{cap} workers live)",
                        occupancy.working
                    )
                } else {
                    format!(
                        "interactive concurrency cap reached ({}/{cap} workers live, {} waiting for a workspace)",
                        occupancy.working, occupancy.lease_pending
                    )
                };
                blockers.push(DispatchAdmissionBlocker {
                    code: ADMISSION_BLOCKER_INTERACTIVE_CONCURRENCY_CAP.to_string(),
                    message,
                });
            }
        }
        let mut pause = self.dispatch_pause_snapshot();
        if boss_engine_storage_values::dispatch_pause::exempts_work(
            pause.overridable,
            facts.exempt_from_operator_pause,
            facts.targets_main_pool && facts.is_critical,
        ) {
            // Reviews and critical main-pool work are exempt from operator
            // new-work pauses in the drain; neither needs a one-shot forced override.
            pause = DispatchPauseSnapshot::default();
        }
        let would_dispatch = !Self::has_hard_blocker(&blockers) && !pause.active;
        Ok(DispatchAdmission::builder()
            .work_item_id(facts.resolved_work_item_id)
            .would_dispatch(would_dispatch)
            .pause(pause)
            .blockers(blockers)
            .build())
    }

    /// Preview a board launch, which bypasses focus and the interactive cap.
    pub async fn evaluate_board_dispatch_admission(&self, work_item_id: &str) -> Result<DispatchAdmission> {
        let mut admission = self.evaluate_dispatch_admission(work_item_id).await?;
        admission.blockers.retain(|blocker| {
            !matches!(
                blocker.code.as_str(),
                ADMISSION_BLOCKER_FOCUS_MODE | ADMISSION_BLOCKER_INTERACTIVE_CONCURRENCY_CAP
            )
        });
        admission.would_dispatch = !Self::has_hard_blocker(&admission.blockers) && !admission.pause.active;
        Ok(admission)
    }

    fn has_hard_blocker(blockers: &[DispatchAdmissionBlocker]) -> bool {
        blockers
            .iter()
            .any(|b| !INFORMATIONAL_ONLY_BLOCKER_CODES.contains(&b.code.as_str()))
    }

    /// The current global dispatch pause, as [`DispatchAdmission`] reports
    /// it. `overridable` is [`DispatchPause::accepts_pause_bypass`] — an
    /// operator pause that keeps the default scope.
    pub(super) fn dispatch_pause_snapshot(&self) -> DispatchPauseSnapshot {
        // One snapshot so origin, scope, reason and timestamp describe the
        // same pause episode.
        let Some(pause) = self.dispatch_pause() else {
            return DispatchPauseSnapshot::default();
        };
        DispatchPauseSnapshot::builder()
            .active(true)
            .origin(pause.origin.as_metadata_str())
            .reason(pause.reason.clone())
            .paused_since_epoch_s(pause.since_epoch_s)
            .scope(pause.scope)
            .overridable(pause.accepts_pause_bypass())
            .build()
    }

    /// Mark `execution_id` exempt from `drain_ready_queue`'s pause gate for
    /// exactly the next row-visit that consumes it. See the
    /// `dispatch_pause_bypass_execution_ids` field doc for the full
    /// single-shot contract.
    pub(super) fn mark_dispatch_pause_bypass(&self, execution_id: &str) {
        self.dispatch_pause_bypass_execution_ids
            .lock()
            .unwrap()
            .insert(execution_id.to_string());
    }

    /// Consume (and report whether it was present) the pause-bypass marker
    /// for `execution_id`. Called from `drain_ready_queue`'s pause gate
    /// (the normal single-shot consumption) and, belt-and-suspenders, from
    /// [`Self::dispatch_with_pause_bypass`] after its own drain pass
    /// returns, so a row the pass never even visited can't remain
    /// bypass-eligible for a later pass.
    pub(super) fn take_dispatch_pause_bypass(&self, execution_id: &str) -> bool {
        self.dispatch_pause_bypass_execution_ids
            .lock()
            .unwrap()
            .remove(execution_id)
    }

    pub(crate) fn mark_requested_host(&self, execution_id: &str, host_id: String) {
        self.requested_host_ids
            .lock()
            .unwrap()
            .insert(execution_id.to_string(), host_id);
    }

    /// Whether `work_item_id` is a `todo` row flagged `autostart`: one that is
    /// waiting to be auto-dispatched, so cancelling its only execution would
    /// leave it stranded unless the cancel parks it.
    fn work_item_is_dispatch_pending(&self, work_item_id: &str) -> bool {
        matches!(
            self.work_db.get_work_item(work_item_id),
            Ok(crate::work::WorkItem::Task(task) | crate::work::WorkItem::Chore(task))
                if task.status == boss_protocol::TaskStatus::Todo && task.autostart
        )
    }

    pub(super) fn take_requested_host(&self, execution_id: &str) -> Option<String> {
        self.requested_host_ids.lock().unwrap().remove(execution_id)
    }

    /// Non-destructive read of the `--host` routing constraint. Host
    /// selection must not remove the entry at selection time: everything
    /// after selection (adapter build, `cube repo ensure`, workspace
    /// lease) can still fail recoverably, and a retry that re-enters
    /// selection needs the constraint to still be there. Callers that
    /// genuinely consume the constraint (a successful dispatch, or a
    /// terminal cancel) use [`Self::take_requested_host`] instead.
    pub(super) fn requested_host_for(&self, execution_id: &str) -> Option<String> {
        self.requested_host_ids.lock().unwrap().get(execution_id).cloned()
    }

    /// Mutating: admit `input.work_item_id` past an active, overridable
    /// (operator-origin) global dispatch pause for this one request, or
    /// refuse and explain why — using the exact same
    /// [`Self::evaluate_dispatch_admission`] the read-only preview RPC
    /// calls. Requires `input.entry_point` to be set.
    ///
    /// When no pause is active at all, this is indistinguishable from an
    /// ordinary `RequestExecution` — no synchronous wait, no override or
    /// refusal event recorded, per the design's "pause was lifted"
    /// handling. When a pause IS active and overridable, and every other
    /// constraint already clears, this creates/reuses the `ready` row
    /// exactly as the ordinary path does, marks it bypass-eligible for one
    /// `drain_ready_queue` pass, and synchronously awaits that pass so the
    /// caller learns the real outcome (dispatched, or refused with no
    /// residue) instead of "queued, maybe."
    pub async fn dispatch_with_pause_bypass(
        self: &Arc<Self>,
        input: RequestExecutionInput,
        live_states: Arc<dyn LiveWorkerLiveness>,
    ) -> Result<PauseBypassOutcome> {
        let entry_point = input
            .entry_point
            .context("bypass_dispatch_pause requires entry_point")?;
        let work_item_id = input.work_item_id.clone();
        let observed_pause_since_epoch_s = input.observed_pause_since_epoch_s;
        let admission = self.evaluate_dispatch_admission(&work_item_id).await?;

        match pause_bypass_decision(&admission, observed_pause_since_epoch_s) {
            Ok(true) => {}
            Ok(false) => {
                // Nothing to override: proceed exactly as an ordinary
                // explicit start would, with none of the bypass machinery
                // below. Capture the non-terminal rows first: the ordinary
                // path can reuse an already-live execution, which this
                // request did not claim or dispatch.
                let pre_existing: HashSet<String> = self
                    .work_db
                    .list_executions(Some(&work_item_id))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| !e.status.is_terminal())
                    .map(|e| e.id)
                    .collect();
                let execution = self.request_execution_ordinary(input, live_states).await?;
                let claimed = !pre_existing.contains(&execution.id) || execution.status == ExecutionStatus::Ready;
                return Ok(PauseBypassOutcome {
                    execution,
                    claimed,
                    bypassed_active_pause: false,
                });
            }
            Err(reason) => {
                self.emit_pause_override_refused(&work_item_id, entry_point, &admission.pause, &reason)
                    .await;
                bail!("cannot force-start {work_item_id}: {reason}");
            }
        }

        // Every non-pause constraint clears, and the pause is a fresh,
        // overridable, operator-origin pause. Capture the pre-existing
        // non-terminal execution ids so we can tell "reused an execution
        // that predated this request" (leave it alone on refusal) from "we
        // created this row" (cancel it on refusal — no residue).
        let pre_existing: HashSet<String> = self
            .work_db
            .list_executions(Some(&work_item_id))
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !e.status.is_terminal())
            .map(|e| e.id)
            .collect();

        let execution = self.request_execution_via_db(input, live_states)?;
        let was_new = !pre_existing.contains(&execution.id);

        if execution.status != ExecutionStatus::Ready {
            // Idempotent path: an already-live execution already owns the
            // dispatch slot for this work item — nothing to bypass. This
            // request did not claim anything; report that honestly rather
            // than letting the caller assume it dispatched.
            return Ok(PauseBypassOutcome {
                execution,
                claimed: false,
                bypassed_active_pause: false,
            });
        }

        self.mark_dispatch_pause_bypass(&execution.id);
        self.drain_ready_queue().await;
        // Belt-and-suspenders single-shot consumption — see the doc on
        // `take_dispatch_pause_bypass`.
        self.take_dispatch_pause_bypass(&execution.id);

        // `drain_ready_queue`'s serial decision section (claim vs. hold) is
        // synchronous and fully complete by the time the `.await` above
        // returns — every row it claimed in this pass has already taken its
        // `inflight_dispatches` reservation and had its slow
        // `schedule_execution` tail spawned off (see `dispatch_inflight`'s
        // module doc), so "was this row claimed" is knowable right now with
        // no waiting. Deliberately NOT waiting for that tail to finish: it
        // runs cube operations (repo ensure, workspace lease) that can take
        // up to their own multi-retry budget, and once force has gotten the
        // row *claimed* past the pause, whether the spawn itself then
        // succeeds or fails is an infrastructure question the engine's
        // ordinary retry/backoff machinery already owns — exactly as it
        // would for a claim an unpaused drain pass made. Re-checking DB
        // status first covers the (rare, fake-runner-speed) case where the
        // whole tail already finished inline before this line runs.
        let refreshed = self.work_db.get_execution(&execution.id).unwrap_or(execution);
        let claimed = refreshed.status != ExecutionStatus::Ready
            || self.inflight_dispatches.is_work_item_dispatching(&work_item_id);
        if claimed {
            self.emit_pause_override(&refreshed.id, &refreshed.work_item_id, entry_point, &admission.pause)
                .await;
            return Ok(PauseBypassOutcome {
                execution: refreshed,
                claimed: true,
                bypassed_active_pause: true,
            });
        }

        // Never claimed at all -- a dynamic constraint (interactive cap, a
        // chain hold, ...) still held it once the pause was set aside.
        // Leave no residue for a row this request created.
        let reason = refreshed
            .dispatch_wait_reason
            .clone()
            .unwrap_or_else(|| "blocked after the pause was set aside (reason not recorded)".to_string());
        if was_new {
            let cancel_reason = format!("pause-only forced dispatch refused: {reason}");
            if let Ok(cancelled) = self.work_db.cancel_execution_with_outcome(
                &refreshed.id,
                CancelExecutionOpts {
                    // Records its own timeline event with richer context.
                    caller_records_timeline: true,
                    peer_pid: None,
                    reason: Some(cancel_reason.clone()),
                    queued_only: true,
                    record_failure_reason: false,
                    // "Leave no residue": a row that was not dispatch-pending
                    // must not come out of this request parked under a cancel
                    // stamp. A dispatch-pending row (`todo` + `autostart`)
                    // would otherwise be left behind a cancelled execution
                    // with nothing queued, so it is parked with this reason.
                    keep_work_item_schedulable: !self.work_item_is_dispatch_pending(&work_item_id),
                    actor: StatusActor::Engine,
                    ..CancelExecutionOpts::default()
                },
            ) {
                self.record_engine_cancel(&cancelled, refreshed.status.clone(), &cancel_reason)
                    .await;
            }
            // This row can carry a `--host` routing constraint set by
            // `request_execution_via_db` just above; it will never drain
            // now, so drop the constraint rather than leaking it.
            self.take_requested_host(&refreshed.id);
        }
        self.emit_pause_override_refused(&work_item_id, entry_point, &admission.pause, &reason)
            .await;
        bail!("cannot force-start {work_item_id}: {reason}");
    }

    /// The plain (non-bypass) `request_execution` + `kick()` path, shared
    /// by [`Self::dispatch_with_pause_bypass`]'s "pause already lifted"
    /// case so it behaves identically to an ordinary `RequestExecution`.
    async fn request_execution_ordinary(
        self: &Arc<Self>,
        input: RequestExecutionInput,
        live_states: Arc<dyn LiveWorkerLiveness>,
    ) -> Result<WorkExecution> {
        let execution = self.request_execution_via_db(input, live_states)?;
        self.kick();
        Ok(execution)
    }

    /// Non-blocking, in-transaction check that the engine is still starting
    /// `execution_id`'s worker: its dispatch reservation is held, or
    /// `run_execution` is still driving its spawn.
    ///
    /// The live-worker registry cannot answer this: a pane is registered only
    /// seconds after the row turns `running` and commits its run. This runs
    /// from the store predicate while the DB connection is held, and the
    /// reservation table lock is held across DB calls elsewhere, so it must
    /// never block: a busy lock reads as "starting" (fail safe toward not
    /// abandoning the run).
    pub(super) fn starting_worker_nonblocking(&self, execution_id: &str) -> bool {
        self.inflight_dispatches
            .try_is_execution_dispatching(execution_id)
            .unwrap_or(true)
            || self.try_is_driving_run(execution_id).unwrap_or(true)
    }

    /// Create or reuse the work item's execution for an explicit request
    /// (`bossctl work start`, `bossctl agents launch`, a kanban drag).
    ///
    /// An existing run counts as live when the registry has its pane, when it
    /// is in the starting-set snapshot taken before the transaction, or when
    /// the non-blocking in-transaction read ([`Self::starting_worker_nonblocking`])
    /// says the engine is still bringing it up. The in-transaction read closes
    /// the window in which a dispatch reserves and commits the run after the
    /// snapshot but before the transaction begins.
    /// Only a run that is neither is treated as stale and replaced, so a
    /// request that arrives right behind a dispatch returns the run that
    /// dispatch started instead of abandoning it.
    ///
    /// A run this request does replace is abandoned with its cube lease still
    /// recorded. The request starts that run's release before returning (see
    /// [`Self::release_abandoned_run`]), so the successor it just queued is
    /// not left waiting for a sweep to notice.
    /// Build the live-worker predicate shared by `request_execution_via_db`
    /// and `launch_from_board_move`: a snapshot of in-flight reservations and
    /// driving runs taken before any DB transaction, unioned with the live-pane
    /// registry and the non-blocking in-transaction starting check.
    pub(super) fn live_worker_predicate<'a>(
        &'a self,
        live_states: Arc<dyn LiveWorkerLiveness>,
    ) -> impl Fn(&str) -> bool + 'a {
        // Reservation conflict checks take the table lock before querying the DB.
        // Never acquire it from the store predicate, which holds the DB lock.
        // Read reservations before driving runs: the driver takes ownership
        // before the reservation is dropped, so a handoff stays in this union.
        let mut starting = self.inflight_dispatches.execution_ids();
        starting.extend(
            self.driving_runs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .ids
                .iter()
                .cloned(),
        );
        move |id: &str| live_states.is_run_live(id) || starting.contains(id) || self.starting_worker_nonblocking(id)
    }

    pub fn request_execution_via_db(
        self: &Arc<Self>,
        mut input: RequestExecutionInput,
        live_states: Arc<dyn LiveWorkerLiveness>,
    ) -> Result<WorkExecution> {
        let has_worker = self.live_worker_predicate(live_states);
        if let Some(host_id) = input.requested_host_id.clone() {
            // `request_execution_with_live_check` (called below) resolves
            // friendly short ids (a `T`-prefixed short id, `#42`, ...) to a
            // primary id itself, but
            // that resolution happens too late for `--host`: both the
            // live-execution pre-check and `validate_requested_host` need
            // the canonical id *before* that call, or a short id makes the
            // live-execution check silently no-op (an empty `list_executions`
            // result) and `validate_requested_host` bail with "unknown work
            // item id format". Resolve once, up front, and reuse the
            // canonical id everywhere — including the input passed on to
            // `request_execution_with_live_check`, which then resolves it
            // to itself as a no-op.
            input.work_item_id = self.work_db.resolve_work_item_ref(&input.work_item_id)?;
            // `list_executions` now unions in review-guide executions owned
            // by this task via the comparison -> series -> root-task join,
            // but those rows keep their own comparison `work_item_id`, not
            // this task's — filter to rows actually keyed by the requested
            // work item so a live, unrelated review-guide run can't block a
            // `--host` launch for this task.
            let live_execution = self
                .work_db
                .list_executions(Some(&input.work_item_id))?
                .into_iter()
                .find(|execution| {
                    execution.work_item_id == input.work_item_id
                        && !execution.status.is_terminal()
                        && has_worker(&execution.id)
                });
            if let Some(execution) = live_execution {
                bail!(
                    "{} already has a live execution {}; --host cannot move a running dispatch",
                    input.work_item_id,
                    execution.id
                );
            }
            self.validate_requested_host(&input.work_item_id, &host_id)?;
        }
        let requested_host_id = input.requested_host_id.clone();
        // The store asks about one run at most: the started run that governs
        // this work item. Answering "no worker" is what makes it stale.
        let mut judged_stale = None;
        let execution = self.work_db.request_execution_with_live_check(input, |id| {
            let live = has_worker(id);
            if !live {
                judged_stale = Some(id.to_owned());
            }
            live
        })?;
        if let Some(stale) = judged_stale {
            self.release_abandoned_run(&stale);
        }
        if let Some(host_id) = requested_host_id {
            if execution.status != ExecutionStatus::Ready {
                // Reached only after the live-execution pre-check above has
                // already refused every live row (and the in-tx reuse path
                // maps `WaitingDependency` back to `Ready`), so anything
                // landing here is non-`Ready` and *not* live — name what
                // this actually detects rather than repeating the live-
                // execution message. The transaction above already
                // committed a created/refreshed row for this status, so
                // clean it up rather than leaving residue behind an error.
                let cancel_reason = "--host only applies to a queued execution";
                if let Ok(cancelled) = self.work_db.cancel_execution_with_outcome(
                    &execution.id,
                    CancelExecutionOpts {
                        // Records its own timeline event with richer context.
                        caller_records_timeline: true,
                        peer_pid: None,
                        reason: Some(cancel_reason.to_string()),
                        queued_only: true,
                        record_failure_reason: false,
                        // Same residue rule as the pause-refusal cleanup above.
                        keep_work_item_schedulable: !self.work_item_is_dispatch_pending(&execution.work_item_id),
                        actor: StatusActor::Engine,
                        ..CancelExecutionOpts::default()
                    },
                ) {
                    self.record_engine_cancel_detached(&cancelled, execution.status.clone(), cancel_reason);
                }
                bail!(
                    "{} resolved to execution {} in status `{}`; --host only applies to a queued execution",
                    execution.work_item_id,
                    execution.id,
                    execution.status
                );
            }
            // This request-only routing constraint never touches the durable
            // pin escape hatch persisted on the execution.
            self.mark_requested_host(&execution.id, host_id);
        }
        Ok(execution)
    }

    pub(super) async fn emit_pause_override(
        &self,
        execution_id: &str,
        work_item_id: &str,
        entry_point: DispatchAdmissionEntryPoint,
        pause: &DispatchPauseSnapshot,
    ) {
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::DispatchPauseOverride, DispatchOutcome::Ok, execution_id)
                    .with_work_item(work_item_id)
                    .with_details(serde_json::json!({
                        "entry_point": entry_point_label(entry_point),
                        "pause_origin": pause.origin,
                        "pause_reason": pause.reason,
                        "paused_since_epoch_s": pause.paused_since_epoch_s,
                    })),
            )
            .await;
    }

    pub async fn emit_pause_override_refused(
        &self,
        work_item_id: &str,
        entry_point: DispatchAdmissionEntryPoint,
        pause: &DispatchPauseSnapshot,
        reason: &str,
    ) {
        self.dispatch_events
            .emit(
                DispatchEvent::new(
                    Stage::DispatchPauseOverrideRefused,
                    DispatchOutcome::Skipped,
                    work_item_id,
                )
                .with_work_item(work_item_id)
                .with_details(serde_json::json!({
                    "entry_point": entry_point_label(entry_point),
                    "reason": reason,
                    "pause_active": pause.active,
                    "pause_origin": pause.origin,
                    "pause_reason": pause.reason,
                    "paused_since_epoch_s": pause.paused_since_epoch_s,
                })),
            )
            .await;
    }
}
