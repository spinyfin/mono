use super::*;
use crate::types::{BranchNaming, EditorialRules, RedactionKind, RedactionRule, TemplatePolicy, TrailerPolicy};

#[test]
fn editorial_rules_defaults_deserialize_from_empty_object() {
    let json = "{}";
    let rules: EditorialRules = serde_json::from_str(json).unwrap();
    assert_eq!(rules, EditorialRules::default());
    assert!(rules.instructions.is_none());
    assert!(rules.redactions.is_empty());
    assert_eq!(rules.template_policy, TemplatePolicy::Off);
    assert_eq!(rules.branch_naming, BranchNaming::BossExecPrefix);
    assert_eq!(rules.commit_trailer_policy, TrailerPolicy::Default);
}

#[test]
fn editorial_rules_round_trip() {
    let rules = EditorialRules {
        instructions: Some("Do not mention Boss.".into()),
        redactions: vec![RedactionRule {
            pattern: "exec_[0-9a-f]{16}".into(),
            replacement: "<id>".into(),
            kind: RedactionKind::Rewrite,
        }],
        template_policy: TemplatePolicy::Enforce,
        branch_naming: BranchNaming::CustomPrefix {
            prefix: "bduff/".into(),
        },
        commit_trailer_policy: TrailerPolicy::NoAiTrailer,
    };
    let json = serde_json::to_string(&rules).unwrap();
    let parsed: EditorialRules = serde_json::from_str(&json).unwrap();
    assert_eq!(rules, parsed);
}

