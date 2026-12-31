//! Payload field names, omission rules, and compatibility defaults.
use super::*;
use crate::DriverTrafficLevels;

// --- Field-name grammar ----------------------------------------------------

#[test]
fn hello_pins_session_id_field() {
    let v = serde_json::to_value(FrontendEvent::Hello {
        session_id: "sess_1".into(),
    })
    .unwrap();
    assert_eq!(v["type"], "hello");
    assert_eq!(v["session_id"], "sess_1");
}

/// The macOS app hand-decodes the nested split object, so its six share
/// keys are wire contract, not internals.
#[test]
fn driver_traffic_split_result_pins_nested_share_field_names() {
    let v = serde_json::to_value(FrontendEvent::DriverTrafficSplitResult {
        split: DriverTrafficSplit::with_agy_3p(10, 20, 30, 35, 5),
        routing: DriverEffectiveRouting::default(),
        levels: DriverTrafficLevelsStatus::default(),
    })
    .unwrap();
    assert_eq!(v["type"], "driver_traffic_split_result");
    assert_eq!(v["split"]["grok"], 10);
    assert_eq!(v["split"]["claude"], 20);
    assert_eq!(v["split"]["codex"], 30);
    assert_eq!(v["split"]["agy"], 35);
    assert_eq!(v["split"]["agy-3p"], 5);
    assert!(v.get("effective").is_none(), "{v}");
    assert!(v.get("exclusions").is_none(), "{v}");
    assert!(v.get("all_unavailable").is_none(), "{v}");
    assert!(v.get("kiro_concurrency").is_none(), "{v}");
    assert!(v.get("bedrock_concurrency").is_none(), "{v}");
    assert!(v.get("bedrock_budget").is_none(), "{v}");
    assert!(v.get("openrouter_budget").is_none(), "{v}");
    assert!(v.get("custom").is_none(), "{v}");
    assert!(v.get("last_on").is_none(), "{v}");
    assert!(v.get("levels").is_none(), "{v}");
    assert!(v.get("preview").is_none(), "{v}");
}

