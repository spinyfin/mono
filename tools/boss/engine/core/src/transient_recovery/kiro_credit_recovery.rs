//! Observe Kiro turn failures and continue the same session after backoff.

mod network;
mod throttle;

pub(super) enum RecoveryResult {
    Unhandled,
    Handled,
    RetryableFailure(String),
}

use super::*;
use crate::driver::kiro::credit_rate_limit::is_credit_rate_limit;
use crate::driver::kiro::retry_log::{self, RetryEvidence};
use crate::driver::kiro::turn_failure::{
    NETWORK_MESSAGE, from_pane, is_network_failure, is_recoverable, pane_is_busy, pane_observation,
};
use crate::driver::{ProviderLimitKind, ProviderLimitSignal};
use boss_engine_storage_values::attention_kinds::{
    KIRO_CREDIT_RECOVERY_ATTENTION_KIND, KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const BACKOFF_SECS: i64 = 5 * 60;
const RESUME_GRACE_SECS: i64 = 60;
/// Longer than [`super::DEFAULT_INTERVAL`] so a regular sweep is not always due.
const IO_THROTTLE_SECS: i64 = 5 * 60;
const IO_THROTTLE_CAP: usize = 128;

/// Per-execution log and pane-capture timestamps owned by the sweep loop.
#[derive(Debug, Default)]
pub struct CreditRecoveryThrottle {
    capture: BTreeMap<String, i64>,
    log: BTreeMap<String, i64>,
    observations: BTreeMap<String, Value>,
}

/// Persist before delivery so restart never repeatedly injects the same retry.
#[derive(Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
struct Recovery {
    evidence: String,
    identity: String,
    retry_at: i64,
    resume_at: Option<i64>,
    progress: String,
    recovered: bool,
    #[serde(default)]
    requeue_at: Option<i64>,
    #[serde(default)]
    latest_failure_at: Option<String>,
    #[serde(default)]
    evidence_disappeared: bool,
    #[serde(default)]
    #[builder(default)]
    network_attempts: u32,
    #[serde(default)]
    network_turn: Option<String>,
    #[serde(default)]
    #[builder(default)]
    network_escalated: bool,
    #[serde(default)]
    delivery_error: Option<String>,
    #[serde(default)]
    #[builder(default)]
    credit_attempts: u32,
    #[serde(default)]
    #[builder(default)]
    credit_escalated: bool,
    /// In-place resumes sent after structured throttle turn ends, carried
    /// across later throttles of the same execution.
    #[serde(default)]
    #[builder(default)]
    throttle_resumes: u32,
    /// Latest non-`turn_start` progress line seen when the refusal was recorded.
    /// A bare `turn_start` does not prove the provider answered.
    #[serde(default)]
    #[builder(default)]
    answer_progress: String,
}

fn progress(lines: &[Value]) -> String {
    lines
        .iter()
        .rev()
        .find(|line| {
            line["isApiErrorMessage"] != true
                && (matches!(line["type"].as_str(), Some("assistant" | "tool_result"))
                    || line["subtype"] == "turn_start")
        })
        .map(Value::to_string)
        .unwrap_or_default()
}

fn answered_progress(lines: &[Value]) -> String {
    lines
        .iter()
        .rev()
        .find(|line| {
            line["isApiErrorMessage"] != true && matches!(line["type"].as_str(), Some("assistant" | "tool_result"))
        })
        .map(Value::to_string)
        .unwrap_or_default()
}

pub(super) async fn recover(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    state: &LiveWorkerState,
    now: i64,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) -> anyhow::Result<RecoveryResult> {
    let Some(driver) = crate::driver_transcript::driver_for_spawned_execution(cx.work_db, &execution.id) else {
        return Ok(RecoveryResult::Unhandled);
    };
    if driver.descriptor().name != "kiro" {
        return Ok(RecoveryResult::Unhandled);
    }
    let inspection = match cx.work_db.latest_transcript_path(&execution.id)? {
        Some(path) => inspect_normalized_transcript_tail(cx.work_db, &execution.id, &path).await,
        None => NormalizedTranscriptInspection {
            lines: vec![],
            trailing_error: None,
            driver: Some(driver.clone()),
        },
    };
    let watermark = progress(&inspection.lines);
    let answer_watermark = answered_progress(&inspection.lines);
    let key = format!("kiro_credit_recovery.{}", execution.id);
    let mut recovery: Option<Recovery> = match cx.work_db.get_metadata(&key)? {
        Some(raw) => match serde_json::from_str(&raw) {
            Ok(recovery) => Some(recovery),
            Err(error) => {
                tracing::warn!(execution_id = execution.id, %error, "discarding corrupt Kiro recovery state");
                cx.work_db.delete_metadata(&key)?;
                None
            }
        },
        None => None,
    };
    // Structured, flagged provider errors take precedence. Pane matching is
    // only a fallback when the native tail supplies no error at all.
    // Recovered records must not keep forcing pane captures or metadata writes.
    let verified = cx.nudger.verified_kiro_resume_enabled();
    if !verified
        && recovery
            .as_ref()
            .is_some_and(|previous| previous.identity.starts_with("kiro-network-turn:"))
    {
        cx.work_db.delete_metadata(&key)?;
        tracing::info!(
            execution_id = execution.id,
            "Kiro structured network recovery disabled; retiring pending retry"
        );
        recovery = None;
    }
    let network_pending = recovery
        .as_ref()
        .is_some_and(|previous| structured_network_failure(verified, &previous.evidence) && !previous.recovered);
    let retry = {
        let mut throttle = cx.throttle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        retry_look(&execution.id, &inspection.lines, recovery.as_ref(), now, &mut throttle)
    };
    // A structured throttle turn end is definitive; no pane text is needed.
    let throttled = throttle::observe(&inspection.lines);
    let network = verified
        .then(|| crate::driver::kiro::error_turn::network_failure(&inspection.lines))
        .flatten();
    let display = inspection.lines.iter().rev().find(|line| line["key"] == "displayError");
    let decision = serde_json::json!({
        "verified_resume": verified,
        "transcript_available": !inspection.lines.is_empty(),
        "error_type": display.map(|line| &line["value"]["errorType"]),
        "retry_error_type": display.map(|line| &line["value"]["retryErrorType"]),
        "structured_throttle": throttled.is_some(),
        "structured_network": network.is_some(),
        "trailing_error": inspection.trailing_error.is_some(),
        "pending_retry_at": recovery.as_ref().filter(|r| !r.recovered).map(|r| r.retry_at),
    });
    {
        let mut throttle = cx.throttle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if throttle.observations.get(&execution.id) != Some(&decision) {
            tracing::info!(execution_id = execution.id, %decision, "Kiro turn recovery decision");
            if throttle.observations.len() >= IO_THROTTLE_CAP && !throttle.observations.contains_key(&execution.id) {
                throttle.observations.pop_first();
            }
            throttle.observations.insert(execution.id.clone(), decision);
        }
    }
    let mut pane_absent = false;
    let mut pane_busy = false;
    let evidence = match retry {
        _ if throttled.is_some() => throttled
            .as_ref()
            .map(|turn| (turn.evidence(), turn.identity(), turn.at.clone().unwrap_or_default())),
        _ if network.is_some() => network.map(|(message, identity)| (message, identity, String::new())),
        RetryLook::Hit(hit) => Some((hit.evidence, hit.identity, hit.latest_failure_at)),
        RetryLook::Skipped
            if !should_inspect(state.activity) && !network_pending && inspection.trailing_error.is_none() =>
        {
            None
        }
        RetryLook::Miss | RetryLook::Skipped => match inspection.trailing_error.as_deref() {
            Some(error) if recoverable_structured_error(verified, error) => {
                let idle = should_inspect(state.activity)
                    || cx
                        .nudger
                        .capture_worker(&execution.id)
                        .await
                        .ok()
                        .and_then(|text| from_pane(&text))
                        .is_some();
                if !idle && recovery.is_none() {
                    return Ok(RecoveryResult::Unhandled);
                }
                let identity = inspection
                    .lines
                    .iter()
                    .rev()
                    .find(|line| line["isApiErrorMessage"] == true)
                    .map(Value::to_string)
                    .unwrap_or_else(|| error.to_owned());
                Some((error.to_owned(), identity, String::new()))
            }
            Some(_) => None,
            None if !network_pending
                && !should_inspect(state.activity)
                && !pane_capture_due(cx.throttle, &execution.id, now) =>
            {
                None
            }
            None => match cx.nudger.capture_worker(&execution.id).await.ok() {
                Some(text) => {
                    note_pane_capture(cx.throttle, &execution.id, now);
                    pane_busy = pane_is_busy(&text);
                    let observation = if cx.nudger.verified_kiro_resume_enabled() {
                        pane_observation(&text)
                    } else {
                        crate::driver::kiro::turn_failure::legacy_pane_observation(&text)
                    };
                    pane_absent = observation.is_none();
                    observation.map(|(text, pane_identity)| {
                        let identity = if is_network_failure(&text) {
                            format!(
                                "{pane_identity}:{}",
                                inspection
                                    .lines
                                    .iter()
                                    .rev()
                                    .find(|line| line["subtype"] == "turn_start")
                                    .map(Value::to_string)
                                    .unwrap_or_default()
                            )
                        } else {
                            text.clone()
                        };
                        (text, identity, String::new())
                    })
                }
                None => None,
            },
        },
    };
    if pane_absent
        && let Some(previous) = recovery.as_mut()
        && !previous.evidence_disappeared
    {
        previous.evidence_disappeared = true;
        cx.work_db.set_metadata(&key, &serde_json::to_string(previous)?)?;
    }
    if evidence
        .as_ref()
        .is_some_and(|(message, _, _)| structured_network_failure(verified, message))
        || (evidence.is_none() && network_pending)
    {
        return network::recover(
            cx,
            execution,
            &inspection,
            network::Observation {
                evidence: evidence.map(|(message, identity, _)| (message, identity)),
                pane_busy,
            },
            recovery,
            now,
            outcome,
        )
        .await;
    }
    let same_identity = |previous: &Recovery, message: &str, identity: &str| {
        identity == previous.identity
            || (inspection.trailing_error.is_none()
                && !identity.starts_with("kiro-retry-turn:")
                && !throttle::is_identity(identity)
                && message == previous.evidence)
    };
    if let Some(previous) = recovery.as_mut()
        && !previous.recovered
        && !watermark.is_empty()
        && previous.progress != watermark
        && inspection.trailing_error.is_none()
        && evidence
            .as_ref()
            .is_none_or(|(message, identity, _)| same_identity(previous, message, identity))
    {
        previous.recovered = true;
        previous.progress = watermark.clone();
        resolve_recovery_attention(cx, &execution.id, previous);
        cx.work_db.set_metadata(&key, &serde_json::to_string(previous)?)?;
        if let Err(error) = cx.work_db.clear_live_provider_refusal("kiro", &execution.id) {
            tracing::warn!(execution_id = execution.id, %error, "could not clear Kiro live refusal after self-recovery");
        }
    }
    if let Some((evidence, identity, latest_failure_at)) = evidence
        && recovery.as_ref().is_none_or(|previous| {
            !same_identity(previous, &evidence, &identity)
                || (previous.recovered
                    && (previous.progress != watermark
                        || previous.evidence_disappeared
                        || (!latest_failure_at.is_empty()
                            && previous
                                .latest_failure_at
                                .as_deref()
                                .is_none_or(|at| latest_failure_at.as_str() > at))))
        })
    {
        let signal = match throttled.as_ref().filter(|turn| turn.identity() == identity) {
            Some(turn) => turn.provider_limit(now),
            None => classified_limit(driver.as_ref(), &evidence, now),
        };
        let retry_at = signal
            .reset_epoch_s
            .or_else(|| {
                signal
                    .retry_after_secs
                    .and_then(|secs| i64::try_from(secs).ok())
                    .map(|secs| now.saturating_add(secs))
            })
            .unwrap_or(now + BACKOFF_SECS)
            .max(now + 1);
        // Record the live refusal for in-place resume backoff. Allocation no
        // longer excludes Kiro for a credit-rate hold; the adaptive cap is
        // applied from this signal instead. The credit balance probe cannot
        // erase an observed live refusal.
        cx.work_db.record_live_provider_refusal(
            "kiro",
            &execution.id,
            &signal.provider_message,
            retry_at,
            now,
            true,
        )?;
        // Every refusal on this path is waited out in place, including the reason
        // codes the driver otherwise classifies as quota.
        let refused = ProviderLimitSignal {
            kind: ProviderLimitKind::RateLimit,
            ..signal.clone()
        };
        provider_stall_move::observe(cx, state, "kiro", &refused, now);
        tracing::info!(
            execution_id = execution.id,
            retry_at,
            evidence = signal.provider_message,
            "Kiro live credit-rate refusal: adaptive cap applied; worker waits before in-place resume"
        );
        if let Some(previous) = recovery.as_mut() {
            resolve_recovery_attention(cx, &execution.id, previous);
        }
        let throttle_resumes = recovery.as_ref().map_or(0, |previous| previous.throttle_resumes);
        if throttle::is_identity(&identity) {
            throttle::audit_hold(cx, execution, &signal.provider_message, retry_at, throttle_resumes, now);
        }
        recovery = Some(
            Recovery::builder()
                .throttle_resumes(throttle_resumes)
                .evidence(evidence)
                .identity(identity)
                .retry_at(retry_at)
                .progress(watermark.clone())
                .answer_progress(answer_watermark.clone())
                .recovered(false)
                .evidence_disappeared(false)
                .maybe_latest_failure_at((!latest_failure_at.is_empty()).then_some(latest_failure_at))
                .build(),
        );
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
    }
    let Some(mut recovery) = recovery else {
        return Ok(RecoveryResult::Unhandled);
    };
    if recovery.recovered {
        let answered = !answer_watermark.is_empty() && answer_watermark != recovery.answer_progress;
        provider_stall_move::settle(cx, state, answered);
        // A bare turn_start marks the recovery record recovered without proving
        // the provider answered. Keep evaluating the persisted stall deadline.
        if !answered && provider_stall_move::waiting_stall(cx, &execution.id) {
            let signal = ProviderLimitSignal {
                kind: ProviderLimitKind::RateLimit,
                provider_message: recovery.evidence.clone(),
                reset_epoch_s: (recovery.retry_at > now).then_some(recovery.retry_at),
                retry_after_secs: None,
            };
            let stall = provider_stall_move::move_if_due(
                cx,
                execution,
                state,
                provider_stall_move::RefusedRun {
                    driver: "kiro",
                    signal: &signal,
                    already_observed: true,
                },
                now,
                outcome,
                occupancy,
            )
            .await;
            if stall == provider_stall_move::Stall::Moved {
                if cx.work_db.get_execution(&execution.id)?.status.is_terminal() {
                    cx.work_db.delete_metadata(&key)?;
                }
                return Ok(RecoveryResult::Handled);
            }
        }
        // Keep the observation while this execution is live so stale pane
        // history cannot arm it again; settlement/teardown deletes the key.
        return Ok(
            if inspection.trailing_error.as_deref().is_none_or(is_credit_rate_limit) {
                RecoveryResult::Handled
            } else {
                RecoveryResult::Unhandled
            },
        );
    }
    let in_flight = recovery
        .resume_at
        .is_some_and(|started| now < started + RESUME_GRACE_SECS);
    // A run stalled past the limit leaves Kiro instead of being resumed again.
    let mut save_failed = false;
    if !in_flight {
        let signal = ProviderLimitSignal {
            kind: ProviderLimitKind::RateLimit,
            provider_message: recovery.evidence.clone(),
            reset_epoch_s: (recovery.retry_at > now).then_some(recovery.retry_at),
            retry_after_secs: None,
        };
        let stall = provider_stall_move::move_if_due(
            cx,
            execution,
            state,
            provider_stall_move::RefusedRun {
                driver: "kiro",
                signal: &signal,
                already_observed: true,
            },
            now,
            outcome,
            occupancy,
        )
        .await;
        match stall {
            provider_stall_move::Stall::Moved => {
                if cx.work_db.get_execution(&execution.id)?.status.is_terminal() {
                    cx.work_db.delete_metadata(&key)?;
                }
                return Ok(RecoveryResult::Handled);
            }
            provider_stall_move::Stall::SaveFailed => {
                save_failed = true;
            }
            provider_stall_move::Stall::Stay => {}
        }
    }
    if !in_flight && let Err(error) = cx.nudger.settle_failed_turn_worker(&execution.id).await {
        tracing::warn!(
            execution_id = execution.id,
            %error,
            "Kiro credit recovery cleanup remains unconfirmed; retrying before the next backoff"
        );
        recovery.delivery_error = Some(format!("Retry text cleanup remains unconfirmed: {error}"));
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
        if now < recovery.retry_at {
            return Ok(RecoveryResult::Handled);
        }
    }
    if now < recovery.retry_at {
        throttle::show_wait(cx, state, recovery.retry_at).await;
        return Ok(RecoveryResult::Handled);
    }
    if recovery.resume_at.is_none()
        && recovery.identity.starts_with("kiro-retry-turn:")
        && recovery.credit_attempts == 0
        && !recovery.credit_escalated
        && !retry_loop_still_live(&execution.id, &inspection.lines, &recovery)
    {
        recovery.recovered = true;
        recovery.progress = watermark;
        resolve_recovery_attention(cx, &execution.id, &mut recovery);
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
        if let Err(error) = cx.work_db.clear_live_provider_refusal("kiro", &execution.id) {
            tracing::warn!(execution_id = execution.id, %error, "could not clear Kiro live refusal after silent retry recovered");
        }
        tracing::info!(
            execution_id = execution.id,
            "Kiro silent retry loop ended before the deadline; skipping reap"
        );
        return Ok(RecoveryResult::Handled);
    }
    if in_flight {
        return Ok(RecoveryResult::Handled);
    }
    if recovery.resume_at.is_none() {
        if cx.nudger.verified_kiro_resume_enabled() && recovery.credit_attempts >= cx.policy.max_attempts() {
            let last = recovery
                .delivery_error
                .clone()
                .unwrap_or_else(|| "in-place credit resume retries exhausted".into());
            return hold_resumable_credit_failure(cx, execution, &key, recovery, now, &last, outcome).await;
        }
        if throttle::is_identity(&recovery.identity) {
            if save_failed && recovery.throttle_resumes >= throttle::MAX_IN_PLACE_RESUMES {
                return Ok(RecoveryResult::Handled);
            }
            match throttle::resume(cx, execution, state, &mut recovery, now, outcome).await? {
                throttle::Resume::Sent => return Ok(RecoveryResult::Handled),
                throttle::Resume::Held(error) => {
                    return hold_resumable_credit_failure(cx, execution, &key, recovery, now, &error, outcome).await;
                }
                throttle::Resume::Escalate(_) if save_failed => return Ok(RecoveryResult::Handled),
                throttle::Resume::Escalate(evidence) => return Ok(RecoveryResult::RetryableFailure(evidence)),
                throttle::Resume::Failed if save_failed => return Ok(RecoveryResult::Handled),
                throttle::Resume::Failed => {}
            }
        } else {
            recovery.resume_at = Some(now);
            cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
            let interrupted = if recovery.identity.starts_with("kiro-retry-turn:")
                && retry_log::open_turn(&inspection.lines)
            {
                match cx.nudger.interrupt_credit_worker(&execution.id).await {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(execution_id = execution.id, %error, "Kiro silent retry interrupt failed; trying in-place resume");
                        false
                    }
                }
            } else {
                false
            };
            match cx.nudger.resume_failed_turn_worker(&execution.id,
            "The Kiro credit-rate backoff has elapsed. Continue your unfinished task in this session, retrying the interrupted step.".into(), interrupted).await {
            Ok(()) => {
                outcome.nudged += 1;
                tracing::info!(execution_id = execution.id, "Kiro credit-rate backoff elapsed; resume sent in place");
                return Ok(RecoveryResult::Handled);
            }
            Err(error) => {
                if cx.nudger.verified_kiro_resume_enabled() && !error.is_worker_lost() {
                    return hold_resumable_credit_failure(cx, execution, &key, recovery, now, error.message(), outcome)
                        .await;
                }
                if save_failed {
                    tracing::warn!(
                        execution_id = execution.id,
                        %error,
                        "Kiro in-place resume failed, but work could not be saved; keeping the run"
                    );
                    return Ok(RecoveryResult::Handled);
                }
                tracing::warn!(execution_id = execution.id, %error, "Kiro in-place resume failed; requeueing provider limit");
            }
        }
        }
    }
    if save_failed {
        return Ok(RecoveryResult::Handled);
    }
    if recovery.requeue_at.is_none() {
        recovery.requeue_at = Some(now);
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
        cx.work_db.record_live_provider_refusal(
            "kiro",
            &execution.id,
            &recovery.evidence,
            now + BACKOFF_SECS,
            now,
            false,
        )?;
    }
    let signal = ProviderLimitSignal {
        kind: ProviderLimitKind::RateLimit,
        provider_message: recovery.evidence,
        reset_epoch_s: recovery.requeue_at.map(|started| started + BACKOFF_SECS),
        retry_after_secs: None,
    };
    super::provider_requeue::requeue_already_observed(cx, execution, "kiro", &signal, now, outcome, occupancy).await;
    if cx.work_db.get_execution(&execution.id)?.status.is_terminal() {
        cx.work_db.delete_metadata(&key)?;
    }
    Ok(RecoveryResult::Handled)
}

