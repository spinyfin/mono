//! Move a live run that a provider keeps refusing for a rate limit to another
//! provider.
//!
//! The rule is [`boss_provider_stall`]'s and the choice of provider is the work
//! database's. This module feeds them what the sweep sees and, when a move is
//! due, saves the run's work before the ordinary provider-limit requeue ends it.

use boss_provider_stall::Refusal;
use boss_provider_stall::flags::PROVIDER_STALL_MOVE;

use super::*;
use crate::driver::{ProviderLimitKind, ProviderLimitSignal};
use crate::execution_bookmark_recovery::{RECOVERY_FAILED, report_failure};
use crate::workspace_lease_release::DbPreservation;

/// How long to wait between in-place nudges when a stalled run's work cannot be saved.
const SAVE_FAILED_NUDGE_INTERVAL_SECS: i64 = 5 * 60;

/// Metadata key recording the last in-place nudge after a failed save.
fn save_failed_nudge_key(execution_id: &str) -> String {
    format!("provider_stall_save_failed_nudge.{execution_id}")
}

/// What [`move_if_due`] did with a refused run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stall {
    /// No move is due or possible; the ordinary recovery handling applies.
    Stay,
    /// The run was handed to the provider-limit requeue.
    Moved,
    /// A move is due, but the run's work could not be saved, so it is kept.
    SaveFailed,
}

fn enabled(cx: &RecoveryContext<'_>) -> bool {
    cx.nudger.feature_enabled(PROVIDER_STALL_MOVE.name)
}

/// Record that `driver` refused this run.
pub(super) fn observe(
    cx: &RecoveryContext<'_>,
    state: &LiveWorkerState,
    driver: &str,
    signal: &ProviderLimitSignal,
    now: i64,
) {
    if signal.kind != ProviderLimitKind::RateLimit || !enabled(cx) {
        return;
    }
    let refusal = Refusal {
        driver,
        tool_ended_at: state.last_tool_ended_at.as_deref(),
        retry_after_secs: signal.wait_secs(now),
        now,
    };
    if let Err(error) = cx.work_db.observe_provider_refusal(&state.run_id, refusal) {
        tracing::warn!(execution_id = state.run_id, %error, "could not record provider refusal");
    }
}

/// Update the run's stall from its latest completed tool call. `answered` says
/// the provider has since answered, so the run is no longer waiting on it.
pub(super) fn settle(cx: &RecoveryContext<'_>, state: &LiveWorkerState, answered: bool) {
    if let Err(error) = cx
        .work_db
        .settle_provider_stall(&state.run_id, state.last_tool_ended_at.as_deref(), answered)
    {
        tracing::warn!(execution_id = state.run_id, %error, "could not settle provider stall");
    }
}

/// Whether the run currently has a persisted stall waiting on its provider.
pub(super) fn waiting_stall(cx: &RecoveryContext<'_>, execution_id: &str) -> bool {
    enabled(cx)
        && cx
            .work_db
            .provider_stall(execution_id)
            .ok()
            .flatten()
            .is_some_and(|record| record.waiting)
}

/// Whether a rate-limit stall is recorded for this run and another provider can
/// take it once the stall comes due.
pub(super) fn move_pending(
    cx: &RecoveryContext<'_>,
    execution_id: &str,
    driver: &str,
    signal: &ProviderLimitSignal,
    now: i64,
) -> bool {
    if signal.kind != ProviderLimitKind::RateLimit || !enabled(cx) {
        return false;
    }
    matches!(cx.work_db.provider_stall(execution_id), Ok(Some(_)))
        && cx
            .work_db
            .provider_move_available(execution_id, driver, signal.wait_secs(now), now)
            .unwrap_or(false)
}

