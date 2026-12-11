//! Back off live Kiro credit-rate refusals, then continue the same session.

use super::*;
use crate::driver::kiro::credit_rate_limit::{from_pane, is_credit_rate_limit};
use crate::driver::{ProviderLimitKind, ProviderLimitSignal};
use serde::{Deserialize, Serialize};

const BACKOFF_SECS: i64 = 5 * 60;
const RESUME_GRACE_SECS: i64 = 60;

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

pub(super) async fn recover(
    cx: &RecoveryContext<'_>,
    execution: &WorkExecution,
    state: &LiveWorkerState,
    now: i64,
    outcome: &mut TransientRecoveryOutcome,
    occupancy: Option<&dyn WorkspaceOccupancy>,
) -> anyhow::Result<bool> {
    let Some(driver) = crate::driver_transcript::driver_for_spawned_execution(cx.work_db, &execution.id) else {
        return Ok(false);
    };
    if driver.descriptor().name != "kiro" {
        return Ok(false);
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
    let key = format!("kiro_credit_recovery.{}", execution.id);
    let mut recovery: Option<Recovery> = cx
        .work_db
        .get_metadata(&key)?
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?;
    // Structured, flagged provider errors take precedence. Pane matching is
    // only a fallback when the native tail supplies no error at all.
    let evidence = match inspection.trailing_error.as_deref() {
        Some(error) if is_credit_rate_limit(error) => {
            let idle = should_inspect(state.activity)
                || cx
                    .nudger
                    .capture_worker(&execution.id)
                    .await
                    .ok()
                    .and_then(|text| from_pane(&text))
                    .is_some();
            if !idle && recovery.is_none() {
                return Ok(false);
            }
            let identity = inspection
                .lines
                .iter()
                .rev()
                .find(|line| line["isApiErrorMessage"] == true)
                .map(Value::to_string)
                .unwrap_or_else(|| error.to_owned());
            Some((error.to_owned(), identity))
        }
        Some(_) => None,
        None => cx
            .nudger
            .capture_worker(&execution.id)
            .await
            .ok()
            .and_then(|text| from_pane(&text))
            .map(|text| (text.clone(), text)),
    };
    let same_observation = |previous: &Recovery, message: &str, identity: &str| {
        identity == previous.identity || (inspection.trailing_error.is_none() && message == previous.evidence)
    };
    if let Some(previous) = recovery.as_mut()
        && !previous.recovered
        && !watermark.is_empty()
        && previous.progress != watermark
        && inspection.trailing_error.is_none()
        && evidence
            .as_ref()
            .is_none_or(|(message, identity)| same_observation(previous, message, identity))
    {
        previous.recovered = true;
        cx.work_db.set_metadata(&key, &serde_json::to_string(previous)?)?;
    }
    if let Some((evidence, identity)) = evidence
        && recovery
            .as_ref()
            .is_none_or(|previous| !same_observation(previous, &evidence, &identity))
    {
        let signal = driver
            .extract_provider_limit(&evidence, now)
            .expect("credit rate limit is classified");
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
        // Use the existing refusal hold: conditions and allocation both read
        // it. The credit balance probe cannot erase an observed live refusal.
        cx.work_db
            .record_live_provider_refusal("kiro", &execution.id, &signal.provider_message, retry_at, now)?;
        tracing::info!(
            execution_id = execution.id,
            retry_at,
            evidence = signal.provider_message,
            "Kiro live credit-rate refusal: holding dispatch before in-place resume"
        );
        recovery = Some(
            Recovery::builder()
                .evidence(evidence)
                .identity(identity)
                .retry_at(retry_at)
                .progress(watermark)
                .recovered(false)
                .build(),
        );
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
    }
    let Some(mut recovery) = recovery else { return Ok(false) };
    if recovery.recovered {
        return Ok(inspection.trailing_error.as_deref().is_none_or(is_credit_rate_limit));
    }
    if now < recovery.retry_at {
        return Ok(true);
    }
    if let Some(resumed) = recovery.resume_at {
        if now < resumed + RESUME_GRACE_SECS {
            return Ok(true);
        }
    } else {
        recovery.resume_at = Some(now);
        cx.work_db.set_metadata(&key, &serde_json::to_string(&recovery)?)?;
        match cx.nudger.nudge_worker(&execution.id,
            "The Kiro credit-rate backoff has elapsed. Continue your unfinished task in this session, retrying the interrupted step.".into()).await {
            Ok(()) => {
                outcome.nudged += 1;
                tracing::info!(execution_id = execution.id, "Kiro credit-rate backoff elapsed; resume sent in place");
                return Ok(true);
            }
            Err(error) => tracing::warn!(execution_id = execution.id, %error, "Kiro in-place resume failed; requeueing provider limit"),
        }
    }
    cx.work_db
        .record_live_provider_refusal("kiro", &execution.id, &recovery.evidence, now + BACKOFF_SECS, now)?;
    let signal = ProviderLimitSignal {
        kind: ProviderLimitKind::RateLimit,
        provider_message: recovery.evidence,
        reset_epoch_s: None,
        retry_after_secs: Some(BACKOFF_SECS as u64),
    };
    super::provider_requeue::requeue(cx, execution, "kiro", &signal, now, outcome, occupancy).await;
    Ok(true)
}
