//! Execution `end_reason` classification: each run's execution end status,
//! refined by a stable reason code derived from the done-declaration outcome
//! (`work_executions.run_done_outcome`), the engine error text written when an
//! execution fails, orphans, or cancels (`work_executions.last_error` /
//! `work_runs.error_text`), cancellation provenance, and the abandonment cause recorded in
//! `task_status_audit` (`property = 'execution_abandoned'`).
//!
//! Every engine end-of-execution writer maps to a dedicated stable code; text
//! matching none falls back to `<status>:other`. Non-terminal executions carry
//! their status unrefined.

/// Stable machine values and human-readable labels for [`classify_end_reason`].
pub mod code {
    // ── completed ────────────────────────────────────────────────────────
    pub const COMPLETED_DELIVERED: &str = "completed:delivered";
    pub const COMPLETED_NO_CHANGES_NEEDED: &str = "completed:no_changes_needed";
    pub const COMPLETED_BLOCKED: &str = "completed:blocked";
    pub const COMPLETED_UNDECLARED: &str = "completed:undeclared";
    pub const COMPLETED_OTHER: &str = "completed:other";

    // ── failed ───────────────────────────────────────────────────────────
    pub const FAILED_PANE_DEATH: &str = "failed:pane_death";
    pub const FAILED_DECLARED_BLOCKED: &str = "failed:declared_blocked";
    pub const FAILED_DELIVERED_WITHOUT_PR: &str = "failed:delivered_without_pr";
    pub const FAILED_NUDGE_BREAKER: &str = "failed:nudge_breaker";
    pub const FAILED_NUDGE_DELIVERY_FAILED: &str = "failed:nudge_delivery_failed";
    pub const FAILED_FOREIGN_PR_BINDING: &str = "failed:foreign_pr_binding";
    pub const FAILED_MERGED_UNSUPPORTED_BASE: &str = "failed:merged_unsupported_base";
    pub const FAILED_BLOCKING_DIALOG: &str = "failed:blocking_dialog";
    pub const FAILED_PROGRESSION_TIMEOUT: &str = "failed:progression_timeout";
    pub const FAILED_NO_DISPOSITION: &str = "failed:no_disposition";
    pub const FAILED_REMOTE_OUTPUT_COLLECTION: &str = "failed:remote_output_collection";
    pub const FAILED_SPAWN_CONFIRMATION: &str = "failed:spawn_confirmation";
    pub const FAILED_DRIVER_ERROR: &str = "failed:driver_error";
    pub const FAILED_PRE_START: &str = "failed:pre_start";
    pub const FAILED_OTHER: &str = "failed:other";

    // ── orphaned ─────────────────────────────────────────────────────────
    pub const ORPHANED_STALE_WORKER_AUTO_REAP: &str = "orphaned:stale_worker_auto_reap";
    pub const ORPHANED_STALE_WORKER_RECONCILE: &str = "orphaned:stale_worker_reconcile";
    pub const ORPHANED_DRIVER_START_TIMEOUT: &str = "orphaned:driver_start_timeout";
    pub const ORPHANED_PROMPT_NOT_ACCEPTED: &str = "orphaned:prompt_not_accepted";
    pub const ORPHANED_DEAD_PID: &str = "orphaned:dead_pid";
    pub const ORPHANED_PANE_DEATH: &str = "orphaned:pane_death";
    pub const ORPHANED_TMUX_PANE_DEAD: &str = "orphaned:tmux_pane_dead";
    pub const ORPHANED_LOST_WORKSPACE: &str = "orphaned:lost_workspace";
    pub const ORPHANED_PANE_NEVER_ATTACHED: &str = "orphaned:pane_never_attached";
    pub const ORPHANED_CUBE_LEASE_HEARTBEAT: &str = "orphaned:cube_lease_heartbeat";
    pub const ORPHANED_REMOTE_LEASE_RECONCILE: &str = "orphaned:remote_lease_reconcile";
    pub const ORPHANED_HOST_OFFLINE: &str = "orphaned:host_offline";
    pub const ORPHANED_TRANSIENT_AUTO_RESUME: &str = "orphaned:transient_auto_resume";
    pub const ORPHANED_TRANSIENT_ESCALATION: &str = "orphaned:transient_escalation";
    pub const ORPHANED_STARTUP_DEAD_WORKER: &str = "orphaned:startup_dead_worker";
    pub const ORPHANED_MISSING_WORK_ITEM: &str = "orphaned:missing_work_item";
    pub const ORPHANED_MANUAL_REAP: &str = "orphaned:manual_reap";
    pub const ORPHANED_OTHER: &str = "orphaned:other";

