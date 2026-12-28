use super::*;
use serde_json::json;

fn codex_fixture() -> Value {
    json!({"rateLimitsByLimitId":{"test-model":{"primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":0,"windowDurationMins":10080,"resetsAt":1800100000}}},"rateLimits": {"primary": {"usedPercent": 12,"windowDurationMins":300,"resetsAt":1800000000},
        "secondary":{"usedPercent":20,"windowDurationMins":10080,"resetsAt":1800100000}}})
}

#[test]
fn codex_requires_complete_windows_and_checks_secondary_and_model_limits() {
    let fixture = codex_fixture();
    assert_eq!(codex(&fixture, "test-model"), AdmissionOutcome::Verified);
    for key in ["primary", "secondary"] {
        let mut value = fixture.clone();
        value["rateLimits"][key] = Value::Null;
        assert_eq!(codex(&value, "test-model"), unknown());
        for field in ["usedPercent", "windowDurationMins", "resetsAt"] {
            let mut value = fixture.clone();
            value["rateLimits"][key][field] = json!("secret");
            assert_eq!(codex(&value, "test-model"), unknown());
        }
        let mut value = fixture.clone();
        value["rateLimits"][key]["usedPercent"] = json!(100);
        assert!(matches!(
            codex(&value, "test-model"),
            AdmissionOutcome::Exhausted {
                resets_at_epoch_s: Some(_)
            }
        ));
    }
    let mut value = fixture.clone();
    value["rateLimitsByLimitId"]["model"] = fixture["rateLimits"].clone();
    value["rateLimitsByLimitId"]["model"]["secondary"]["usedPercent"] = json!(100);
    assert_eq!(codex(&value, "test-model"), AdmissionOutcome::Verified);
    value["rateLimits"]["individualLimit"] = json!({"remainingPercent":0,"resetsAt":1800100000});
    assert_eq!(
        codex(&value, "test-model"),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800100000)
        }
    );
    value["rateLimitsByLimitId"]["codex"] = fixture["rateLimits"].clone();
    value["rateLimitsByLimitId"]["codex"]["primary"]["usedPercent"] = json!(99);
    assert_eq!(codex(&value, "test-model"), unknown());
}

#[test]
fn agy_requires_session_and_weekly_and_preserves_reset() {
    let fixture: Value = serde_json::from_str(include_str!("../agy_usage_fixture.json")).unwrap();
    assert_eq!(agy(&fixture.to_string(), "gemini-3-pro"), AdmissionOutcome::Verified);
    assert_eq!(
        agy(&fixture.to_string(), "gpt-oss-120b-medium"),
        AdmissionOutcome::Failed(AdmissionFailure::UnsupportedModel)
    );
    // Captured fixture has no `3p-5h` bucket; an absent window cannot verify.
    assert_eq!(agy(&fixture.to_string(), "claude-sonnet-5-5-medium"), unknown());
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
fn agy_captured_overshoot_verifies_gemini_and_claude_admission() {
    let fixture: Value = serde_json::from_str(include_str!("../agy_usage_all_groups_fixture.json")).unwrap();
    assert_eq!(
        agy(&fixture.to_string(), "claude-sonnet-5-5-medium"),
        AdmissionOutcome::Verified
    );
    assert_eq!(agy(&fixture.to_string(), "gemini-3-pro"), AdmissionOutcome::Verified);
    let mut value = fixture;
    value["command"]["data"]["groups"][1]["buckets"][1]["remaining_fraction"] = json!(0);
    assert_eq!(
        agy(&value.to_string(), "claude-opus-5-5-high"),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(
                chrono::DateTime::parse_from_rfc3339("2026-11-21T08:43:49Z")
                    .unwrap()
                    .timestamp()
            )
        }
    );
    assert_eq!(agy(&value.to_string(), "gemini-3-pro"), AdmissionOutcome::Verified);
}

#[test]
fn agy_unused_windows_verify_without_a_reset() {
    let fixture: Value = serde_json::from_str(include_str!("../agy_usage_all_groups_fixture.json")).unwrap();
    for (group, model) in [(1, "claude-sonnet-5-5-medium"), (0, "gemini-3-pro")] {
        for reset in [Some(json!("1970-01-01T00:00:00Z")), Some(Value::Null), None] {
            let mut value = fixture.clone();
            let bucket = &mut value["command"]["data"]["groups"][group]["buckets"][1];
            bucket["remaining_fraction"] = json!(1);
            if let Some(reset) = reset {
                bucket["reset_time"] = reset;
            } else {
                bucket.as_object_mut().unwrap().remove("reset_time");
            }
            assert_eq!(agy(&value.to_string(), model), AdmissionOutcome::Verified);
            value["command"]["data"]["groups"][group]["buckets"][1]["remaining_fraction"] = json!(0.5);
            assert_eq!(agy(&value.to_string(), model), unknown());
        }
    }
}

