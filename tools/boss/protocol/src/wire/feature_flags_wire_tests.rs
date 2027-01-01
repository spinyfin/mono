//! Wire round-trip tests for the feature-flag, live-metrics, and
//! engine-health request/response variants. Extracted verbatim from
//! `wire.rs` (which had grown past the 3000-line `file/size` limit) into
//! this sibling `#[cfg(test)] mod` file — `super` still resolves to
//! `wire`, so every item these tests reach is unchanged.

use super::*;
use crate::health_wire::{EngineHealthIssue, EngineHealthReport, SpawnFailureStreak};
use crate::metrics_wire::MetricLiveEntry;

#[test]
fn flag_cleanup_preview_and_confirmation_round_trip() {
    assert!(crate::is_known_created_via(&format!(
        "{}ci_as_build",
        crate::CREATED_VIA_FLAG_CLEANUP_PREFIX
    )));
    for keep in [None, Some(true), Some(false)] {
        let request = FrontendRequest::FeatureFlagCleanup {
            name: "ci_as_build_ab_split".into(),
            keep_enabled: keep,
            app_local_enabled: None,
        };
        let parsed: FrontendRequest = serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
        assert!(matches!(parsed, FrontendRequest::FeatureFlagCleanup { keep_enabled, .. } if keep_enabled == keep));
        let contract = crate::request_contract(&parsed);
        assert_eq!(contract.worker, crate::WorkerAccess::Runtime);
        assert_eq!(contract.progression, crate::ProgressionAccess::Deny);
    }
}

#[test]
fn list_feature_flags_request_round_trips() {
    let original = FrontendRequest::ListFeatureFlags;
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("list_feature_flags"));
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    assert!(matches!(parsed, FrontendRequest::ListFeatureFlags));
}