    // ── cancelled ────────────────────────────────────────────────────────
    pub const CANCELLED_PARENT_PR_MERGED: &str = "cancelled:parent_pr_merged";
    pub const CANCELLED_REQUESTED_HOST_FAILED: &str = "cancelled:requested_host_failed";
    pub const CANCELLED_BOARD_START_REFUSED: &str = "cancelled:board_start_refused";
    pub const CANCELLED_PAUSE_REFUSED: &str = "cancelled:pause_refused";
    pub const CANCELLED_HOST_FLAG_NOT_QUEUED: &str = "cancelled:host_flag_not_queued";
    pub const CANCELLED_PARKED: &str = "cancelled:parked";
    pub const CANCELLED_DEPENDENCY_BLOCKED: &str = "cancelled:dependency_blocked";
    pub const CANCELLED_REMEDIATION_TOMBSTONED: &str = "cancelled:remediation_tombstoned";
    pub const CANCELLED_REVIEW_GUIDE_SUPERSEDED: &str = "cancelled:review_guide_superseded";
    pub const CANCELLED_EXPLICIT_STOP: &str = "cancelled:explicit_stop";
    pub const CANCELLED_TASK_CHANGED: &str = "cancelled:task_changed";
    pub const CANCELLED_EXPLICIT: &str = "cancelled:explicit";
    pub const CANCELLED_OTHER: &str = "cancelled:other";

    // ── abandoned ────────────────────────────────────────────────────────
    pub const ABANDONED_REDUNDANT_DUPLICATE: &str = "abandoned:redundant_duplicate";
    pub const ABANDONED_GHOST_ACTIVE_DEMOTED: &str = "abandoned:ghost_active_demoted";
    pub const ABANDONED_CLOSED_ITEM_STRANDED: &str = "abandoned:closed_item_stranded";
    pub const ABANDONED_STALE_REVISION_RETIRED: &str = "abandoned:stale_revision_retired";
    pub const ABANDONED_STALE_GOVERNING_REDISPATCH: &str = "abandoned:stale_governing_redispatch";
    pub const ABANDONED_PARENT_CLOSED_REVISION: &str = "abandoned:parent_closed_revision";
    pub const ABANDONED_PARENT_CLOSE_SWEEP: &str = "abandoned:parent_close_sweep";
    pub const ABANDONED_RETIRED_SPAWNING_ATTEMPT: &str = "abandoned:retired_spawning_attempt";
    pub const ABANDONED_DEFERRED: &str = "abandoned:deferred";
    pub const ABANDONED_REVIEW_RESERVATION_RELEASED: &str = "abandoned:review_reservation_released";
    pub const ABANDONED_REVIEW_BATCH_REAPED: &str = "abandoned:review_batch_reaped";
    pub const ABANDONED_REVIEW_BATCH_PR_ENDED: &str = "abandoned:review_batch_pr_ended";
    pub const ABANDONED_RUN_FINISHED_ABANDONED: &str = "abandoned:run_finished_abandoned";
    pub const ABANDONED_OTHER: &str = "abandoned:other";
}

/// Inputs to [`classify_end_reason`].
#[derive(Debug, Clone, Copy, Default, bon::Builder)]
pub struct EndReasonInput<'a> {
    pub execution_status: &'a str,
    pub run_done_outcome: Option<&'a str>,
    pub error_text: Option<&'a str>,
    pub abandon_reason: Option<&'a str>,
    #[builder(default)]
    pub execution_started: bool,
    #[builder(default)]
    pub launch_failed: bool,
}

/// Machine value and human-readable display label for one execution's end reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndReason {
    pub value: &'static str,
    pub label: &'static str,
}

impl EndReason {
    const fn new(value: &'static str, label: &'static str) -> Self {
        Self { value, label }
    }
}

/// Classify an execution's end status + done-declaration outcome + engine error
/// text / abandon cause into a stable `(value, label)` pair.
pub fn classify_end_reason(input: EndReasonInput<'_>) -> EndReason {
    let status = input.execution_status.trim();
    let outcome = input.run_done_outcome.map(str::trim).filter(|s| !s.is_empty());
    let error = input.error_text.map(str::trim).filter(|s| !s.is_empty());
    let abandon = input.abandon_reason.map(str::trim).filter(|s| !s.is_empty());

    match status {
        "completed" => classify_completed(outcome),
        "failed" => classify_failed(outcome, error, input.execution_started, input.launch_failed),
        "orphaned" => classify_orphaned(error),
        "cancelled" => classify_cancelled(error),
        "abandoned" => classify_abandoned(abandon, error),
        "running" => EndReason::new("running", "Running"),
        "waiting_human" => EndReason::new("waiting_human", "Waiting for human"),
        "active" => EndReason::new("active", "Active"),
        "ready" => EndReason::new("ready", "Ready"),
        "queued" => EndReason::new("queued", "Queued"),
        "claimed" => EndReason::new("claimed", "Claimed"),
        "waiting_dependency" => EndReason::new("waiting_dependency", "Waiting on dependency"),
        "waiting_review" => EndReason::new("waiting_review", "Waiting for review"),
        "waiting_merge" => EndReason::new("waiting_merge", "Waiting to merge"),
        "" => EndReason::new(crate::classify::NONE_VALUE, "(none)"),
        _ => EndReason::new("other", "Other"),
    }
}

fn classify_completed(outcome: Option<&str>) -> EndReason {
    match outcome {
        Some("delivered") => EndReason::new(code::COMPLETED_DELIVERED, "Completed: delivered"),
        Some("no_changes_needed") => EndReason::new(code::COMPLETED_NO_CHANGES_NEEDED, "Completed: no changes needed"),
        Some("blocked") => EndReason::new(code::COMPLETED_BLOCKED, "Completed: blocked"),
        None => EndReason::new(code::COMPLETED_UNDECLARED, "Completed: undeclared"),
        Some(_) => EndReason::new(code::COMPLETED_OTHER, "Completed: other"),
    }
}