#[test]
fn set_product_editorial_rules_request_round_trips() {
    let input = SetProductEditorialRulesInput {
        product_id: "prod_123".into(),
        rules: Some(EditorialRules {
            template_policy: TemplatePolicy::Advise,
            ..Default::default()
        }),
    };
    let req = FrontendRequest::SetProductEditorialRules { input };
    let json = serde_json::to_string(&req).unwrap();
    assert!(json.contains("set_product_editorial_rules"), "serialized: {json}");
    assert!(json.contains("prod_123"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::SetProductEditorialRules { input } => {
            assert_eq!(input.product_id, "prod_123");
            let rules = input.rules.unwrap();
            assert_eq!(rules.template_policy, TemplatePolicy::Advise);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn set_product_editorial_rules_clear_round_trips() {
    let input = SetProductEditorialRulesInput {
        product_id: "prod_456".into(),
        rules: None,
    };
    let req = FrontendRequest::SetProductEditorialRules { input };
    let json = serde_json::to_string(&req).unwrap();
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::SetProductEditorialRules { input } => {
            assert_eq!(input.product_id, "prod_456");
            assert!(input.rules.is_none());
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn list_editorial_actions_request_round_trips() {
    let req = FrontendRequest::ListEditorialActions {
        product_id: "prod_789".into(),
        limit: Some(25),
    };
    let json = serde_json::to_string(&req).unwrap();
    assert!(json.contains("list_editorial_actions"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::ListEditorialActions { product_id, limit } => {
            assert_eq!(product_id, "prod_789");
            assert_eq!(limit, Some(25));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn editorial_actions_list_event_round_trips() {
    let action = EditorialAction {
        id: "ea_001".into(),
        product_id: "prod_789".into(),
        execution_id: "exec_abc123".into(),
        pr_url: Some("https://github.com/org/repo/pull/1".into()),
        tool_command: "gh pr create --title foo --body bar".into(),
        action: "redact".into(),
        reason: "exec_ identifier stripped".into(),
        created_at: "2026-05-30T00:00:00Z".into(),
    };
    let event = FrontendEvent::EditorialActionsList {
        product_id: "prod_789".into(),
        actions: vec![action.clone()],
    };
    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("editorial_actions_list"), "serialized: {json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::EditorialActionsList { product_id, actions } => {
            assert_eq!(product_id, "prod_789");
            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0], action);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn evaluate_editorial_rules_request_round_trips() {
    let req = FrontendRequest::EvaluateEditorialRules {
        product_id: "prod_abc".into(),
        body: "## Summary\nFixes the thing with exec_18b07a_1b inside.".into(),
        title: Some("Fix the widget".into()),
    };
    let json = serde_json::to_string(&req).unwrap();
    assert!(json.contains("evaluate_editorial_rules"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::EvaluateEditorialRules {
            product_id,
            body,
            title,
        } => {
            assert_eq!(product_id, "prod_abc");
            assert!(body.contains("exec_18b07a_1b"));
            assert_eq!(title.as_deref(), Some("Fix the widget"));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn evaluate_editorial_rules_result_event_round_trips() {
    let event = FrontendEvent::EditorialRulesEvaluated {
        product_id: "prod_abc".into(),
        decision: "rewrite".into(),
        findings: vec!["exec_ identifier stripped".into()],
        rewritten_body: Some("## Summary\nFixes the thing inside.".into()),
    };
    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("editorial_rules_evaluated"), "serialized: {json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::EditorialRulesEvaluated {
            product_id,
            decision,
            findings,
            rewritten_body,
        } => {
            assert_eq!(product_id, "prod_abc");
            assert_eq!(decision, "rewrite");
            assert_eq!(findings.len(), 1);
            assert!(rewritten_body.is_some());
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn branch_naming_custom_prefix_round_trips() {
    let naming = BranchNaming::CustomPrefix {
        prefix: "bduff/".into(),
    };
    let json = serde_json::to_string(&naming).unwrap();
    assert!(json.contains("custom_prefix"), "serialized: {json}");
    assert!(json.contains("bduff/"), "serialized: {json}");
    let parsed: BranchNaming = serde_json::from_str(&json).unwrap();
    assert_eq!(naming, parsed);
}

#[test]
fn branch_naming_default_is_boss_exec_prefix() {
    let naming = BranchNaming::default();
    assert_eq!(naming, BranchNaming::BossExecPrefix);
    let json = serde_json::to_string(&naming).unwrap();
    assert!(json.contains("boss_exec_prefix"), "serialized: {json}");
    let parsed: BranchNaming = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, BranchNaming::BossExecPrefix);
}

#[test]
fn engine_pool_config_round_trips_through_serde() {
    let coordinators = CoordinatorsConfigSnapshot {
        interactive: CoordinatorConfigStatus::builder()
            .model("fable")
            .effort("high")
            .configured_model("opus")
            .env_override_var("BOSS_COORDINATOR_MODEL")
            .env_override_value("fable")
            .running(true)
            .running_model("opus")
            .running_effort("default")
            .restart_pending(true)
            .busy(false)
            .enabled(true)
            .build(),
        background: CoordinatorConfigStatus::builder()
            .model("sonnet")
            .effort("medium")
            .configured_model("sonnet")
            .running(false)
            .restart_pending(false)
            .busy(false)
            .enabled(true)
            .build(),
    };
    let event = FrontendEvent::EnginePoolConfig {
        worker_slots: 8,
        automation_slots: 3,
        review_slots: 8,
        coordinator_model: "fable".to_string(),
        coordinator_effort: Some("high".to_string()),
        coordinators: Some(coordinators.clone()),
    };
    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("\"type\":\"engine_pool_config\""), "serialized: {json}");
    assert!(json.contains("\"worker_slots\":8"), "serialized: {json}");
    assert!(json.contains("\"automation_slots\":3"), "serialized: {json}");
    assert!(json.contains("\"review_slots\":8"), "serialized: {json}");
    assert!(json.contains("\"coordinator_effort\":\"high\""), "serialized: {json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::EnginePoolConfig {
            worker_slots,
            automation_slots,
            review_slots,
            coordinator_model,
            coordinator_effort,
            coordinators: parsed_coordinators,
        } => {
            assert_eq!(worker_slots, 8);
            assert_eq!(automation_slots, 3);
            assert_eq!(review_slots, 8);
            assert_eq!(coordinator_model, "fable");
            assert_eq!(coordinator_effort.as_deref(), Some("high"));
            assert_eq!(parsed_coordinators, Some(coordinators));
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    // Legacy payloads without coordinator_effort / coordinators still deserialize.
    let legacy = r#"{"type":"engine_pool_config","worker_slots":4,"automation_slots":1,"review_slots":2,"coordinator_model":"opus"}"#;
    match serde_json::from_str::<FrontendEvent>(legacy).unwrap() {
        FrontendEvent::EnginePoolConfig {
            coordinator_effort,
            coordinators,
            ..
        } => {
            assert_eq!(coordinator_effort, None);
            assert_eq!(coordinators, None);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn set_setting_is_backward_compatible_for_bool_string_and_int() {
    let legacy_bool = r#"{"type":"set_setting","key":"default_pr_draft_mode","enabled":true}"#;
    match serde_json::from_str::<FrontendRequest>(legacy_bool).unwrap() {
        FrontendRequest::SetSetting {
            key,
            enabled,
            value,
            int_value,
        } => {
            assert_eq!(key, "default_pr_draft_mode");
            assert_eq!(enabled, Some(true));
            assert_eq!(value, None);
            assert_eq!(int_value, None);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let string_req = r#"{"type":"set_setting","key":"coordinator.model","value":"sonnet"}"#;
    match serde_json::from_str::<FrontendRequest>(string_req).unwrap() {
        FrontendRequest::SetSetting {
            key,
            enabled,
            value,
            int_value,
        } => {
            assert_eq!(key, "coordinator.model");
            assert_eq!(enabled, None);
            assert_eq!(value.as_deref(), Some("sonnet"));
            assert_eq!(int_value, None);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let int_req = r#"{"type":"set_setting","key":"coordinator.thread_inactivity_hours","int_value":48}"#;
    match serde_json::from_str::<FrontendRequest>(int_req).unwrap() {
        FrontendRequest::SetSetting {
            key,
            enabled,
            value,
            int_value,
        } => {
            assert_eq!(key, "coordinator.thread_inactivity_hours");
            assert_eq!(enabled, None);
            assert_eq!(value, None);
            assert_eq!(int_value, Some(48));
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let legacy_list = r#"{"type":"settings_list","settings":[]}"#;
    match serde_json::from_str::<FrontendEvent>(legacy_list).unwrap() {
        FrontendEvent::SettingsList { int_settings, .. } => {
            assert!(int_settings.is_empty());
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let int_list = serde_json::to_string(&FrontendEvent::SettingsList {
        settings: vec![],
        string_settings: vec![],
        int_settings: vec![IntSettingSnapshot {
            key: "coordinator.history_retention_days".into(),
            description: "Days kept".into(),
            default_value: 0,
            value: 30,
            min: 0,
            max: 3650,
        }],
        coordinators: None,
    })
    .unwrap();
    match serde_json::from_str::<FrontendEvent>(&int_list).unwrap() {
        FrontendEvent::SettingsList { int_settings, .. } => {
            assert_eq!(int_settings.len(), 1);
            assert_eq!(int_settings[0].key, "coordinator.history_retention_days");
            assert_eq!(int_settings[0].value, 30);
            assert_eq!(int_settings[0].min, 0);
            assert_eq!(int_settings[0].max, 3650);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    let int_set = serde_json::to_string(&FrontendEvent::SettingSet {
        key: "coordinator.thread_inactivity_hours".into(),
        enabled: false,
        value: None,
        int_value: Some(24),
        coordinators: None,
    })
    .unwrap();
    match serde_json::from_str::<FrontendEvent>(&int_set).unwrap() {
        FrontendEvent::SettingSet {
            key,
            enabled,
            value,
            int_value,
            ..
        } => {
            assert_eq!(key, "coordinator.thread_inactivity_hours");
            assert!(!enabled);
            assert_eq!(value, None);
            assert_eq!(int_value, Some(24));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn product_with_editorial_rules_round_trips() {
    let rules = EditorialRules {
        instructions: Some("No Boss identifiers in PR body.".into()),
        commit_trailer_policy: TrailerPolicy::NoAiTrailer,
        ..Default::default()
    };
    // Verify the rules serialize correctly within a JSON blob and
    // that `editorial_rules: null` from an absent product column
    // deserialises to `None`.
    let json_with = serde_json::json!({ "editorial_rules": rules });
    let rules_back: EditorialRules = serde_json::from_value(json_with["editorial_rules"].clone()).unwrap();
    assert_eq!(rules_back, rules);

    let json_null = serde_json::json!({ "editorial_rules": null });
    let opt: Option<EditorialRules> = serde_json::from_value(json_null["editorial_rules"].clone()).unwrap();
    assert!(opt.is_none());
}