async fn hold_resumable_credit_failure(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    key: &str,
    mut recovery: Recovery,
    now: i64,
    error: &str,
    outcome: &mut TransientRecoveryOutcome,
) -> anyhow::Result<RecoveryResult> {
    recovery.resume_at = None;
    recovery.delivery_error = Some(error.to_owned());
    match cx.policy.decide(ErrorClass::Transient, recovery.credit_attempts) {
        RecoveryDecision::Resume { attempt, backoff } => {
            recovery.credit_attempts = attempt;
            recovery.retry_at = now + backoff.as_secs() as i64;
            cx.work_db.set_metadata(key, &serde_json::to_string(&recovery)?)?;
            tracing::warn!(
                execution_id = execution.id,
                attempt,
                retry_at = recovery.retry_at,
                error,
                "Kiro in-place credit resume refused; keeping the worker for a bounded retry"
            );
        }
        RecoveryDecision::Escalate { .. } => {
            if !recovery.credit_escalated {
                cx.work_db.upsert_execution_attention(
                    &execution.id,
                    KIRO_CREDIT_RECOVERY_ATTENTION_KIND,
                    "Kiro credit recovery needs inspection",
                    &format!(
                        "Kiro credit-rate recovery could not deliver a retry into the same session. Automatic retries have stopped; the same worker and workspace are preserved. Inspect its pane before continuing manually.\n\nLast credit error: {}\n\nLast delivery result: {error}",
                        recovery.evidence
                    ),
                )?;
                recovery.credit_escalated = true;
                outcome.escalated += 1;
            }
            cx.work_db.set_metadata(key, &serde_json::to_string(&recovery)?)?;
            tracing::warn!(
                execution_id = execution.id,
                error,
                "Kiro in-place credit resume exhausted; keeping the worker for inspection"
            );
        }
    }
    Ok(RecoveryResult::Handled)
}