fn classify_failed(
    outcome: Option<&str>,
    error: Option<&str>,
    execution_started: bool,
    launch_failed: bool,
) -> EndReason {
    // Worker declared blocked via `boss propose done --outcome blocked`.
    if outcome == Some("blocked") || error.is_some_and(|text| text.contains("worker declared it could not complete")) {
        return EndReason::new(code::FAILED_DECLARED_BLOCKED, "Failed: declared blocked");
    }

    if let Some(text) = error {
        if text.contains("auto-nudge circuit breaker") || text.contains("nudge loop bounded") {
            return EndReason::new(code::FAILED_NUDGE_BREAKER, "Failed: nudge breaker");
        }
        if text.contains("auto-nudge delivery failed") {
            return EndReason::new(code::FAILED_NUDGE_DELIVERY_FAILED, "Failed: nudge delivery failed");
        }
        if text.contains("foreign-PR guard")
            || text.contains("belongs to another work item")
            || (text.contains("Check which work item really owns") && text.contains("boss task update --pr-url"))
        {
            return EndReason::new(code::FAILED_FOREIGN_PR_BINDING, "Failed: foreign PR binding");
        }
        if text.contains("has merged into a branch other than the repository default") {
            return EndReason::new(
                code::FAILED_MERGED_UNSUPPORTED_BASE,
                "Failed: merged into unsupported base",
            );
        }
        if text.contains("BlockingDialogOnScreen") || text.contains("blocking dialog") {
            return EndReason::new(code::FAILED_BLOCKING_DIALOG, "Failed: blocking dialog");
        }
        if text.contains("progression-run-timeout:") {
            return EndReason::new(code::FAILED_PROGRESSION_TIMEOUT, "Failed: progression timeout");
        }
        if text == "no disposition" || text.contains("error_text = 'no disposition'") {
            return EndReason::new(code::FAILED_NO_DISPOSITION, "Failed: no disposition");
        }
        if text.contains("remote structured-output collection failed") {
            return EndReason::new(
                code::FAILED_REMOTE_OUTPUT_COLLECTION,
                "Failed: remote output collection",
            );
        }
        if text.contains("declared `boss propose done --outcome delivered`")
            || text.contains("A mergeable revision was not delivered")
            || text.contains("Revision mergeability cannot be verified")
            || text.contains("cannot verify that it pushed to")
        {
            return EndReason::new(code::FAILED_DELIVERED_WITHOUT_PR, "Failed: delivered without PR");
        }
        if text.contains("refusing to complete ") && text.contains("recording a failed spawn") {
            return EndReason::new(code::FAILED_SPAWN_CONFIRMATION, "Failed: spawn confirmation");
        }
        if text.contains("progression: driver error:")
            || text.contains("driver reported")
            || text.contains("turn.failed")
            || text.contains("quota exhausted")
        {
            return EndReason::new(code::FAILED_DRIVER_ERROR, "Failed: driver error");
        }
        if text.contains("cube workspace lease")
            || text.contains("no eligible host")
            || text.contains("Workspace blocked:")
            || text.contains("recovery predecessor")
            || text.contains("pre-start")
        {
            return EndReason::new(code::FAILED_PRE_START, "Failed: pre-start");
        }
    }

    if error.is_some_and(|text| {
        text.contains("pane died") || text.contains("pane-death") || text.contains("tmux pane dead")
    }) {
        return EndReason::new(code::FAILED_PANE_DEATH, "Failed: pane death");
    }
    if outcome == Some("delivered") {
        return EndReason::new(code::FAILED_DELIVERED_WITHOUT_PR, "Failed: delivered without PR");
    }
    if launch_failed || !execution_started {
        return EndReason::new(code::FAILED_PRE_START, "Failed: pre-start");
    }
    EndReason::new(code::FAILED_OTHER, "Failed: other")
}