#[test]
fn codex_unused_windows_still_require_a_reset() {
    let mut value = codex_fixture();
    value["rateLimits"]["primary"]["usedPercent"] = json!(0);
    value["rateLimits"]["primary"]
        .as_object_mut()
        .unwrap()
        .remove("resetsAt");
    assert_eq!(codex(&value, "test-model"), unknown());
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
    let reset = crate::now_epoch_s() + 3600;
    assert_eq!(
        grok(429, "secret", Some(reset)),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(reset)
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

#[test]
fn codex_only_relevant_model_groups_gate_admission() {
    let mut value = codex_fixture();
    value["rateLimitsByLimitId"]["test-model"]["secondary"]["usedPercent"] = json!(100);
    assert!(matches!(
        codex(&value, "test-model"),
        AdmissionOutcome::Exhausted { .. }
    ));
    // An unrelated model-specific limit does not block models governed by the
    // healthy `codex` plan.
    assert_eq!(codex(&value, "gpt-5.6-terra"), AdmissionOutcome::Verified);
    value["rateLimitsByLimitId"]["unrelated"] = value["rateLimitsByLimitId"]["test-model"].take();
    value["rateLimitsByLimitId"]
        .as_object_mut()
        .unwrap()
        .remove("test-model");
    assert_eq!(codex(&value, "test-model"), AdmissionOutcome::Verified);
    value["rateLimitsByLimitId"]["test-model"] = codex_fixture()["rateLimitsByLimitId"]["test-model"].clone();
    assert_eq!(codex(&value, "test-model"), AdmissionOutcome::Verified);
    value["rateLimitsByLimitId"]["test-model"]["secondary"] = Value::Null;
    assert_eq!(codex(&value, "test-model"), unknown());
}

#[test]
fn codex_realistic_plan_response_verifies_real_model_slugs() {
    let plan = json!({
        "limitId": "codex",
        "limitName": "Codex",
        "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1800000000},
        "secondary": {"usedPercent": 26, "windowDurationMins": 10080, "resetsAt": 1800100000}
    });
    let mut value = json!({
        "rateLimits": plan,
        "rateLimitsByLimitId": {
            "codex": plan
        }
    });
    assert_eq!(codex(&value, "gpt-5.6-terra"), AdmissionOutcome::Verified);
    assert_eq!(codex(&value, "gpt-5.5"), AdmissionOutcome::Verified);

    value["rateLimits"]["individualLimit"] = json!({"remainingPercent": 40, "resetsAt": 1800200000});
    value["rateLimitsByLimitId"]["codex"]["individualLimit"] = value["rateLimits"]["individualLimit"].clone();
    assert_eq!(codex(&value, "gpt-5.6-terra"), AdmissionOutcome::Verified);

    value["rateLimits"]["individualLimit"]["remainingPercent"] = json!(0);
    value["rateLimitsByLimitId"]["codex"]["individualLimit"]["remainingPercent"] = json!(0);
    assert_eq!(
        codex(&value, "gpt-5.6-terra"),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800200000)
        }
    );
}

#[test]
fn exhausted_windows_do_not_require_reset_or_duration() {
    for used in [100, 101] {
        let mut value = codex_fixture();
        value["rateLimits"]["primary"] = json!({"usedPercent":used});
        assert_eq!(
            codex(&value, "test-model"),
            AdmissionOutcome::Exhausted {
                resets_at_epoch_s: None
            }
        );
    }
    let mut value: Value = serde_json::from_str(include_str!("../agy_usage_fixture.json")).unwrap();
    let bucket = &mut value["command"]["data"]["groups"][0]["buckets"][0];
    bucket["remaining_fraction"] = json!(0);
    bucket.as_object_mut().unwrap().remove("reset_time");
    assert_eq!(
        agy(&value.to_string(), "gemini-3-pro"),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: None
        }
    );
}

#[test]
fn agy_rejects_swapped_or_duplicate_window_durations_and_ids() {
    let fixture: Value = serde_json::from_str(include_str!("../agy_usage_fixture.json")).unwrap();
    for labels in [["5h", "weekly"], ["weekly", "weekly"], ["5h", "5h"]] {
        let mut value = fixture.clone();
        let buckets = &mut value["command"]["data"]["groups"][0]["buckets"];
        buckets[0]["window"] = json!(labels[0]);
        buckets[1]["window"] = json!(labels[1]);
        assert_eq!(agy(&value.to_string(), "gemini-3-pro"), unknown());
    }
    let mut value = fixture;
    value["command"]["data"]["groups"][0]["buckets"][1]["id"] = json!("gemini-weekly");
    assert_eq!(agy(&value.to_string(), "gemini-3-pro"), unknown());
}