#[test]
fn driver_traffic_split_result_round_trips_levels_status() {
    let levels = DriverTrafficLevels {
        grok: DriverTrafficLevel::ALot,
        agy: DriverTrafficLevel::Normal,
        agy_3p: DriverTrafficLevel::Normal,
        codex: DriverTrafficLevel::ALittle,
        bedrock: DriverTrafficLevel::ALittle,
        claude: DriverTrafficLevel::Off,
        kiro: DriverTrafficLevel::Off,
        openrouter: DriverTrafficLevel::Off,
        openrouter_ergo: DriverTrafficLevel::Off,
    };
    let event = FrontendEvent::DriverTrafficSplitResult {
        split: levels.to_split().unwrap(),
        routing: DriverEffectiveRouting::default(),
        levels: DriverTrafficLevelsStatus {
            custom: false,
            last_on: None,
            levels: Some(levels),
            preview: true,
        },
    };
    let v = serde_json::to_value(&event).unwrap();
    assert_eq!(v["split"]["grok"], 60);
    assert_eq!(v["levels"]["grok"], "a_lot");
    assert_eq!(v["levels"]["agy-3p"], "normal");
    assert_eq!(v["preview"], true);
    assert!(v.get("custom").is_none(), "{v}");
    match serde_json::from_value::<FrontendEvent>(v).unwrap() {
        FrontendEvent::DriverTrafficSplitResult {
            split, levels: status, ..
        } => {
            assert_eq!(split.grok, 60);
            assert_eq!(status.levels, Some(levels));
            assert!(status.preview);
            assert!(!status.custom);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn driver_traffic_split_result_decodes_legacy_payloads_without_routing_fields() {
    let event: FrontendEvent = serde_json::from_value(serde_json::json!({
        "type": "driver_traffic_split_result",
        "split": {"grok": 10, "claude": 20, "codex": 30, "agy": 40}
    }))
    .unwrap();
    match event {
        FrontendEvent::DriverTrafficSplitResult { split, routing, levels } => {
            assert_eq!(split, DriverTrafficSplit::new(10, 20, 30, 40));
            assert_eq!(routing, DriverEffectiveRouting::default());
            assert_eq!(levels, DriverTrafficLevelsStatus::default());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn driver_traffic_split_result_round_trips_effective_routing() {
    let event = FrontendEvent::DriverTrafficSplitResult {
        split: DriverTrafficSplit::new(10, 20, 30, 40),
        levels: DriverTrafficLevelsStatus::default(),
        routing: DriverEffectiveRouting {
            effective: Some(DriverTrafficSplit::new(0, 33, 67, 0)),
            exclusions: vec!["agy excluded: quota exhausted until 2026-01-01T00:00:00Z".into()],
            all_unavailable: false,
            kiro_concurrency: None,
            bedrock_concurrency: Some(
                crate::BedrockConcurrencyLimit::builder()
                    .limit(1)
                    .max_limit(3)
                    .occupancy(2)
                    .adaptive_enabled(true)
                    .last_signal_epoch_s(1_000)
                    .last_signal("HTTP 429")
                    .build(),
            ),
            bedrock_max_workers: Some(crate::BedrockMaxWorkersSetting {
                max_workers: 3,
                upper_bound: 8,
                cap_enabled: true,
            }),
            bedrock_budget: Some(
                crate::BedrockMonthlyBudgetStatus::builder()
                    .month_key("2026-12")
                    .limit_usd(200)
                    .spent_microusd(185_500_000)
                    .state(crate::BedrockBudgetState::NearLimit)
                    .held(false)
                    .reason("Approaching limit")
                    .resets_at_epoch_s(1_798_761_600)
                    .build(),
            ),
            openrouter_budget: Some(
                crate::OpenRouterWeeklyBudgetStatus::builder()
                    .week_key("2026-12-28")
                    .limit_usd(10)
                    .spent_microusd(9_500_000)
                    .reported_microusd(9_000_000)
                    .estimated_microusd(500_000)
                    .state(crate::OpenRouterBudgetState::NearLimit)
                    .held(false)
                    .reason("Approaching weekly limit")
                    .resets_at_epoch_s(1_798_761_600)
                    .build(),
            ),
            openrouter_max_workers: Some(crate::OpenRouterMaxWorkersSetting {
                max_workers: 2,
                upper_bound: 8,
                occupancy: Some(1),
            }),
            openrouter_ergo_max_workers: Some(crate::OpenRouterMaxWorkersSetting {
                max_workers: 2,
                upper_bound: 8,
                occupancy: Some(0),
            }),
            openrouter_deepseek_qualification: None,
            openrouter_host_throttling: Vec::new(),
            pacing: Vec::new(),
        },
    };
    let v = serde_json::to_value(&event).unwrap();
    assert_eq!(v["effective"]["codex"], 67);
    assert_eq!(
        v["exclusions"][0],
        "agy excluded: quota exhausted until 2026-01-01T00:00:00Z"
    );
    assert!(v.get("all_unavailable").is_none(), "{v}");
    assert_eq!(
        v["bedrock_concurrency"],
        serde_json::json!({
            "limit": 1,
            "max_limit": 3,
            "occupancy": 2,
            "adaptive_enabled": true,
            "last_signal_epoch_s": 1_000,
            "last_signal": "HTTP 429",
        })
    );
    assert_eq!(
        v["bedrock_max_workers"],
        serde_json::json!({ "max_workers": 3, "upper_bound": 8, "cap_enabled": true })
    );
    match serde_json::from_value::<FrontendEvent>(v).unwrap() {
        FrontendEvent::DriverTrafficSplitResult { split, routing, levels } => {
            assert_eq!(split, DriverTrafficSplit::new(10, 20, 30, 40));
            assert_eq!(levels, DriverTrafficLevelsStatus::default());
            assert_eq!(routing.effective, Some(DriverTrafficSplit::new(0, 33, 67, 0)));
            assert_eq!(
                routing.exclusions,
                vec!["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"]
            );
            assert!(!routing.all_unavailable);
            assert!(routing.kiro_concurrency.is_none());
            assert_eq!(
                routing.bedrock_concurrency.map(|cap| cap.summary()).as_deref(),
                Some("2 / 1 active — overflow routed to eligible drivers")
            );
            assert_eq!(
                routing.bedrock_budget.as_ref().map(|b| b.summary()).as_deref(),
                Some("$185.50 / $200.00 in 2026-12 (estimate at list price, not the AWS bill) — near limit")
            );
            assert_eq!(
                routing.openrouter_budget.as_ref().map(|b| b.summary()).as_deref(),
                Some(
                    "$9.50 / $10.00 in week of 2026-12-28 (OpenRouter-reported usage; $0.50 estimated at the dearest approved endpoint; excludes the 5.5% card fee) — near limit"
                )
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn subscribed_pins_topics_and_current_revision_fields() {
    let v = serde_json::to_value(FrontendEvent::Subscribed {
        topics: vec!["a".into(), "b".into()],
        current_revision: 42,
    })
    .unwrap();
    assert_eq!(v["type"], "subscribed");
    assert_eq!(v["topics"], serde_json::json!(["a", "b"]));
    assert_eq!(v["current_revision"], 42);
}

#[test]
fn topic_event_pins_field_names_and_nested_payload_tag() {
    let v = serde_json::to_value(FrontendEvent::TopicEvent {
        topic: "work.product.prod_1".into(),
        revision: 5,
        origin_session_id: "sess_2".into(),
        origin_request_id: Some("req_9".into()),
        event: TopicEventPayload::WorkInvalidated {
            reason: "updated".into(),
            product_id: Some("prod_1".into()),
            item_ids: vec!["task_1".into(), "task_2".into()],
            class: InvalidationClass::Runtime,
        },
    })
    .unwrap();
    assert_eq!(v["type"], "topic_event");
    assert_eq!(v["topic"], "work.product.prod_1");
    assert_eq!(v["revision"], 5);
    assert_eq!(v["origin_session_id"], "sess_2");
    assert_eq!(v["origin_request_id"], "req_9");
    // The nested payload carries its OWN `type` discriminator under the
    // `event` key — the frontend decodes it as a tagged sub-object.
    assert_eq!(v["event"]["type"], "work_invalidated");
    assert_eq!(v["event"]["reason"], "updated");
    assert_eq!(v["event"]["product_id"], "prod_1");
    assert_eq!(v["event"]["item_ids"], serde_json::json!(["task_1", "task_2"]));
    assert_eq!(v["event"]["class"], "runtime");
}

#[test]
fn work_invalidated_without_a_class_decodes_as_structural() {
    // An engine that predates the field sends no `class`. The app must treat
    // that push as a full-board invalidation, exactly as it always did.
    let payload: TopicEventPayload = serde_json::from_value(serde_json::json!({
        "type": "work_invalidated",
        "reason": "work_item_updated",
        "product_id": "prod_1",
        "item_ids": ["task_1"],
    }))
    .unwrap();
    let TopicEventPayload::WorkInvalidated { class, .. } = payload else {
        panic!("expected work_invalidated");
    };
    assert_eq!(class, InvalidationClass::Structural);
    assert_eq!(InvalidationClass::default(), InvalidationClass::Structural);
    assert_eq!(serde_json::to_value(InvalidationClass::Runtime).unwrap(), "runtime");
    assert_eq!(
        serde_json::to_value(InvalidationClass::Structural).unwrap(),
        "structural"
    );
}

#[test]
fn merging_invalidation_classes_lets_structural_win() {
    use InvalidationClass::{Runtime, Structural};
    assert_eq!(Runtime.merge(Runtime), Runtime);
    assert_eq!(Runtime.merge(Structural), Structural);
    assert_eq!(Structural.merge(Runtime), Structural);
    assert_eq!(Structural.merge(Structural), Structural);
}

#[test]
fn get_work_runtime_patch_request_pins_wire_names() {
    let v = serde_json::to_value(FrontendRequest::GetWorkRuntimePatch {
        product_id: "prod_1".into(),
        item_ids: vec!["task_1".into()],
    })
    .unwrap();
    assert_eq!(v["type"], "get_work_runtime_patch");
    assert_eq!(v["product_id"], "prod_1");
    assert_eq!(v["item_ids"], serde_json::json!(["task_1"]));
}

#[test]
fn work_runtime_patch_event_pins_wire_names_and_tolerates_missing_absent() {
    let v = serde_json::to_value(FrontendEvent::WorkRuntimePatch {
        product_id: "prod_1".into(),
        items: vec![],
        absent: vec!["task_9".into()],
    })
    .unwrap();
    assert_eq!(v["type"], "work_runtime_patch");
    assert_eq!(v["product_id"], "prod_1");
    assert_eq!(v["items"], serde_json::json!([]));
    assert_eq!(v["absent"], serde_json::json!(["task_9"]));
    let back: FrontendEvent =
        serde_json::from_value(serde_json::json!({"type":"work_runtime_patch","product_id":"p","items":[]})).unwrap();
    assert!(matches!(back, FrontendEvent::WorkRuntimePatch { absent, .. } if absent.is_empty()));
}

// --- Option omission grammar (skip_serializing_if) -------------------------

#[test]
fn skipped_option_field_is_omitted_not_null_when_none() {
    // `live_sha` is `#[serde(skip_serializing_if = "Option::is_none")]`.
    // A `None` must vanish from the wire entirely — absent, not JSON
    // `null`. Frontends rely on absence to distinguish "no value" from an
    // explicit null; emitting `null` would break that distinction.
    let v = serde_json::to_value(FrontendEvent::CiRemediationSucceededViaRebaseRejected {
        attempt_id: "cir_1".into(),
        work_item_id: "task_1".into(),
        pr_url: "https://example.test/pr/1".into(),
        status: "pr_closed".into(),
        live_sha: None,
    })
    .unwrap();
    assert_eq!(v["type"], "ci_remediation_succeeded_via_rebase_rejected");
    assert_eq!(v["attempt_id"], "cir_1");
    assert_eq!(v["work_item_id"], "task_1");
    assert_eq!(v["pr_url"], "https://example.test/pr/1");
    assert_eq!(v["status"], "pr_closed");
    assert!(
        v.get("live_sha").is_none(),
        "live_sha must be omitted (not null) when None, got: {v}"
    );
}

#[test]
fn skipped_option_field_is_present_when_some() {
    // The companion to the omission test: a `Some` value serializes under
    // its documented name, so absence in the test above is genuinely
    // driven by `None`, not by the field never serializing at all.
    let v = serde_json::to_value(FrontendEvent::CiRemediationSucceededViaRebaseRejected {
        attempt_id: "cir_1".into(),
        work_item_id: "task_1".into(),
        pr_url: "https://example.test/pr/1".into(),
        status: "still_pending".into(),
        live_sha: Some("deadbeef".into()),
    })
    .unwrap();
    assert_eq!(v["live_sha"], "deadbeef");
}

#[test]
fn every_remediation_lifecycle_push_carries_a_compact_row() {
    let mut count = 0;
    for case in tag_cases() {
        if ["conflict_resolution", "ci_remediation"].iter().any(|prefix| {
            ["started", "succeeded", "failed", "abandoned"]
                .iter()
                .any(|suffix| case.expected_tag == format!("{prefix}_{suffix}"))
        }) {
            let json = serde_json::to_value(&case.event).unwrap();
            let row = &json["attempt"];
            assert!(row["id"].is_string(), "{}", case.expected_tag);
            assert!(row["status"].is_string());
            assert!(row["created_at"].is_string());
            assert!(row["work_item_id"].is_string());
            assert_eq!(row["pr_url"], json["pr_url"]);
            for blob in ["conflict_diagnosis", "log_excerpt", "failed_checks"] {
                assert!(row.get(blob).is_none());
            }
            count += 1;
        }
    }
    assert_eq!(count, 8);
}

#[test]
fn unknown_invalidation_class_is_structural() {
    let payload: TopicEventPayload = serde_json::from_value(serde_json::json!({
        "type": "work_invalidated", "reason": "future_writer",
        "product_id": "prod", "item_ids": [], "class": "something_new"
    }))
    .unwrap();
    assert!(matches!(
        payload,
        TopicEventPayload::WorkInvalidated {
            class: InvalidationClass::Structural,
            ..
        }
    ));
}

/// The app hand-decodes this shape: pin the documented field names and the
/// snake_case status values.
#[test]
fn execution_label_wire_shape_is_pinned() {
    let label = crate::ExecutionWorkLabel::builder()
        .execution_id("exec_1")
        .status(crate::ExecutionLabelStatus::WorkItemDeleted)
        .kind("pr_review")
        .purpose("Review")
        .build();
    let json = serde_json::to_value(&label).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "execution_id": "exec_1",
            "status": "work_item_deleted",
            "kind": "pr_review",
            "purpose": "Review",
        })
    );

    let request = serde_json::to_value(FrontendRequest::ResolveExecutionLabels {
        execution_ids: vec!["exec_1".into()],
    })
    .unwrap();
    assert_eq!(
        request,
        serde_json::json!({"type": "resolve_execution_labels", "execution_ids": ["exec_1"]})
    );
}

#[test]
fn execution_experiments_and_launch_prompt_wire_shape_is_pinned() {
    let mut exec = work_execution();
    *exec.experiments = crate::ExecutionExperiments {
        arms: Some(std::collections::BTreeMap::from([(
            "terse_worker_output".into(),
            "treatment".into(),
        )])),
        launch: Some(crate::ExperimentLaunch {
            launch_id: 42,
            applications: std::collections::BTreeMap::from([(
                "terse_worker_output".into(),
                crate::ExperimentApplication {
                    applied: true,
                    reason: None,
                    channel: Some("instructions".into()),
                },
            )]),
        }),
        family: Some(crate::ExperimentFamily {
            root_id: "task_1".into(),
            report_eligible: true,
            first_execution_id: Some("exec_1".into()),
            first_launch_arms: Some(std::collections::BTreeMap::from([(
                "terse_worker_output".into(),
                "treatment".into(),
            )])),
            experiments: std::collections::BTreeMap::from([(
                "terse_worker_output".into(),
                crate::FamilyExperiment {
                    status: crate::FamilyEnrolmentStatus::Enrolled,
                    counted_arm: Some("treatment".into()),
                },
            )]),
            unlisted_status: crate::FamilyEnrolmentStatus::NotEnrolled,
        }),
    };
    let exec_json = serde_json::to_value(&exec).unwrap();
    assert_eq!(
        exec_json["experiments"],
        serde_json::json!({
            "arms": {"terse_worker_output": "treatment"},
            "launch": {
                "launch_id": 42,
                "applications": {
                    "terse_worker_output": {"applied": true, "channel": "instructions"}
                }
            },
            "family": {
                "root_id": "task_1",
                "report_eligible": true,
                "first_execution_id": "exec_1",
                "first_launch_arms": {"terse_worker_output": "treatment"},
                "experiments": {
                    "terse_worker_output": {
                        "status": "enrolled",
                        "counted_arm": "treatment"
                    }
                },
                "unlisted_status": "not_enrolled"
            }
        })
    );

    let req = serde_json::to_value(FrontendRequest::GetExecutionLaunchPrompt {
        execution_id: "exec_1".into(),
        launch_id: Some(42),
    })
    .unwrap();
    assert_eq!(
        req,
        serde_json::json!({
            "type": "get_execution_launch_prompt",
            "execution_id": "exec_1",
            "launch_id": 42
        })
    );

    let event = serde_json::to_value(FrontendEvent::ExecutionLaunchPrompt {
        execution_id: "exec_1".into(),
        state: LaunchPromptState::Recorded,
        launch: None,
        prompt: Some("hello".into()),
    })
    .unwrap();
    assert_eq!(
        event,
        serde_json::json!({
            "type": "execution_launch_prompt",
            "execution_id": "exec_1",
            "state": "recorded",
            "launch": null,
            "prompt": "hello"
        })
    );
}