#[test]
fn set_feature_flag_request_round_trips() {
    let original = FrontendRequest::SetFeatureFlag {
        name: "detect_pr_cold_fallback".into(),
        enabled: false,
        source: None,
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("set_feature_flag"));
    assert!(!json.contains("source"), "an absent source is not serialized: {json}");
    assert!(json.contains("detect_pr_cold_fallback"));
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::SetFeatureFlag { name, enabled, source } => {
            assert_eq!(name, "detect_pr_cold_fallback");
            assert!(!enabled);
            assert_eq!(source, None);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn set_feature_flag_request_from_the_app_has_no_source() {
    // The macOS app sends no `source`; it must still parse.
    let parsed: FrontendRequest =
        serde_json::from_str(r#"{"type":"set_feature_flag","name":"x","enabled":true}"#).unwrap();
    assert!(matches!(parsed, FrontendRequest::SetFeatureFlag { source: None, .. }));
}

#[test]
fn unset_feature_flag_request_round_trips() {
    let original = FrontendRequest::UnsetFeatureFlag {
        name: "delta_rereview".into(),
        source: Some("bossctl".into()),
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("unset_feature_flag"));
    match serde_json::from_str::<FrontendRequest>(&json).unwrap() {
        FrontendRequest::UnsetFeatureFlag { name, source } => {
            assert_eq!(name, "delta_rereview");
            assert_eq!(source.as_deref(), Some("bossctl"));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn feature_flag_snapshot_overridden_defaults_to_false_on_old_payload() {
    let json = r#"{"name":"x","description":"d","category":"c","default_enabled":true,"enabled":true}"#;
    let parsed: FeatureFlagSnapshot = serde_json::from_str(json).unwrap();
    assert!(!parsed.overridden);
    assert_eq!(parsed.state_since_epoch_s, None);
    assert!(!parsed.state_since_exact);
}

#[test]
fn feature_flags_list_event_round_trips() {
    let snap = FeatureFlagSnapshot {
        name: "detect_pr_cold_fallback".into(),
        description: "test description".into(),
        category: "completion".into(),
        default_enabled: true,
        enabled: false,
        capability_present: None,
        overridden: false,
        kill_switch: false,
        state_since_epoch_s: Some(1_765_000_000),
        state_since_exact: true,
    };
    let entry = crate::ExperimentListEntry::builder()
        .key("batched_search")
        .state("split")
        .lane("worker_prompt")
        .splits(true)
        .build();
    let original = FrontendEvent::FeatureFlagsList {
        flags: vec![snap.clone()],
        experiments: vec![entry.clone()],
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("feature_flags_list"));
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::FeatureFlagsList { flags, experiments } => {
            assert_eq!(flags, vec![snap]);
            assert_eq!(experiments, vec![entry]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    // Payloads from older engines omit `experiments`; it must default to empty.
    let legacy_json = r#"{"type":"feature_flags_list","flags":[]}"#;
    let legacy: FrontendEvent = serde_json::from_str(legacy_json).unwrap();
    match legacy {
        FrontendEvent::FeatureFlagsList { flags, experiments } => {
            assert!(flags.is_empty());
            assert!(experiments.is_empty());
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn feature_flags_list_event_round_trips_with_capability_present() {
    let snap = FeatureFlagSnapshot {
        name: "example_capability_flag".into(),
        description: "Example flag with a capability_present field".into(),
        category: "search".into(),
        default_enabled: false,
        enabled: true,
        capability_present: Some(false),
        overridden: false,
        kill_switch: false,
        state_since_epoch_s: Some(1_765_100_000),
        state_since_exact: false,
    };
    let json = serde_json::to_string(&snap).unwrap();
    assert!(json.contains("capability_present"));
    assert!(json.contains("\"state_since_epoch_s\":1765100000"), "{json}");
    assert!(json.contains("\"state_since_exact\":false"), "{json}");
    let parsed: FeatureFlagSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.capability_present, Some(false));
    assert_eq!(parsed.state_since_epoch_s, Some(1_765_100_000));
    assert!(!parsed.state_since_exact);
}

#[test]
fn feature_flag_snapshot_capability_present_defaults_to_none_on_old_payload() {
    // Payloads from older engine builds omit capability_present.
    // The #[serde(default)] annotation must round-trip them as None.
    let json = r#"{"name":"detect_pr_cold_fallback","description":"d","category":"completion","default_enabled":true,"enabled":true}"#;
    let parsed: FeatureFlagSnapshot = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.capability_present, None);
    assert!(!parsed.kill_switch);
}

#[test]
fn register_capabilities_request_round_trips() {
    let original = FrontendRequest::RegisterCapabilities {
        capability_ids: vec!["example_capability".into(), "other_cap".into()],
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("register_capabilities"));
    assert!(json.contains("example_capability"));
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::RegisterCapabilities { capability_ids } => {
            assert_eq!(capability_ids, &["example_capability", "other_cap"]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn feature_flag_set_event_round_trips() {
    let original = FrontendEvent::FeatureFlagSet {
        name: "detect_pr_cold_fallback".into(),
        enabled: true,
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("feature_flag_set"));
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::FeatureFlagSet { name, enabled } => {
            assert_eq!(name, "detect_pr_cold_fallback");
            assert!(enabled);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn metrics_list_live_request_round_trips() {
    let original = FrontendRequest::MetricsListLive;
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_list_live"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    assert!(matches!(parsed, FrontendRequest::MetricsListLive));
}

#[test]
fn metrics_list_live_result_event_round_trips() {
    let entries = vec![
        MetricLiveEntry {
            name: "a.counter".into(),
            description: "a counter".into(),
            kind: "counter".into(),
            value: 7,
            timestamp_ms: 1_700_000_000_000,
            stale: false,
        },
        MetricLiveEntry {
            name: "b.gauge".into(),
            description: "a gauge".into(),
            kind: "gauge".into(),
            value: -3,
            timestamp_ms: 1_700_000_001_000,
            stale: true,
        },
    ];
    let original = FrontendEvent::MetricsListLiveResult {
        entries: entries.clone(),
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_list_live_result"), "serialized: {json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::MetricsListLiveResult {
            entries: parsed_entries,
        } => {
            assert_eq!(parsed_entries.len(), 2);
            assert_eq!(parsed_entries[0].name, "a.counter");
            assert_eq!(parsed_entries[0].value, 7);
            assert!(!parsed_entries[0].stale);
            assert_eq!(parsed_entries[1].name, "b.gauge");
            assert_eq!(parsed_entries[1].value, -3);
            assert!(parsed_entries[1].stale);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn metrics_show_live_request_round_trips() {
    let original = FrontendRequest::MetricsShowLive {
        name: "pr_url_capture.primary_path.hit".into(),
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_show_live"), "serialized: {json}");
    assert!(json.contains("pr_url_capture.primary_path.hit"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::MetricsShowLive { name } => {
            assert_eq!(name, "pr_url_capture.primary_path.hit");
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn metrics_reset_request_round_trips_with_name() {
    let original = FrontendRequest::MetricsReset {
        name: Some("pr_url_capture.primary_path.hit".into()),
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_reset"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::MetricsReset { name } => {
            assert_eq!(name.as_deref(), Some("pr_url_capture.primary_path.hit"));
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn metrics_reset_request_round_trips_with_all() {
    let original = FrontendRequest::MetricsReset { name: None };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_reset"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendRequest::MetricsReset { name } => assert!(name.is_none()),
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn metrics_show_live_result_event_round_trips() {
    let entry = MetricLiveEntry {
        name: "pr_url_capture.primary_path.hit".into(),
        description: "test desc".into(),
        kind: "counter".into(),
        value: 42,
        timestamp_ms: 1_700_000_000_000,
        stale: false,
    };
    let original = FrontendEvent::MetricsShowLiveResult {
        entry: Some(entry.clone()),
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_show_live_result"), "serialized: {json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::MetricsShowLiveResult { entry: Some(e) } => {
            assert_eq!(e, entry);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn metrics_reset_done_event_round_trips() {
    let original = FrontendEvent::MetricsResetDone {
        name: Some("pr_url_capture.primary_path.hit".into()),
        counters_reset: 1,
        gauges_reset: 0,
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("metrics_reset_done"), "serialized: {json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::MetricsResetDone {
            name,
            counters_reset,
            gauges_reset,
        } => {
            assert_eq!(name.as_deref(), Some("pr_url_capture.primary_path.hit"));
            assert_eq!(counters_reset, 1);
            assert_eq!(gauges_reset, 0);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn get_engine_health_request_round_trips() {
    let original = FrontendRequest::GetEngineHealth;
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("get_engine_health"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    assert!(matches!(parsed, FrontendRequest::GetEngineHealth));
}

#[test]
fn get_engine_pool_config_request_round_trips() {
    let original = FrontendRequest::GetEnginePoolConfig;
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("get_engine_pool_config"), "serialized: {json}");
    let parsed: FrontendRequest = serde_json::from_str(&json).unwrap();
    assert!(matches!(parsed, FrontendRequest::GetEnginePoolConfig));
}

#[test]
fn engine_health_result_event_round_trips_healthy() {
    let original = FrontendEvent::EngineHealthResult {
        report: EngineHealthReport {
            engine_version: "1.0.4-dev-abc123".into(),
            engine_git_sha: "abc123".into(),
            anthropic_api_key_present: true,
            dispatch_paused: false,
            automation_paused: false,
            review_guide_reenqueue: None,
            issues: Vec::new(),
            spawn_failure_streaks: Vec::new(),
            conditions: Vec::new(),
            conditions_enabled: false,
            post_bind_startup: None,
            background_startup: None,
        },
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("engine_health_result"), "serialized: {json}");
    assert!(json.contains("\"anthropic_api_key_present\":true"), "{json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::EngineHealthResult { report } => {
            assert!(report.anthropic_api_key_present);
            assert!(report.issues.is_empty());
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn engine_health_result_event_round_trips_with_issue() {
    // The macOS app's banner / settings warning binds to the
    // structured `kind` and `severity`, not the freeform `title`
    // or `body`. Pin all four so a refactor that drops the
    // wire-level distinction between kinds gets caught here.
    let issue = EngineHealthIssue {
        kind: "missing_anthropic_api_key".into(),
        severity: "warning".into(),
        title: "ANTHROPIC_API_KEY is not set".into(),
        body: "Summarization is disabled. Set ANTHROPIC_API_KEY in \
               the engine's environment and restart Boss to enable \
               live worker summaries."
            .into(),
    };
    let original = FrontendEvent::EngineHealthResult {
        report: EngineHealthReport {
            engine_version: "1.0.4-dev-abc123".into(),
            engine_git_sha: "abc123".into(),
            anthropic_api_key_present: false,
            dispatch_paused: false,
            automation_paused: false,
            review_guide_reenqueue: None,
            issues: vec![issue.clone()],
            spawn_failure_streaks: Vec::new(),
            conditions: Vec::new(),
            conditions_enabled: false,
            post_bind_startup: None,
            background_startup: None,
        },
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("\"kind\":\"missing_anthropic_api_key\""), "{json}");
    assert!(json.contains("\"severity\":\"warning\""), "{json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::EngineHealthResult { report } => {
            assert!(!report.anthropic_api_key_present);
            assert_eq!(report.issues, vec![issue]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn engine_health_result_event_round_trips_spawn_failure_streaks() {
    // `bossctl state --json` and any `jq` consumer read the structured
    // streak, so every field must survive the wire — in particular the
    // full multi-line error text and the live count.
    let streak = SpawnFailureStreak::builder()
        .driver("codex")
        .worker_kind("review-guide")
        .consecutive_failures(28)
        .first_failure_epoch_s(1_790_494_560)
        .latest_failure_epoch_s(1_790_607_235)
        .latest_error("hook-trust gate refused the spawn:\nno hook entries; silence is not success")
        .latest_execution_id("exec_guide_28")
        .build();
    let original = FrontendEvent::EngineHealthResult {
        report: EngineHealthReport {
            anthropic_api_key_present: true,
            dispatch_paused: false,
            automation_paused: false,
            issues: Vec::new(),
            spawn_failure_streaks: vec![streak.clone()],
            conditions: Vec::new(),
            conditions_enabled: false,
            review_guide_reenqueue: None,
            engine_version: "1.0.4-dev-abc123".into(),
            engine_git_sha: "abc123".into(),
            post_bind_startup: None,
            background_startup: None,
        },
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("\"consecutive_failures\":28"), "{json}");
    let parsed: FrontendEvent = serde_json::from_str(&json).unwrap();
    match parsed {
        FrontendEvent::EngineHealthResult { report } => {
            assert_eq!(report.spawn_failure_streaks, vec![streak]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }
}

#[test]
fn engine_health_report_without_streak_field_still_deserializes() {
    // A report from an engine that predates the field must still parse
    // (as "no active streaks") rather than failing the whole health read.
    let report: EngineHealthReport = serde_json::from_str(r#"{"anthropic_api_key_present":true,"issues":[]}"#).unwrap();
    assert!(report.spawn_failure_streaks.is_empty());
}
#[test]
fn engine_health_report_without_post_bind_startup_still_deserializes() {
    let report: EngineHealthReport = serde_json::from_str(r#"{"anthropic_api_key_present":true,"issues":[]}"#).unwrap();
    assert!(report.post_bind_startup.is_none());
}

#[test]
fn engine_health_report_post_bind_startup_round_trips() {
    let ledger = crate::StartupTimingLedger {
        phase: "post_bind".into(),
        total_ms: 85,
        steps: vec![crate::StartupTimingStep {
            name: "events_socket".into(),
            step_ms: 12,
            since_phase_start_ms: 12,
        }],
    };
    let original = EngineHealthReport {
        engine_version: "1.0.4-dev-abc123".into(),
        engine_git_sha: "abc123".into(),
        anthropic_api_key_present: true,
        dispatch_paused: false,
        automation_paused: false,
        review_guide_reenqueue: None,
        issues: Vec::new(),
        spawn_failure_streaks: Vec::new(),
        conditions: Vec::new(),
        conditions_enabled: false,
        post_bind_startup: Some(ledger.clone()),
        background_startup: None,
    };
    let json = serde_json::to_string(&original).unwrap();
    assert!(json.contains("\"post_bind_startup\""), "{json}");
    assert!(json.contains("\"events_socket\""), "{json}");
    let parsed: EngineHealthReport = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.post_bind_startup, Some(ledger));
}

#[test]
fn post_start_failure_streak_round_trips_and_legacy_payload_defaults_to_pre_start() {
    use crate::health_wire::FailureStreakPhase;

    let legacy: SpawnFailureStreak = serde_json::from_str(
        r#"{
            "driver": "codex",
            "worker_kind": "review-guide",
            "consecutive_failures": 2,
            "first_failure_epoch_s": 100,
            "latest_failure_epoch_s": 200,
            "latest_error": "refused",
            "latest_execution_id": "exec_1"
        }"#,
    )
    .unwrap();
    assert_eq!(legacy.phase, FailureStreakPhase::PreStart);
    assert_eq!(legacy.distinct_work_items, None);

    let post_start = SpawnFailureStreak::builder()
        .driver("agy")
        .worker_kind("progression")
        .consecutive_failures(5)
        .first_failure_epoch_s(1_000)
        .latest_failure_epoch_s(1_500)
        .latest_error("no disposition")
        .latest_execution_id("exec_5")
        .phase(FailureStreakPhase::PostStart)
        .distinct_work_items(3)
        .build();
    let json = serde_json::to_string(&post_start).unwrap();
    assert!(json.contains("\"phase\":\"post_start\""), "{json}");
    assert!(json.contains("\"distinct_work_items\":3"), "{json}");
    let parsed: SpawnFailureStreak = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, post_start);
}