#[test]
fn claude_stream_assistant_errors_and_result_text() {
    for (error, text, expected) in [
        (
            "authentication_failed",
            "Invalid API key · Please run /login",
            AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        ),
        (
            "billing_error",
            "Credit balance is too low",
            AdmissionOutcome::Exhausted {
                resets_at_epoch_s: None,
            },
        ),
        ("rate_limit", "rate_limit_error: Too Many Requests", unknown()),
    ] {
        let event = json!({"type":"assistant", "error":error, "message":{"role":"assistant","content":[{"type":"text","text":text}]}});
        let outcome = claude(&event.to_string());
        assert_eq!(outcome, expected);
    }
    assert!(matches!(
        claude(r#"{"type":"result","is_error":true,"result":"You've hit your usage limit"}"#),
        AdmissionOutcome::Exhausted { .. }
    ));
    assert_eq!(claude(r#"{"error":{"type":"rate_limit_error"}}"#), unknown());
    assert_eq!(grok(429, "{}", None), unknown());
    assert_eq!(
        grok(429, r#"{"error":{"code":"insufficient_quota"}}"#, None),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: None
        }
    );
}

#[test]
fn captured_claude_stream_distinguishes_exhaustion_auth_and_throttle() {
    // Claude Code 2.1.336, isolated HOME/config and fake API key, against a
    // local HTTP server returning 401 authentication_error or 429 rate_limit_error.
    // Captured assistant/result records omit session metadata and message ids.
    let exhausted = include_str!("../claude_admission_exhausted.jsonl");
    let now = crate::now_epoch_s();
    let AdmissionOutcome::Exhausted {
        resets_at_epoch_s: Some(reset),
    } = claude(exhausted)
    else {
        panic!("expected exhaustion")
    };
    assert!((now + 10800..=crate::now_epoch_s() + 10800).contains(&reset));
    assert_eq!(
        claude(include_str!("../claude_admission_auth.jsonl")),
        AdmissionOutcome::Failed(AdmissionFailure::Authentication)
    );
    assert_eq!(claude(include_str!("../claude_admission_throttle.jsonl")), unknown());
}

#[test]
fn codex_model_group_name_can_map_a_provider_limit_id() {
    let mut value = codex_fixture();
    let group = value["rateLimitsByLimitId"]["test-model"].take();
    value["rateLimitsByLimitId"]
        .as_object_mut()
        .unwrap()
        .remove("test-model");
    value["rateLimitsByLimitId"]["provider-model-limit"] = group;
    value["rateLimitsByLimitId"]["provider-model-limit"]["limitName"] = json!("test-model");
    assert_eq!(codex(&value, "test-model"), AdmissionOutcome::Verified);
    value["rateLimitsByLimitId"]["provider-model-limit"]["primary"]["usedPercent"] = json!(101);
    value["rateLimitsByLimitId"]["provider-model-limit"]["secondary"]["usedPercent"] = json!(100);
    assert_eq!(
        codex(&value, "test-model"),
        AdmissionOutcome::Exhausted {
            resets_at_epoch_s: Some(1800100000)
        }
    );
}

#[test]
fn codex_matching_groups_without_windows_are_unknown() {
    for (key, group) in [
        ("test-model", json!({})),
        ("alias", json!({"limitId":"TEST-MODEL"})),
        ("alias", json!({"limitId":"test-model","primary":null,"secondary":null})),
        ("alias", json!({"limitName":"TEST-MODEL"})),
        (
            "alias",
            json!({"limitName":"test-model","primary":null,"secondary":null}),
        ),
    ] {
        let mut value = codex_fixture();
        value["rateLimitsByLimitId"] = json!({key: group});
        assert_eq!(codex(&value, "test-model"), unknown(), "{value}");
        assert_eq!(codex(&value, "unrelated-model"), AdmissionOutcome::Verified);
    }
}

#[test]
fn short_grok_throttle_is_not_exhaustion() {
    let now = 1_800_000_000;
    for seconds in [5, EXHAUSTION_HORIZON_S] {
        assert_eq!(grok_at(now, 429, "{}", Some(now + seconds)), unknown());
    }
    assert!(matches!(
        grok_at(now, 429, "{}", Some(now + EXHAUSTION_HORIZON_S + 1)),
        AdmissionOutcome::Exhausted { .. }
    ));
    assert!(matches!(
        grok_at(now, 429, r#"{"error":{"code":"quota_exceeded"}}"#, Some(now + 5)),
        AdmissionOutcome::Exhausted { .. }
    ));
}

#[test]
fn claude_completed_inference_wins_over_rejected_window() {
    let rejected = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","overageStatus":"allowed","isUsingOverage":true}}"#;
    let success = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"usage":{"output_tokens":1}}"#;
    assert_eq!(claude(&format!("{rejected}\n{success}")), AdmissionOutcome::Verified);
    assert_eq!(claude(&format!("{success}\n{rejected}")), AdmissionOutcome::Verified);
}
