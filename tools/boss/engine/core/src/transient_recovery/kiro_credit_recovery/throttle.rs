//! Kiro turns that ended on a structured throttle refusal.
//!
//! Kiro records the refusal as `displayError` (`errorType: ClientThrottleError`,
//! `retryErrorType: THROTTLING`) and ends the turn with `stopReason: error`.
//! It then leaves an empty `user` record that never starts a turn, which
//! wedges ordinary input admission and interruption. The shared credit-rate
//! hold applies; this module adds the card status, the audit trail, and an
//! in-place resume that releases that placeholder rather than interrupting.

use super::*;
use crate::driver::kiro::throttle_turn::{self, ThrottledTurn};
use crate::feature_flags::KIRO_THROTTLE_TURN_RECOVERY_FLAG;

/// In-place resumes per execution before the bounded transient policy (which
/// relaunches on preserved work and escalates once its own budget is spent)
/// takes over.
pub(super) const MAX_IN_PLACE_RESUMES: u32 = 3;

const RESUME_PROMPT: &str = "Kiro throttled the previous turn and its rate-limit window has elapsed. \
     Continue your unfinished task in this session, retrying the interrupted step.";

pub(super) enum Resume {
    Sent,
    /// Delivery failed; the caller requeues on preserved work.
    Failed,
    /// Throttled repeatedly; hand the evidence to the bounded transient policy.
    Escalate(String),
}

fn enabled(cx: &RecoveryContext<'_>) -> bool {
    cx.nudger.feature_enabled(KIRO_THROTTLE_TURN_RECOVERY_FLAG)
}

/// Structured throttle evidence for the latest parent turn, when enabled.
pub(super) fn observe(cx: &RecoveryContext<'_>, lines: &[Value]) -> Option<ThrottledTurn> {
    enabled(cx).then(|| throttle_turn::from_transcript(lines)).flatten()
}

pub(super) fn is_identity(identity: &str) -> bool {
    identity.starts_with(throttle_turn::IDENTITY_PREFIX)
}

fn clock(epoch_s: i64) -> String {
    let iso = boss_engine_utils::iso8601::format_epoch_iso8601(epoch_s);
    // `YYYY-MM-DDTHH:MM:SSZ` -> `HH:MM UTC`.
    let time = iso.get(11..16).map(|time| format!("{time} UTC"));
    time.unwrap_or(iso)
}

async fn set_status(cx: &RecoveryContext<'_>, state: &LiveWorkerState, status: String) {
    if cx.live_states.set_recovery_status(state.slot_id, Some(status)) {
        cx.nudger.broadcast_live_states().await;
    }
}

/// Make the worker card say it is waiting on the provider, not working.
/// Re-applied each sweep so an engine restart restores it; the next hook
/// event from the resumed session clears it.
pub(super) async fn show_wait(cx: &RecoveryContext<'_>, state: &LiveWorkerState, retry_at: i64) {
    if enabled(cx) {
        set_status(
            cx,
            state,
            format!(
                "waiting on Kiro rate limit; resumes automatically after {}",
                clock(retry_at)
            ),
        )
        .await;
    }
}

fn audit(cx: &RecoveryContext<'_>, execution: &WorkExecution, now: i64, reason: &str) {
    crate::reconcile_audit::append_reconcile_audit_best_effort(cx.work_db, &execution.work_item_id, now, reason);
}

pub(super) fn audit_hold(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    evidence: &str,
    retry_at: i64,
    resumes: u32,
    now: i64,
) {
    audit(
        cx,
        execution,
        now,
        &format!(
            "Kiro throttled the worker's turn; holding Kiro dispatch until {} before in-place resume {}/{MAX_IN_PLACE_RESUMES}: {}",
            boss_engine_utils::iso8601::format_epoch_iso8601(retry_at),
            resumes + 1,
            clip(evidence, ERROR_CLIP_BYTES),
        ),
    );
}

/// Resume the same session once the throttle window has elapsed.
pub(super) async fn resume(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    state: &LiveWorkerState,
    recovery: &mut Recovery,
    now: i64,
    outcome: &mut TransientRecoveryOutcome,
) -> anyhow::Result<Resume> {
    let key = format!("kiro_credit_recovery.{}", execution.id);
    if recovery.throttle_resumes >= MAX_IN_PLACE_RESUMES {
        audit(
            cx,
            execution,
            now,
            &format!(
                "Kiro throttled the worker again after {MAX_IN_PLACE_RESUMES} in-place resumes; \
                 escalating to bounded transient recovery on preserved work"
            ),
        );
        tracing::warn!(
            execution_id = execution.id,
            resumes = recovery.throttle_resumes,
            "Kiro throttle recurred after the in-place resume budget; escalating"
        );
        return Ok(Resume::Escalate(recovery.evidence.clone()));
    }
    recovery.throttle_resumes += 1;
    recovery.resume_at = Some(now);
    // Persist before delivery so a restart never repeats or forgets the attempt.
    cx.work_db.set_metadata(&key, &serde_json::to_string(&*recovery)?)?;
    let attempt = recovery.throttle_resumes;
    match cx
        .nudger
        .resume_throttled_turn_worker(&execution.id, RESUME_PROMPT.into())
        .await
    {
        Ok(()) => {
            outcome.nudged += 1;
            set_status(
                cx,
                state,
                format!("resuming after Kiro rate limit (attempt {attempt}/{MAX_IN_PLACE_RESUMES})"),
            )
            .await;
            audit(
                cx,
                execution,
                now,
                &format!("Kiro throttle window elapsed; resumed in place ({attempt}/{MAX_IN_PLACE_RESUMES})"),
            );
            cx.dispatch_events
                .emit(
                    DispatchEvent::new(Stage::TransientRecoveryNudge, Outcome::Ok, &execution.id)
                        .with_work_item(&execution.work_item_id)
                        .with_details(serde_json::json!({
                            "class": "kiro_throttle",
                            "attempt": attempt,
                            "max_attempts": MAX_IN_PLACE_RESUMES,
                            "error": clip(&recovery.evidence, ERROR_CLIP_BYTES),
                        })),
                )
                .await;
            tracing::info!(
                execution_id = execution.id,
                attempt,
                "Kiro throttle window elapsed; resume sent in place"
            );
            Ok(Resume::Sent)
        }
        Err(error) => {
            audit(
                cx,
                execution,
                now,
                &format!("Kiro in-place resume after throttle failed ({error}); requeueing on preserved work"),
            );
            tracing::warn!(execution_id = execution.id, %error, "Kiro throttle resume failed; requeueing provider limit");
            Ok(Resume::Failed)
        }
    }
}