fn classify_orphaned(error: Option<&str>) -> EndReason {
    let Some(text) = error else {
        return EndReason::new(code::ORPHANED_OTHER, "Orphaned: other");
    };
    if text.contains("stale-worker-auto-reap:") {
        return EndReason::new(
            code::ORPHANED_STALE_WORKER_AUTO_REAP,
            "Orphaned: stale worker auto-reap",
        );
    }
    if text.contains("stale-worker-reconcile:") {
        return EndReason::new(
            code::ORPHANED_STALE_WORKER_RECONCILE,
            "Orphaned: stale worker reconcile",
        );
    }
    if text.contains("driver-start-timeout:") {
        return EndReason::new(code::ORPHANED_DRIVER_START_TIMEOUT, "Orphaned: driver start timeout");
    }
    if text.contains("prompt confirmation failed")
        || (text.contains("refusing to complete ") && text.contains("recording a failed spawn"))
        || text.contains("initial prompt was not delivered")
        || text.contains("never started a turn")
    {
        return EndReason::new(code::ORPHANED_PROMPT_NOT_ACCEPTED, "Orphaned: prompt not accepted");
    }
    if text.contains("dead-pid-reconcile:") {
        return EndReason::new(code::ORPHANED_DEAD_PID, "Orphaned: dead PID");
    }
    if text.contains("pane-death reconcile:") || text.contains("pane died") {
        return EndReason::new(code::ORPHANED_PANE_DEATH, "Orphaned: pane death");
    }
    if text.contains("tmux pane dead in session ") {
        return EndReason::new(code::ORPHANED_TMUX_PANE_DEAD, "Orphaned: tmux pane dead");
    }
    if text.contains("lost-workspace reconcile:") {
        return EndReason::new(code::ORPHANED_LOST_WORKSPACE, "Orphaned: lost workspace");
    }
    if text.contains("execution-liveness reconcile:") {
        return EndReason::new(code::ORPHANED_PANE_NEVER_ATTACHED, "Orphaned: pane never attached");
    }
    if text.contains("cube-lease heartbeat:") {
        return EndReason::new(code::ORPHANED_CUBE_LEASE_HEARTBEAT, "Orphaned: cube lease heartbeat");
    }
    if text.contains("remote-lease reconcile:") {
        return EndReason::new(
            code::ORPHANED_REMOTE_LEASE_RECONCILE,
            "Orphaned: remote lease reconcile",
        );
    }
    if text.contains("host-reconcile:") {
        return EndReason::new(code::ORPHANED_HOST_OFFLINE, "Orphaned: host offline");
    }
    if text.contains("(auto-resume attempt ") {
        return EndReason::new(code::ORPHANED_TRANSIENT_AUTO_RESUME, "Orphaned: transient auto-resume");
    }
    if text.contains("transient-recovery escalation (") {
        return EndReason::new(code::ORPHANED_TRANSIENT_ESCALATION, "Orphaned: transient escalation");
    }
    if text.contains("engine startup: recovery probe proved worker dead") {
        return EndReason::new(code::ORPHANED_STARTUP_DEAD_WORKER, "Orphaned: startup dead worker");
    }
    if text.contains("bound work item row no longer exists") {
        return EndReason::new(code::ORPHANED_MISSING_WORK_ITEM, "Orphaned: missing work item");
    }
    if text.contains("manual reap via bossctl agents reap") {
        return EndReason::new(code::ORPHANED_MANUAL_REAP, "Orphaned: manual reap");
    }
    EndReason::new(code::ORPHANED_OTHER, "Orphaned: other")
}

fn classify_cancelled(error: Option<&str>) -> EndReason {
    let Some(text) = error else {
        return EndReason::new(code::CANCELLED_OTHER, "Cancelled: other");
    };
    if text.contains("parent PR merged") {
        return EndReason::new(code::CANCELLED_PARENT_PR_MERGED, "Cancelled: parent PR merged");
    }
    if text.contains("requested host became ineligible") || text.contains("requested host dispatch failed") {
        return EndReason::new(
            code::CANCELLED_REQUESTED_HOST_FAILED,
            "Cancelled: requested host failed",
        );
    }
    if text.contains("start from the board refused") {
        return EndReason::new(code::CANCELLED_BOARD_START_REFUSED, "Cancelled: board start refused");
    }
    if text.contains("pause-only forced dispatch refused") {
        return EndReason::new(code::CANCELLED_PAUSE_REFUSED, "Cancelled: pause refused");
    }
    if text.contains("--host only applies to a queued execution") {
        return EndReason::new(code::CANCELLED_HOST_FLAG_NOT_QUEUED, "Cancelled: host flag not queued");
    }
    if text == "parked" {
        return EndReason::new(code::CANCELLED_PARKED, "Cancelled: parked");
    }
    if text == "dependency blocked" {
        return EndReason::new(code::CANCELLED_DEPENDENCY_BLOCKED, "Cancelled: dependency blocked");
    }
    if text == "remediation tombstoned" {
        return EndReason::new(
            code::CANCELLED_REMEDIATION_TOMBSTONED,
            "Cancelled: remediation tombstoned",
        );
    }
    if text == "review guide superseded" {
        return EndReason::new(
            code::CANCELLED_REVIEW_GUIDE_SUPERSEDED,
            "Cancelled: review guide superseded",
        );
    }
    if text == "explicit stop" {
        return EndReason::new(code::CANCELLED_EXPLICIT_STOP, "Cancelled: explicit stop");
    }
    if text == "task changed" {
        return EndReason::new(code::CANCELLED_TASK_CHANGED, "Cancelled: task changed");
    }
    if text == "explicit cancel" {
        return EndReason::new(code::CANCELLED_EXPLICIT, "Cancelled: explicit");
    }
    EndReason::new(code::CANCELLED_OTHER, "Cancelled: other")
}

