use super::*;
use crate::kiro::progress_tests::NativeFixture;
use crate::kiro::transcript::KiroTranscriptSession;
use crate::{AgentDriver, KiroDriver, WorkerErrorClass};
use serde_json::json;

/// Worker reviewing findings: "sending requests faster" wording.
const REQUESTS: &str = include_str!("testdata/throttle-turn-end-requests.jsonl");
/// Worker resolving a merge conflict: "using credits faster" wording.
const CREDITS: &str = include_str!("testdata/throttle-turn-end-credits.jsonl");

fn rows(native: &str) -> Vec<Value> {
    native.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn normalized(native: &[Value]) -> Vec<Value> {
    let mut session = KiroTranscriptSession::default();
    native.iter().cloned().map(|row| session.normalize(row)).collect()
}

fn detect(native: &[Value]) -> Option<ThrottledTurn> {
    from_transcript(&normalized(native))
}

#[test]
fn both_recorded_throttle_turn_ends_are_detected_from_structured_fields() {
    for (fixture, request) in [
        (REQUESTS, "f97c6914-47af-46ec-8560-61dbfda4815f"),
        (CREDITS, "fe1d6ba0-044f-4fc6-973f-6eee6f258411"),
    ] {
        let found = detect(&rows(fixture)).expect("throttle turn end");
        assert_eq!(found.turn_id, "throttled-turn");
        assert_eq!(found.error_type.as_deref(), Some(CLIENT_THROTTLE_ERROR));
        assert_eq!(found.retry_error_type.as_deref(), Some(THROTTLING_RETRY));
        assert_eq!(found.retry_after_secs, None);
        assert!(found.message.contains(request));
        assert_eq!(
            found.identity(),
            "kiro-throttle-turn:throttled-turn:throttled-turn-display-error"
        );
        let evidence = found.evidence();
        assert!(
            evidence.contains(request) && is_throttle_evidence(&evidence),
            "{evidence}"
        );
        // The Boss-authored marker, not the provider wording, drives the
        // credit-rate hold and the rate-limit classification.
        assert!(crate::kiro::credit_rate_limit::is_credit_rate_limit(&evidence));
        let signal = KiroDriver::default().extract_provider_limit(&evidence, 100).unwrap();
        assert_eq!(signal.kind, ProviderLimitKind::RateLimit);
        assert_eq!(signal.worker_error_class(100), WorkerErrorClass::Transient);
        let structured = found.provider_limit(100);
        assert_eq!(structured.kind, ProviderLimitKind::RateLimit);
        assert_eq!(structured.reset_epoch_s, None);
    }
}

#[test]
fn detection_ignores_message_wording_and_requires_a_throttle_field() {
    let mut native = rows(REQUESTS);
    native[2]["payload"]["value"]["message"] = json!("Something entirely new");
    assert_eq!(detect(&native).unwrap().message, "Something entirely new");
    // Either structured field alone is enough.
    let mut only_retry = native.clone();
    only_retry[2]["payload"]["value"]["errorType"] = json!("SomethingElse");
    assert!(detect(&only_retry).is_some());
    let mut only_error = native.clone();
    only_error[2]["payload"]["value"]
        .as_object_mut()
        .unwrap()
        .remove("retryErrorType");
    assert!(detect(&only_error).is_some());
    let mut neither = only_retry.clone();
    neither[2]["payload"]["value"]["retryErrorType"] = json!("NONE");
    assert!(detect(&neither).is_none());
    // A provider message that merely resembles a throttle is not evidence.
    let mut prose = rows(REQUESTS);
    prose[2]["payload"]["value"] = json!({"message": prose[2]["payload"]["value"]["message"]});
    assert!(detect(&prose).is_none());
}

#[test]
fn key_spelling_and_retry_after_hint_are_honoured() {
    let mut native = rows(CREDITS);
    let payload = native[3]["payload"].as_object_mut().unwrap();
    payload.remove("message");
    payload.insert("key".into(), json!("displayError"));
    native[3]["payload"]["value"]["retryAfterHintMs"] = json!(900_000);
    let found = detect(&native).unwrap();
    assert_eq!(found.retry_after_secs, Some(900));
    assert!(found.evidence().contains("retryAfterHintMs: 900000"));
    let signal = found.provider_limit(100);
    assert_eq!(signal.retry_after_secs, Some(900));
    assert_eq!(signal.reset_epoch_s, Some(1000));
}

#[test]
fn a_later_turn_progress_or_other_stop_reason_is_not_a_throttle_stall() {
    let native = rows(REQUESTS);
    let mut resumed = native.clone();
    resumed.push(json!({"id":"next", "payload":{"type":"turn_start", "turnId":"next"}}));
    assert!(detect(&resumed).is_none());
    let mut completed = native.clone();
    completed[3]["payload"]["stopReason"] = json!("end_turn");
    assert!(detect(&completed).is_none());
    // Kiro recovered on its own inside the turn before ending it.
    let mut progressed = native.clone();
    progressed.insert(
        3,
        json!({"id":"later", "payload":{"type":"assistant", "turnId":"throttled-turn", "content":"done"}}),
    );
    assert!(detect(&progressed).is_none());
    // A refusal from an earlier, already-resumed turn does not re-arm.
    let mut earlier = native.clone();
    earlier.extend([
        json!({"id":"t2", "payload":{"type":"turn_start", "turnId":"t2"}}),
        json!({"id":"t2-end", "payload":{"type":"turn_end", "turnId":"t2", "stopReason":"error"}}),
    ]);
    assert!(detect(&earlier).is_none());
    let mut other = native;
    other[2]["payload"]["value"]["errorType"] = json!("InternalServerError");
    other[2]["payload"]["value"]["retryErrorType"] = json!("SERVER_ERROR");
    assert!(detect(&other).is_none());
}

#[tokio::test]
async fn throttled_turn_placeholder_prompt_no_longer_wedges_input_after_acknowledgement() {
    let fx = NativeFixture::new("throttle-placeholder").await;
    for row in rows(REQUESTS) {
        fx.append(&row);
    }
    // With native turn attribution off, the empty trailing user record
    // wedges input until prepare_throttled_turn_retry acknowledges it.
    let legacy = KiroDriver::default()
        .boundary_control_with_options(
            &fx.run,
            crate::BoundaryControlOptions {
                attribute_native_turns: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!legacy.input_ready().unwrap());
    assert!(legacy.unsettled_detail().unwrap().contains("pending user record: true"));
    legacy.prepare_throttled_turn_retry().unwrap();
    assert!(legacy.input_ready().unwrap());
    // The acknowledgement is durable across a fresh ledger read.
    super::super::native_records::forget(&fx.run);
    assert!(legacy.input_ready().unwrap());
    // Idempotent once nothing is pending.
    legacy.prepare_throttled_turn_retry().unwrap();

    // With native turn attribution on (default), blank user records are
    // already non-pending, and a real prompt afterwards still blocks input.
    let control = KiroDriver::default().boundary_control(&fx.run).unwrap();
    assert!(control.input_ready().unwrap());
    control.prepare_throttled_turn_retry().unwrap();
    fx.append(&json!({"id":"real", "payload":{"type":"user", "content":[{"type":"text","text":"continue"}]}}));
    assert!(!legacy.input_ready().unwrap());
    assert!(!control.input_ready().unwrap());
    assert!(control.prepare_throttled_turn_retry().is_err());
}

/// Build one isolated session from `rows`; each fixture holds the shared
/// Kiro home lock, so only one may be alive at a time.
async fn refused(name: &str, rows: Vec<Value>, admitted: u64) -> bool {
    let fx = NativeFixture::new(name).await;
    for row in rows {
        fx.append(&row);
    }
    super::super::pending_input::update(&fx.control, |state| {
        state.admitted = admitted;
        Ok(())
    })
    .unwrap();
    let legacy = KiroDriver::default()
        .boundary_control_with_options(
            &fx.run,
            crate::BoundaryControlOptions {
                attribute_native_turns: false,
                ..Default::default()
            },
        )
        .unwrap();
    let legacy_refused = legacy.prepare_throttled_turn_retry().is_err();
    assert!(!legacy.input_ready().unwrap(), "{name} must stay closed");
    let control = KiroDriver::default().boundary_control(&fx.run).unwrap();
    let default_refused = control.prepare_throttled_turn_retry().is_err();
    legacy_refused && default_refused
}

#[tokio::test]
async fn throttled_turn_retry_refuses_unsafe_native_states() {
    assert!(refused("throttle-open-turn", vec![rows(REQUESTS).remove(0)], 1).await);
    let completed = rows(REQUESTS)
        .into_iter()
        .map(|mut row| {
            if row["payload"]["type"] == "turn_end" {
                row["payload"]["stopReason"] = json!("end_turn");
            }
            row
        })
        .collect();
    assert!(refused("throttle-completed-turn", completed, 1).await);
    let typed = rows(CREDITS)
        .into_iter()
        .map(|mut row| {
            if row["payload"]["type"] == "user" {
                row["payload"]["content"] = json!("a human steering prompt");
            }
            row
        })
        .collect();
    assert!(refused("throttle-typed-prompt", typed, 1).await);
    assert!(refused("throttle-admitted-prompt", rows(CREDITS), 2).await);
}

#[tokio::test]
async fn interrupt_acknowledges_only_unadmitted_empty_error_residue() {
    let fx = NativeFixture::new("error-interrupt").await;
    for row in rows(CREDITS) {
        fx.append(&row);
    }
    let driver = KiroDriver::default();
    let control = driver
        .boundary_control_with_options(
            &fx.run,
            crate::BoundaryControlOptions {
                attribute_native_turns: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!control.input_ready().unwrap());
    control.begin_interrupt().unwrap();
    assert!(control.interrupt_settled().unwrap());
    control.finish_interrupt().unwrap();
    super::super::native_records::forget(&fx.run);
    assert!(control.input_ready().unwrap());
    control.authorize_input("continue").unwrap();
    control.revoke_input("continue").unwrap();

    fx.append(&json!({"id":"human", "payload":{"type":"user", "content":"keep this draft"}}));
    fx.append(&json!({"id":"blank", "payload":{"type":"user", "content":[]}}));
    control.begin_interrupt().unwrap();
    assert!(
        !control.interrupt_settled().unwrap(),
        "a later blank must not hide real pending input"
    );
    control.abort_interrupt().unwrap();
}

#[tokio::test]
async fn pending_admission_and_disabled_delivery_switch_keep_error_residue_closed() {
    let fx = NativeFixture::new("error-interrupt-pending").await;
    for row in rows(CREDITS) {
        fx.append(&row);
    }
    let driver = KiroDriver::default();
    let disabled = driver
        .boundary_control_with_options(
            &fx.run,
            crate::BoundaryControlOptions {
                attribute_native_turns: false,
                kiro_probe_delivery: false,
            },
        )
        .unwrap();
    disabled.begin_interrupt().unwrap();
    assert!(!disabled.interrupt_settled().unwrap());
    disabled.abort_interrupt().unwrap();
    super::super::pending_input::update(&fx.control, |state| {
        state.admitted = 2;
        Ok(())
    })
    .unwrap();
    let enabled = driver.boundary_control(&fx.run).unwrap();
    enabled.begin_interrupt().unwrap();
    assert!(
        !enabled.interrupt_settled().unwrap(),
        "an admitted prompt must acquire its boundary"
    );
    enabled.abort_interrupt().unwrap();
}

#[test]
fn native_network_error_uses_fields_and_is_superseded_by_progress() {
    let mut native = rows(CREDITS);
    native[3]["payload"]["value"] = json!({"errorType":"ClientNetworkError", "message":"A network error occurred"});
    let failure = super::super::error_turn::network_failure(&normalized(&native)).unwrap();
    assert!(super::super::turn_failure::is_network_failure(&failure.0));
    assert!(detect(&native).is_none());
    native[3]["payload"]["value"] = json!({"message":"ClientNetworkError: A network error occurred"});
    assert!(super::super::error_turn::network_failure(&normalized(&native)).is_none());
    native[3]["payload"]["value"] = json!({"errorType":"ServerConnectionResetError", "message":"new wording"});
    assert!(super::super::error_turn::network_failure(&normalized(&native)).is_some());
    native.push(json!({"id":"resumed", "payload":{"type":"turn_start", "turnId":"resumed"}}));
    assert!(super::super::error_turn::network_failure(&normalized(&native)).is_none());
}