fn resolve_recovery_attention(cx: &RecoveryContext<'_>, execution_id: &str, recovery: &mut Recovery) {
    if recovery.network_escalated {
        if let Err(error) = cx
            .work_db
            .resolve_attention_kind_for_execution(execution_id, KIRO_NETWORK_RECOVERY_ATTENTION_KIND)
        {
            tracing::warn!(execution_id, %error, "could not resolve Kiro network recovery attention");
        }
        recovery.network_escalated = false;
    }
    if recovery.credit_escalated {
        if let Err(error) = cx
            .work_db
            .resolve_attention_kind_for_execution(execution_id, KIRO_CREDIT_RECOVERY_ATTENTION_KIND)
        {
            tracing::warn!(execution_id, %error, "could not resolve Kiro credit recovery attention");
        }
        recovery.credit_escalated = false;
    }
}

enum RetryLook {
    Hit(RetryEvidence),
    Miss,
    Skipped,
}

fn retry_look(
    execution_id: &str,
    lines: &[Value],
    recovery: Option<&Recovery>,
    now: i64,
    throttle: &mut CreditRecoveryThrottle,
) -> RetryLook {
    if !retry_log::open_turn(lines) {
        return RetryLook::Miss;
    }
    let deadline = recovery.is_some_and(|previous| {
        !previous.recovered && now >= previous.retry_at && previous.identity.starts_with("kiro-retry-turn:")
    });
    if !deadline && !throttle.log_due(execution_id, now) {
        return RetryLook::Skipped;
    }
    retry_log::for_run(execution_id, lines)
        .map(RetryLook::Hit)
        .unwrap_or(RetryLook::Miss)
}