fn classify_abandoned(abandon_reason: Option<&str>, error: Option<&str>) -> EndReason {
    if let Some(reason) = abandon_reason {
        return match reason {
            "redundant_duplicate" => {
                EndReason::new(code::ABANDONED_REDUNDANT_DUPLICATE, "Abandoned: redundant duplicate")
            }
            "ghost_active_demoted" => {
                EndReason::new(code::ABANDONED_GHOST_ACTIVE_DEMOTED, "Abandoned: ghost active demoted")
            }
            "closed_item_stranded" => {
                EndReason::new(code::ABANDONED_CLOSED_ITEM_STRANDED, "Abandoned: closed item stranded")
            }
            "stale_revision_retired" => EndReason::new(
                code::ABANDONED_STALE_REVISION_RETIRED,
                "Abandoned: stale revision retired",
            ),
            "stale_governing_redispatch" => EndReason::new(
                code::ABANDONED_STALE_GOVERNING_REDISPATCH,
                "Abandoned: stale governing redispatch",
            ),
            "parent_closed_revision" => EndReason::new(
                code::ABANDONED_PARENT_CLOSED_REVISION,
                "Abandoned: parent closed revision",
            ),
            "parent_close_sweep" => EndReason::new(code::ABANDONED_PARENT_CLOSE_SWEEP, "Abandoned: parent close sweep"),
            "retired_spawning_attempt" => EndReason::new(
                code::ABANDONED_RETIRED_SPAWNING_ATTEMPT,
                "Abandoned: retired spawning attempt",
            ),
            "deferred" => EndReason::new(code::ABANDONED_DEFERRED, "Abandoned: deferred"),
            "review_reservation_released" => EndReason::new(
                code::ABANDONED_REVIEW_RESERVATION_RELEASED,
                "Abandoned: review reservation released",
            ),
            "review_batch_reaped" => {
                EndReason::new(code::ABANDONED_REVIEW_BATCH_REAPED, "Abandoned: review batch reaped")
            }
            "review_batch_pr_ended" => EndReason::new(
                code::ABANDONED_REVIEW_BATCH_PR_ENDED,
                "Abandoned: review batch PR ended",
            ),
            "run_finished_abandoned" => {
                EndReason::new(code::ABANDONED_RUN_FINISHED_ABANDONED, "Abandoned: run finished")
            }
            _ => EndReason::new(code::ABANDONED_OTHER, "Abandoned: other"),
        };
    }

    if let Some(text) = error
        && text.contains("redundant spawn")
    {
        return EndReason::new(code::ABANDONED_REDUNDANT_DUPLICATE, "Abandoned: redundant duplicate");
    }
    EndReason::new(code::ABANDONED_OTHER, "Abandoned: other")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end_reason(
        status: &str,
        outcome: Option<&str>,
        error: Option<&str>,
        abandon: Option<&str>,
        started: bool,
        launch_failed: bool,
    ) -> EndReason {
        classify_end_reason(EndReasonInput {
            execution_status: status,
            run_done_outcome: outcome,
            error_text: error,
            abandon_reason: abandon,
            execution_started: started,
            launch_failed,
        })
    }

    // ── completed ────────────────────────────────────────────────────────

    #[test]
    fn completed_delivered() {
        let r = end_reason("completed", Some("delivered"), None, None, true, false);
        assert_eq!(r.value, code::COMPLETED_DELIVERED);
        assert_eq!(r.label, "Completed: delivered");
    }

    #[test]
    fn completed_no_changes_needed() {
        let r = end_reason("completed", Some("no_changes_needed"), None, None, true, false);
        assert_eq!(r.value, code::COMPLETED_NO_CHANGES_NEEDED);
        assert_eq!(r.label, "Completed: no changes needed");
    }

    #[test]
    fn completed_blocked() {
        let r = end_reason("completed", Some("blocked"), None, None, true, false);
        assert_eq!(r.value, code::COMPLETED_BLOCKED);
        assert_eq!(r.label, "Completed: blocked");
    }

    #[test]
    fn completed_undeclared() {
        let r = end_reason("completed", None, None, None, true, false);
        assert_eq!(r.value, code::COMPLETED_UNDECLARED);
        assert_eq!(r.label, "Completed: undeclared");
    }

    #[test]
    fn completed_other() {
        let r = end_reason("completed", Some("future_outcome"), None, None, true, false);
        assert_eq!(r.value, code::COMPLETED_OTHER);
        assert_eq!(r.label, "Completed: other");
    }

    // ── failed ───────────────────────────────────────────────────────────

    #[test]
    fn failed_declared_blocked_via_outcome() {
        let r = end_reason("failed", Some("blocked"), None, None, true, false);
        assert_eq!(r.value, code::FAILED_DECLARED_BLOCKED);
    }

    #[test]
    fn failed_declared_blocked_via_error_text() {
        let r = end_reason(
            "failed",
            None,
            Some("Execution `exec_1` failed: worker declared it could not complete."),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_DECLARED_BLOCKED);
    }

    #[test]
    fn failed_delivered_without_pr() {
        let r = end_reason(
            "failed",
            Some("delivered"),
            Some("Execution `exec_1` declared `boss propose done --outcome delivered`, but no PR was found."),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_DELIVERED_WITHOUT_PR);
    }

    #[test]
    fn failed_nudge_breaker() {
        let r = end_reason(
            "failed",
            None,
            Some("Execution `exec_1` failed: auto-nudge circuit breaker stopped the attempt after 3 nudges: silent."),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_NUDGE_BREAKER);
    }

    #[test]
    fn failed_nudge_delivery_failed() {
        let r = end_reason(
            "failed",
            None,
            Some("Execution `exec_1` failed: auto-nudge delivery failed 3 times in a row"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_NUDGE_DELIVERY_FAILED);
    }

    #[test]
    fn failed_foreign_pr_binding() {
        let r = end_reason(
            "failed",
            Some("delivered"),
            Some(
                "Execution `exec_1` (run_done) could not be completed: PR belongs to another work item. Check which work item really owns https://github.com/org/repo/pull/1; if this execution opened its own PR, re-bind it with `boss task update --pr-url`.",
            ),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_FOREIGN_PR_BINDING);
    }

    #[test]
    fn failed_merged_unsupported_base() {
        let r = end_reason(
            "failed",
            Some("delivered"),
            Some(
                "https://github.com/org/repo/pull/1: PR targets `feature/parent`. The PR has merged into a branch other than the repository default, so it cannot be retargeted and is not a deliverable.",
            ),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_MERGED_UNSUPPORTED_BASE);
    }

    #[test]
    fn failed_blocking_dialog() {
        let r = end_reason(
            "failed",
            None,
            Some(
                "BlockingDialogOnScreen: pane input refused because a blocking dialog was on screen; matched marker \"Trust\"",
            ),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_BLOCKING_DIALOG);
    }

    #[test]
    fn failed_progression_timeout() {
        let r = end_reason(
            "failed",
            None,
            Some("progression-run-timeout: elapsed 901s (limit 900s)"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_PROGRESSION_TIMEOUT);
    }

    #[test]
    fn failed_no_disposition() {
        let r = end_reason("failed", None, Some("no disposition"), None, true, false);
        assert_eq!(r.value, code::FAILED_NO_DISPOSITION);
    }

    #[test]
    fn failed_remote_output_collection() {
        let r = end_reason(
            "failed",
            None,
            Some("remote structured-output collection failed on host anaplian: ssh exited 255"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_REMOTE_OUTPUT_COLLECTION);
    }

    #[test]
    fn failed_spawn_confirmation() {
        let r = end_reason(
            "failed",
            None,
            Some(
                "refusing to complete claude spawn for exec_1: driver composer never became ready within 45s; recording a failed spawn",
            ),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_SPAWN_CONFIRMATION);
    }

    #[test]
    fn failed_driver_error() {
        let r = end_reason(
            "failed",
            None,
            Some("progression: driver error: rate limit exceeded"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::FAILED_DRIVER_ERROR);
        let quota = end_reason(
            "failed",
            None,
            Some("agy quota exhausted: Individual quota reached. Resets in 52h32m50s."),
            None,
            true,
            false,
        );
        assert_eq!(quota.value, code::FAILED_DRIVER_ERROR);
    }

    #[test]
    fn failed_pre_start_from_error_or_unstarted() {
        let r1 = end_reason(
            "failed",
            None,
            Some("cube workspace lease failed: pool exhausted"),
            None,
            false,
            false,
        );
        assert_eq!(r1.value, code::FAILED_PRE_START);

        let r2 = end_reason("failed", None, Some("unknown launch error"), None, true, true);
        assert_eq!(r2.value, code::FAILED_PRE_START);
    }

    #[test]
    fn failed_other() {
        let r = end_reason("failed", None, Some("unexpected runtime crash"), None, true, false);
        assert_eq!(r.value, code::FAILED_OTHER);
    }

    // ── orphaned ─────────────────────────────────────────────────────────

    #[test]
    fn orphaned_stale_worker_auto_reap() {
        let r = end_reason(
            "orphaned",
            None,
            Some("stale-worker-auto-reap: tmux session boss-tok confirmed live and idle for more than 7200s"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_STALE_WORKER_AUTO_REAP);
    }

    #[test]
    fn orphaned_stale_worker_reconcile() {
        let r = end_reason(
            "orphaned",
            None,
            Some("stale-worker-reconcile: no hook event since 2026-11-28T00:00:00Z (> 1800s)"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_STALE_WORKER_RECONCILE);
    }

    #[test]
    fn orphaned_driver_start_timeout() {
        let r = end_reason(
            "orphaned",
            None,
            Some(
                "driver-start-timeout: a pane and shell came up but no driver-originated signal was observed within 120s",
            ),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_DRIVER_START_TIMEOUT);
    }

    #[test]
    fn orphaned_prompt_not_accepted() {
        let r = end_reason(
            "orphaned",
            None,
            Some(
                "refusing to complete claude spawn for exec_1: the initial prompt was not delivered to the driver; recording a failed spawn; liveness probe: no turn",
            ),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_PROMPT_NOT_ACCEPTED);
    }

    #[test]
    fn orphaned_dead_pid() {
        let r = end_reason(
            "orphaned",
            None,
            Some("dead-pid-reconcile: shell PID 12345 not found (kill(pid,0)=ESRCH)"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_DEAD_PID);
    }

    #[test]
    fn orphaned_pane_death() {
        let r = end_reason(
            "orphaned",
            None,
            Some("pane-death reconcile: worker shell pid 12345 no longer exists (kill(0)=ESRCH)"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_PANE_DEATH);
    }

    #[test]
    fn orphaned_tmux_pane_dead() {
        let r = end_reason(
            "orphaned",
            None,
            Some("tmux pane dead in session boss-worker-1: pane_dead_status=127"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_TMUX_PANE_DEAD);
    }

    #[test]
    fn orphaned_lost_workspace() {
        let r = end_reason(
            "orphaned",
            None,
            Some("lost-workspace reconcile: cube workspace directory `/tmp/ws` no longer exists on disk"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_LOST_WORKSPACE);
    }

    #[test]
    fn orphaned_pane_never_attached() {
        let r = end_reason(
            "orphaned",
            None,
            Some("execution-liveness reconcile: its worker pane never reported a shell pid within 120s of starting"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_PANE_NEVER_ATTACHED);
    }

    #[test]
    fn orphaned_cube_lease_heartbeat() {
        let r = end_reason(
            "orphaned",
            None,
            Some("cube-lease heartbeat: lease `lease_1` failed to refresh 3 consecutive times"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_CUBE_LEASE_HEARTBEAT);
    }

    #[test]
    fn orphaned_remote_lease_reconcile() {
        let r = end_reason(
            "orphaned",
            None,
            Some("remote-lease reconcile: worker pid 99 on host `anaplian` is gone"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_REMOTE_LEASE_RECONCILE);
    }

    #[test]
    fn orphaned_host_offline() {
        let r = end_reason(
            "orphaned",
            None,
            Some("host-reconcile: host `anaplian` is offline (host_disabled); draining execution off it"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_HOST_OFFLINE);
    }

    #[test]
    fn orphaned_transient_auto_resume() {
        let r = end_reason(
            "orphaned",
            None,
            Some("api_error (auto-resume attempt 1/3): 529 Overloaded"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_TRANSIENT_AUTO_RESUME);
    }

    #[test]
    fn orphaned_transient_escalation() {
        let r = end_reason(
            "orphaned",
            None,
            Some("transient-recovery escalation (retries_exhausted): 529 Overloaded"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_TRANSIENT_ESCALATION);
    }

    #[test]
    fn orphaned_startup_dead_worker() {
        let r = end_reason(
            "orphaned",
            None,
            Some("engine startup: recovery probe proved worker dead across restart"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_STARTUP_DEAD_WORKER);
    }

    #[test]
    fn orphaned_missing_work_item() {
        let r = end_reason(
            "orphaned",
            None,
            Some("bound work item row no longer exists"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_MISSING_WORK_ITEM);
    }

    #[test]
    fn orphaned_manual_reap() {
        let r = end_reason(
            "orphaned",
            None,
            Some("manual reap via bossctl agents reap"),
            None,
            true,
            false,
        );
        assert_eq!(r.value, code::ORPHANED_MANUAL_REAP);
    }

    #[test]
    fn orphaned_other() {
        let r = end_reason("orphaned", None, Some("something bespoke"), None, true, false);
        assert_eq!(r.value, code::ORPHANED_OTHER);
    }

    // ── cancelled ────────────────────────────────────────────────────────

    #[test]
    fn cancelled_parent_pr_merged() {
        let r = end_reason("cancelled", None, Some("parent PR merged"), None, true, false);
        assert_eq!(r.value, code::CANCELLED_PARENT_PR_MERGED);
    }

    #[test]
    fn cancelled_requested_host_failed() {
        let r1 = end_reason(
            "cancelled",
            None,
            Some("requested host became ineligible: host disabled"),
            None,
            false,
            false,
        );
        assert_eq!(r1.value, code::CANCELLED_REQUESTED_HOST_FAILED);

        let r2 = end_reason(
            "cancelled",
            None,
            Some("requested host dispatch failed during lease: timeout"),
            None,
            false,
            false,
        );
        assert_eq!(r2.value, code::CANCELLED_REQUESTED_HOST_FAILED);
    }

    #[test]
    fn cancelled_board_start_refused() {
        let r = end_reason(
            "cancelled",
            None,
            Some("start from the board refused: host ineligible"),
            None,
            false,
            false,
        );
        assert_eq!(r.value, code::CANCELLED_BOARD_START_REFUSED);
    }

    #[test]
    fn cancelled_pause_refused() {
        let r = end_reason(
            "cancelled",
            None,
            Some("pause-only forced dispatch refused: not paused"),
            None,
            false,
            false,
        );
        assert_eq!(r.value, code::CANCELLED_PAUSE_REFUSED);
    }

    #[test]
    fn cancelled_host_flag_not_queued() {
        let r = end_reason(
            "cancelled",
            None,
            Some("--host only applies to a queued execution"),
            None,
            false,
            false,
        );
        assert_eq!(r.value, code::CANCELLED_HOST_FLAG_NOT_QUEUED);
    }

    #[test]
    fn cancelled_parked() {
        let r = end_reason("cancelled", None, Some("parked"), None, false, false);
        assert_eq!(r.value, code::CANCELLED_PARKED);
    }

    #[test]
    fn cancelled_dependency_blocked() {
        let r = end_reason("cancelled", None, Some("dependency blocked"), None, true, false);
        assert_eq!(r.value, code::CANCELLED_DEPENDENCY_BLOCKED);
    }

    #[test]
    fn cancelled_remediation_tombstoned() {
        let r = end_reason("cancelled", None, Some("remediation tombstoned"), None, false, false);
        assert_eq!(r.value, code::CANCELLED_REMEDIATION_TOMBSTONED);
    }

    #[test]
    fn cancelled_review_guide_superseded() {
        let r = end_reason("cancelled", None, Some("review guide superseded"), None, false, false);
        assert_eq!(r.value, code::CANCELLED_REVIEW_GUIDE_SUPERSEDED);
    }

    #[test]
    fn cancelled_explicit() {
        let r = end_reason("cancelled", None, Some("explicit cancel"), None, true, false);
        assert_eq!(r.value, code::CANCELLED_EXPLICIT);
    }

    #[test]
    fn cancelled_other() {
        let r = end_reason("cancelled", None, Some("unrecognized cancel reason"), None, true, false);
        assert_eq!(r.value, code::CANCELLED_OTHER);
    }

    // ── abandoned ────────────────────────────────────────────────────────

    #[test]
    fn abandoned_redundant_duplicate() {
        let r = end_reason("abandoned", None, None, Some("redundant_duplicate"), false, false);
        assert_eq!(r.value, code::ABANDONED_REDUNDANT_DUPLICATE);
    }

    #[test]
    fn abandoned_ghost_active_demoted() {
        let r = end_reason("abandoned", None, None, Some("ghost_active_demoted"), false, false);
        assert_eq!(r.value, code::ABANDONED_GHOST_ACTIVE_DEMOTED);
    }

    #[test]
    fn abandoned_closed_item_stranded() {
        let r = end_reason("abandoned", None, None, Some("closed_item_stranded"), false, false);
        assert_eq!(r.value, code::ABANDONED_CLOSED_ITEM_STRANDED);
    }

    #[test]
    fn abandoned_stale_revision_retired() {
        let r = end_reason("abandoned", None, None, Some("stale_revision_retired"), false, false);
        assert_eq!(r.value, code::ABANDONED_STALE_REVISION_RETIRED);
    }

    #[test]
    fn abandoned_stale_governing_redispatch() {
        let r = end_reason(
            "abandoned",
            None,
            None,
            Some("stale_governing_redispatch"),
            false,
            false,
        );
        assert_eq!(r.value, code::ABANDONED_STALE_GOVERNING_REDISPATCH);
    }

    #[test]
    fn abandoned_parent_closed_revision() {
        let r = end_reason("abandoned", None, None, Some("parent_closed_revision"), false, false);
        assert_eq!(r.value, code::ABANDONED_PARENT_CLOSED_REVISION);
    }

    #[test]
    fn abandoned_parent_close_sweep() {
        let r = end_reason("abandoned", None, None, Some("parent_close_sweep"), false, false);
        assert_eq!(r.value, code::ABANDONED_PARENT_CLOSE_SWEEP);
    }

    #[test]
    fn abandoned_retired_spawning_attempt() {
        let r = end_reason("abandoned", None, None, Some("retired_spawning_attempt"), false, false);
        assert_eq!(r.value, code::ABANDONED_RETIRED_SPAWNING_ATTEMPT);
    }

    #[test]
    fn abandoned_deferred() {
        let r = end_reason("abandoned", None, None, Some("deferred"), false, false);
        assert_eq!(r.value, code::ABANDONED_DEFERRED);
    }

    #[test]
    fn abandoned_review_reservation_released() {
        let r = end_reason(
            "abandoned",
            None,
            None,
            Some("review_reservation_released"),
            false,
            false,
        );
        assert_eq!(r.value, code::ABANDONED_REVIEW_RESERVATION_RELEASED);
    }

    #[test]
    fn abandoned_review_batch_reaped() {
        let r = end_reason("abandoned", None, None, Some("review_batch_reaped"), false, false);
        assert_eq!(r.value, code::ABANDONED_REVIEW_BATCH_REAPED);
    }

    #[test]
    fn abandoned_review_batch_pr_ended() {
        let r = end_reason("abandoned", None, None, Some("review_batch_pr_ended"), false, false);
        assert_eq!(r.value, code::ABANDONED_REVIEW_BATCH_PR_ENDED);
    }

    #[test]
    fn abandoned_run_finished_abandoned() {
        let r = end_reason("abandoned", None, None, Some("run_finished_abandoned"), true, false);
        assert_eq!(r.value, code::ABANDONED_RUN_FINISHED_ABANDONED);
    }

    #[test]
    fn abandoned_other() {
        let r = end_reason("abandoned", None, None, Some("unattributed_write"), false, false);
        assert_eq!(r.value, code::ABANDONED_OTHER);
    }

    // ── non-terminal ─────────────────────────────────────────────────────

    #[test]
    fn non_terminal_statuses_keep_status() {
        assert_eq!(
            end_reason("running", None, None, None, true, false),
            EndReason::new("running", "Running")
        );
        assert_eq!(
            end_reason("waiting_human", None, None, None, true, false),
            EndReason::new("waiting_human", "Waiting for human")
        );
        assert_eq!(
            end_reason("active", None, None, None, true, false),
            EndReason::new("active", "Active")
        );
        assert_eq!(
            end_reason("", None, None, None, false, false),
            EndReason::new(crate::classify::NONE_VALUE, "(none)")
        );
    }
}
