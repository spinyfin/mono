use super::*;
use serde_json::json;

fn codex_fixture() -> Value {
    json!({"rateLimits": {"primary": {"usedPercent": 12,"windowDurationMins":300,"resetsAt":1800000000},
        "secondary":{"usedPercent":20,"windowDurationMins":10080,"resetsAt":1800100000}}})
}

#[test]
fn codex_requires_complete_windows_and_checks_secondary_and_model_limits() {
    let fixture = codex_fixture();
    assert_eq!(codex(&fixture), AdmissionOutcome::Verified);
    for key in ["primary", "secondary"] {
        let mut value = fixture.clone();
        value["rateLimits"][key] = Value::Null;
        assert_eq!(codex(&value), unknown());
        for field in ["usedPercent", "windowDurationMins", "resetsAt"] {
            let mut value = fixture.clone();
            value["rateLimits"][key][field] = json!("secret");
            assert_eq!(codex(&value), unknown());
        }
        let mut value = fixture.clone();
        value["rateLimits"][key]["usedPercent"] = json!(100);
        assert!(matches!(
            codex(&value),
            AdmissionOutcome::Exhausted {
                resets_at_epoch_s: Some(_)
            }
        ));
    }
    let mut value = fixture.clone();
    value["rateLimitsByLimitId"] = json!({"model":fixture["rateLimits"]});
    value["rateLimitsByLimitId"]["model"]["secondary"]["usedPercent"] = json!(100);
    assert_eq!(codex(&value), AdmissionOutcome::Verified);
    value["rateLimits"]["individualLimit"] = json!({"remainingPercent":0,"resetsAt":1800100000});
    assert_eq!(
        codex(&value),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800100000)
        }
    );
    value["rateLimitsByLimitId"]["codex"] = fixture["rateLimits"].clone();
    value["rateLimitsByLimitId"]["codex"]["primary"]["usedPercent"] = json!(99);
    assert_eq!(codex(&value), unknown());
}

#[test]
fn agy_requires_session_and_weekly_and_preserves_reset() {
    let fixture: Value = serde_json::from_str(include_str!("../agy_usage_fixture.json")).unwrap();
    assert_eq!(agy(&fixture.to_string(), "gemini-3-pro"), AdmissionOutcome::Verified);
    assert_eq!(agy(&fixture.to_string(), "claude-opus"), unknown());
    for index in 0..2 {
        let mut value = fixture.clone();
        value["command"]["data"]["groups"][0]["buckets"]
            .as_array_mut()
            .unwrap()
            .remove(index);
        assert_eq!(agy(&value.to_string(), "gemini-3-pro"), unknown());
        for field in ["remaining_fraction", "reset_time", "window"] {
            let mut value = fixture.clone();
            value["command"]["data"]["groups"][0]["buckets"][index][field] = json!("secret");
            assert_eq!(agy(&value.to_string(), "gemini-3-pro"), unknown());
        }
    }
    let mut value = fixture;
    value["command"]["data"]["groups"][0]["buckets"][1]["remaining_fraction"] = json!(0);
    assert_eq!(
        agy(&value.to_string(), "gemini-3-pro"),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1795232069)
        }
    );
}

#[test]
fn claude_requires_completed_inference_and_distinguishes_provider_errors() {
    let success =
        json!({"type":"result","subtype":"success","is_error":false,"num_turns":1,"usage":{"output_tokens":1}});
    assert_eq!(claude(&success.to_string()), AdmissionOutcome::Verified);
    assert_eq!(
        claude(r#"{"is_error":false,"result":"Current week (all models): 0% used"}"#),
        unknown()
    );
    for field in ["usage", "num_turns", "subtype"] {
        let mut value = success.clone();
        value[field] = Value::Null;
        assert_eq!(claude(&value.to_string()), unknown());
    }
    assert_eq!(
        claude(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1800000000}}"#),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800000000)
        }
    );
    assert_eq!(
        claude(r#"{"error":"authentication_failed"}"#),
        AdmissionOutcome::Failed(AdmissionFailure::Authentication)
    );
    assert_eq!(
        claude(r#"{"error":"api_connection_error"}"#),
        AdmissionOutcome::Failed(AdmissionFailure::Network)
    );
    assert_eq!(claude("secret"), unknown());
}

#[test]
fn grok_requires_completion_not_billing_or_http_success() {
    // A one-token reasoning response can finish before visible text. Positive
    // completion usage still proves the provider admitted the inference.
    assert_eq!(
        grok(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"length"}],"usage":{"completion_tokens":1}}"#,
            None
        ),
        AdmissionOutcome::Verified
    );
    assert_eq!(
        grok(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"length"}],"usage":{"completion_tokens":0}}"#,
            None
        ),
        unknown()
    );
    assert_eq!(
        grok(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}"#,
            None
        ),
        AdmissionOutcome::Verified
    );
    for body in ["secret", "{}", r#"{"config":{"creditUsagePercent":0}}"#] {
        assert_eq!(grok(200, body, None), unknown());
    }
    assert_eq!(
        grok(429, "secret", Some(1800000000)),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800000000)
        }
    );
    assert_eq!(
        grok(401, "secret", None),
        AdmissionOutcome::Failed(AdmissionFailure::Authentication)
    );
    assert_eq!(
        grok(503, "secret", None),
        AdmissionOutcome::Failed(AdmissionFailure::Network)
    );
}