fn structured_network_failure(verified: bool, text: &str) -> bool {
    if verified {
        is_network_failure(text)
    } else {
        text.contains(NETWORK_MESSAGE)
    }
}

fn recoverable_structured_error(verified: bool, text: &str) -> bool {
    if verified {
        is_recoverable(text)
    } else {
        text.contains(NETWORK_MESSAGE) || is_credit_rate_limit(text)
    }
}

fn retry_loop_still_live(execution_id: &str, lines: &[Value], recovery: &Recovery) -> bool {
    let Some(current) = retry_log::for_run(execution_id, lines) else {
        return false;
    };
    match recovery.latest_failure_at.as_deref().filter(|at| !at.is_empty()) {
        Some(detected) => current.latest_failure_at.as_str() > detected,
        None => true,
    }
}

fn pane_capture_due(throttle: &std::sync::Mutex<CreditRecoveryThrottle>, id: &str, now: i64) -> bool {
    let mut throttle = throttle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    throttle.capture_due(id, now)
}

fn note_pane_capture(throttle: &std::sync::Mutex<CreditRecoveryThrottle>, id: &str, now: i64) {
    let mut throttle = throttle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    throttle.note_capture(id, now);
}

fn classified_limit(driver: &dyn crate::driver::AgentDriver, evidence: &str, now: i64) -> ProviderLimitSignal {
    driver.extract_provider_limit(evidence, now).unwrap_or_else(|| {
        tracing::warn!(
            evidence,
            "Kiro credit-rate evidence was not classified; using default backoff"
        );
        ProviderLimitSignal {
            kind: ProviderLimitKind::RateLimit,
            provider_message: evidence.to_owned(),
            reset_epoch_s: Some(now + BACKOFF_SECS),
            retry_after_secs: Some(BACKOFF_SECS as u64),
        }
    })
}

impl CreditRecoveryThrottle {
    fn stamp(map: &mut BTreeMap<String, i64>, id: &str, now: i64) {
        if map.len() >= IO_THROTTLE_CAP
            && !map.contains_key(id)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, timestamp)| *timestamp)
                .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
        map.insert(id.to_owned(), now);
    }

    fn due(map: &mut BTreeMap<String, i64>, id: &str, now: i64) -> bool {
        if map.get(id).is_some_and(|previous| now < previous + IO_THROTTLE_SECS) {
            return false;
        }
        Self::stamp(map, id, now);
        true
    }

    fn capture_due(&mut self, id: &str, now: i64) -> bool {
        Self::due(&mut self.capture, id, now)
    }

    fn log_due(&mut self, id: &str, now: i64) -> bool {
        Self::due(&mut self.log, id, now)
    }

    fn note_capture(&mut self, id: &str, now: i64) {
        Self::stamp(&mut self.capture, id, now);
    }
}

#[cfg(test)]
#[path = "tests/credit_recovery_helpers.rs"]
mod helper_tests;
