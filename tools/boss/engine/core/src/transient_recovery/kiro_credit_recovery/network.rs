//! Bounded in-place retries for a corroborated Kiro network turn failure.

use super::*;
use boss_engine_storage_values::attention_kinds::KIRO_NETWORK_RECOVERY_ATTENTION_KIND;

pub(super) struct Observation {
    pub evidence: Option<(String, String)>,
    pub pane_busy: bool,
}

pub(super) async fn recover(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    inspection: &NormalizedTranscriptInspection,
    observation: Observation,
    recovery: Option<Recovery>,
    now: i64,
    outcome: &mut TransientRecoveryOutcome,
) -> anyhow::Result<RecoveryResult> {
    let Observation { evidence, pane_busy } = observation;
    let key = format!("kiro_credit_recovery.{}", execution.id);
    // Admission alone is not recovery: a new turn can immediately fail again.
    let progress = inspection
        .lines
        .iter()
        .rev()
        .find(|line| {
            line["isApiErrorMessage"] != true && matches!(line["type"].as_str(), Some("assistant" | "tool_result"))
        })
        .map(Value::to_string)
        .unwrap_or_default();
    let turn = inspection
        .lines
        .iter()
        .rev()
        .find(|line| line["subtype"] == "turn_start")
        .map(Value::to_string);
    let mut recovery = match recovery.filter(|previous| is_network_failure(&previous.evidence)) {
        Some(previous) => previous,
        None => {
            let Some((message, identity)) = evidence.as_ref() else {
                return Ok(RecoveryResult::Unhandled);
            };
            let RecoveryDecision::Resume { backoff, .. } = cx.policy.decide(ErrorClass::Transient, 0) else {
                return Ok(RecoveryResult::RetryableFailure(message.clone()));
            };
            tracing::info!(
                execution_id = execution.id,
                retry_at = now + backoff.as_secs() as i64,
                identity,
                "Kiro network error turn scheduled for in-place retry"
            );
            Recovery::builder()
                .evidence(message)
                .identity(identity)
                .retry_at(now + backoff.as_secs() as i64)
                .progress(&progress)
                .maybe_network_turn(turn.clone())
                .recovered(false)
                .evidence_disappeared(false)
                .build()
        }
    };
    if evidence.is_none() && inspection.trailing_error.is_some() {
        // A different structured failure belongs to normal driver classification.
        super::resolve_recovery_attention(cx, &execution.id, &mut recovery);
        cx.work_db.delete_metadata(&key)?;
        return Ok(RecoveryResult::Unhandled);
    }
    if evidence.is_none() && progress != recovery.progress && !progress.is_empty() {
        super::resolve_recovery_attention(cx, &execution.id, &mut recovery);
        recovery.recovered = true;
        recovery.progress = progress.clone();
    }
    if let Some((message, identity)) = evidence {
        if recovery.recovered && identity == recovery.identity && !recovery.evidence_disappeared {
            return Ok(RecoveryResult::Handled);
        }
        if recovery.recovered {
            recovery.network_attempts = 0;
            recovery.resume_at = None;
            if let RecoveryDecision::Resume { backoff, .. } = cx.policy.decide(ErrorClass::Transient, 0) {
                recovery.retry_at = now + backoff.as_secs() as i64;
            }
        }
        recovery.recovered = false;
        recovery.evidence_disappeared = false;
        recovery.evidence = message;
        recovery.identity = identity;
    } else if recovery.resume_at.is_some() && turn.is_some() && turn != recovery.network_turn {
        // An admitted retry is running only while the pane still shows work.
        // Idle at the prompt with no progress after retry_at falls through to
        // the bounded attempt budget; missing Stops are why this path exists.
        if pane_busy || now < recovery.retry_at {
            cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
            return Ok(RecoveryResult::Handled);
        }
    }
    cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
    let in_flight = recovery
        .resume_at
        .is_some_and(|started| now < started + super::RESUME_GRACE_SECS);
    if !in_flight
        && now < recovery.retry_at
        && let Err(error) = cx.nudger.settle_failed_turn_worker(&execution.id).await
    {
        tracing::warn!(
            execution_id = execution.id,
            %error,
            "Kiro network recovery cleanup remains unconfirmed; retrying before the next backoff"
        );
        recovery.delivery_error = Some(format!("Retry text cleanup remains unconfirmed: {error}"));
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
    }
    if recovery.recovered || now < recovery.retry_at {
        return Ok(RecoveryResult::Handled);
    }
    let RecoveryDecision::Resume { attempt, .. } = cx.policy.decide(ErrorClass::Transient, recovery.network_attempts)
    else {
        if !cx.nudger.verified_kiro_resume_enabled() {
            return Ok(RecoveryResult::RetryableFailure(recovery.evidence));
        }
        if let Err(error) = cx.nudger.settle_failed_turn_worker(&execution.id).await {
            recovery.delivery_error = Some(format!("Retry text cleanup remains unconfirmed: {error}"));
        }
        if !recovery.network_escalated {
            cx.work_db.upsert_execution_attention(
                &execution.id,
                KIRO_NETWORK_RECOVERY_ATTENTION_KIND,
                "Kiro network recovery needs inspection",
                &format!("Kiro did not make progress after {} in-place retry attempts. Automatic retries have stopped; the same worker and workspace are preserved. Inspect its pane before continuing manually.\n\nLast network error: {}\n\nLast delivery result: {}",
                    recovery.network_attempts, recovery.evidence,
                    recovery.delivery_error.as_deref().unwrap_or("A native turn started, but no subsequent progress was observed.")),
            )?;
            recovery.network_escalated = true;
            cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
            outcome.escalated += 1;
        }
        return Ok(RecoveryResult::Handled);
    };
    recovery.network_attempts = attempt;
    recovery.resume_at = Some(now);
    recovery.delivery_error = Some("No native turn confirmation was recorded for the latest delivery attempt.".into());
    recovery.network_turn = turn;
    // Persist the attempt before delivery, including failed delivery, so an
    // engine restart cannot reset the bound or repeatedly inject a prompt.
    recovery.retry_at = now
        + RESUME_GRACE_SECS
        + match cx.policy.decide(ErrorClass::Transient, attempt) {
            RecoveryDecision::Resume { backoff, .. } => backoff.as_secs() as i64,
            RecoveryDecision::Escalate { .. } => 0,
        };
    cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
    match cx.nudger.resume_failed_turn_worker(&execution.id,
        "Kiro could not reach the network on the previous turn. Try again. Continue your unfinished task in this session, retrying the interrupted step.".into(), true).await {
        Ok(()) => {
            recovery.delivery_error = None;
            outcome.nudged += 1;
        }
        Err(error) => {
            tracing::warn!(execution_id = execution.id, attempt, %error, "Kiro network retry delivery failed");
            recovery.delivery_error = Some(error.into_message());
        }

    }
    cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
    tracing::info!(
        execution_id = execution.id,
        attempt,
        retry_at = recovery.retry_at,
        "Kiro network recovery attempted in place"
    );
    Ok(RecoveryResult::Handled)
}