/// Keep a non-Kiro run whose work could not be saved moving once the provider
/// limit lifts, by nudging in place at a bounded interval without ending it.
pub(super) async fn nudge_after_save_failed(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    state: &LiveWorkerState,
    driver: &str,
    error_text: &str,
    now: i64,
    outcome: &mut TransientRecoveryOutcome,
) {
    if !can_nudge(cx.live_states, state) {
        return;
    }
    let key = save_failed_nudge_key(&execution.id);
    let last_nudge = cx
        .work_db
        .get_metadata(&key)
        .ok()
        .flatten()
        .and_then(|raw| raw.parse::<i64>().ok());
    if last_nudge.is_some_and(|at| now.saturating_sub(at) < SAVE_FAILED_NUDGE_INTERVAL_SECS) {
        return;
    }
    let clipped = clip(error_text, ERROR_CLIP_BYTES);
    let msg = format!(
        "Your previous turn ended on a {driver} rate limit, and your work could not be saved to move \
         providers. Please retry the last step.\n\nError: {clipped}\n"
    );
    if let Err(error) = cx.work_db.set_metadata(&key, &now.to_string()) {
        tracing::warn!(execution_id = execution.id, %error, "could not record save-failed nudge time");
    }
    match cx.nudger.nudge_worker(&execution.id, msg).await {
        Ok(()) => {
            outcome.nudged += 1;
            tracing::info!(
                execution_id = execution.id,
                driver,
                "stalled run could not be saved; nudged in place instead of ending it"
            );
        }
        Err(nudge_err) => {
            tracing::warn!(
                execution_id = execution.id,
                driver,
                nudge_err,
                "stalled run could not be saved and in-place nudge failed; keeping the run"
            );
        }
    }
}

fn due(cx: &RecoveryContext<'_>, execution_id: &str, now: i64) -> anyhow::Result<bool> {
    Ok(cx
        .work_db
        .provider_stall(execution_id)?
        .is_some_and(|record| record.waiting && record.due(now)))
}

pub(super) struct RefusedRun<'a> {
    pub driver: &'a str,
    pub signal: &'a ProviderLimitSignal,
    pub already_observed: bool,
}

/// End a run whose stall is due and requeue it on another provider, keeping its
/// work. Pinned work, and work no other provider can take, is left alone.
pub(super) async fn move_if_due(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    state: &LiveWorkerState,
    refusal: RefusedRun<'_>,
    now: i64,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) -> Stall {
    let RefusedRun {
        driver,
        signal,
        already_observed,
    } = refusal;
    // A running tool call is progress that has not been reported yet.
    if signal.kind != ProviderLimitKind::RateLimit || state.current_tool.is_some() || !enabled(cx) {
        return Stall::Stay;
    }
    let movable = due(cx, &execution.id, now).and_then(|due| {
        Ok(due
            && cx
                .work_db
                .provider_move_available(&execution.id, driver, signal.wait_secs(now), now)?)
    });
    match movable {
        Ok(true) => {}
        Ok(false) => return Stall::Stay,
        Err(error) => {
            tracing::warn!(execution_id = execution.id, %error, "could not evaluate a provider move");
            return Stall::Stay;
        }
    }
    if let Err(error) = save_work(cx, execution).await {
        report_failure(
            cx.work_db,
            execution,
            &format!(
                "the run is stalled on a {driver} rate limit and is due to move to another provider, \
                 but its work could not be saved, so it was not ended: {error:#}"
            ),
        );
        return Stall::SaveFailed;
    }
    if let Err(error) = cx
        .work_db
        .resolve_attention_kind_for_execution(&execution.id, RECOVERY_FAILED)
    {
        tracing::warn!(execution_id = execution.id, %error, "could not resolve recovery attention");
    }
    tracing::info!(
        execution_id = execution.id,
        work_item_id = %execution.work_item_id,
        driver,
        "moving a run stalled on a provider rate limit to another provider"
    );
    if already_observed {
        provider_requeue::requeue_already_observed(cx, execution, driver, signal, now, outcome, occupancy).await;
    } else {
        provider_requeue::requeue(cx, execution, driver, signal, now, outcome, occupancy).await;
    }
    Stall::Moved
}

/// Record the run's committed and uncommitted changes as its execution bookmark
/// while the worker is still alive.
async fn save_work(cx: &RecoveryContext<'_>, execution: &WorkExecution) -> anyhow::Result<()> {
    let host_id = cx
        .work_db
        .execution_host_id(&execution.id)?
        .filter(|host| host != "local");
    let adapter = match host_id.as_deref() {
        Some(host_id) => Some(crate::host_adapter::resolve_host_adapter(cx.work_db, cx.host_adapters, host_id).await?),
        None => None,
    };
    let saved = DbPreservation::new(cx.work_db, adapter.as_deref())
        .preserve_live_confirmed(execution)
        .await?;
    anyhow::ensure!(saved, "the saved work needs inspection");
    Ok(())
}
